//! The WebAssembly runtime: Wasmtime, running native code (and Pulley
//! bytecode, to compare with).
//!
//! Little is compiled on a host: the compiler itself, and init and the
//! services that every boot starts, such as the block driver, the store
//! and the shell (`squire_runtime::precompiled`). At boot the kernel loads the
//! compiler component, which the boot image carries already compiled to
//! native aarch64 code (and to Pulley, to compare with: `compiler=pulley`
//! on the command line), and starts init, which compiles, links and runs
//! everything else as its composition graph says, compiled on the device. That is the `squire-runtime` crate
//! (`crates/runtime`), which `squire-mkimage run` shares; this module gives
//! Wasmtime what it needs from the kernel, and the runtime and the
//! scheduler (`squire-sched`) their console and clock.
//!
//! There is an engine per tier of code (`squire_engine::Tier`): baseline
//! code from Winch, which components run first; optimized code from
//! Cranelift, which the compiler component itself is and which components
//! run once the compiler has recompiled them in the background; and Pulley
//! bytecode (`code=pulley`, and `compiler=pulley`). Which tiers components
//! get is `code=` on the command line (`squire_runtime::Code`), tiered by
//! default.
//!
//! Native code needs memory it can execute: Wasmtime copies code into the
//! heap, and [`CodeMemory`] has the MMU make those pages read-only and
//! executable, and plain data again when Wasmtime is done with them.
//!
//! Traps: Cranelift's code (with signals-based traps off) and Pulley check
//! for them and call into Wasmtime to raise them. Winch's code faults
//! instead (an undefined instruction where the trap is), and Wasmtime
//! expects a signal handler to hand it such faults: [`redirect_fault`] does
//! that from the exception handler.

use crate::exceptions::TrapFrame;
use crate::{arch, mmu, timer};
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::ops::Range;
use core::sync::atomic::{AtomicPtr, Ordering};
use spin::{Mutex, Once};
use squire_engine::{DEVICE_TARGET, Tier};
use squire_kernel::bootimage::BootImage;
use squire_kernel::console::Untrusted;
use squire_kernel::paging::PAGE_SIZE;
use squire_runtime::{
    Code, CompilerCode, Engines, File, NATIVE_COMPILER, Options, PULLEY_COMPILER, Platform,
};
use squire_sched::{Clock, Handle};
use wasmtime::{CustomCodeMemory, Engine, Result, bail, format_err};

/// The engines, one per tier of code. The timer interrupt bumps their
/// epochs.
static ENGINES: Once<[Engine; 3]> = Once::new();

/// Where each engine is in [`ENGINES`].
const PULLEY: usize = 0;
const BASELINE: usize = 1;
const OPTIMIZED: usize = 2;

// Wasmtime's platform interface for `no_std` embedders (declared in
// wasmtime's `runtime/vm/sys/custom/capi.rs`; the C header is
// `wasmtime-platform.h`). Without virtual memory it needs thread-local
// storage (slot 0 for the runtime and slot 1 for component-model async
// state), and for signals-based traps, `wasmtime_init_traps`. The kernel runs WebAssembly on one core and
// never from an interrupt handler, so plain globals will do. (Tasks switch
// only where Wasmtime suspends a fiber, and Wasmtime saves and restores
// both slots there.)
static TLS: [AtomicPtr<u8>; 2] = [const { AtomicPtr::new(core::ptr::null_mut()) }; 2];

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    TLS[slot].load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    TLS[slot].store(ptr, Ordering::Relaxed);
}

/// What Wasmtime calls when native code faults (see [`redirect_fault`]):
/// with the faulting instruction's address, the frame pointer there, and
/// the address the code tried to access, if it was a data abort.
type TrapHandler = extern "C" fn(pc: usize, fp: usize, has_faulting_addr: bool, faulting_addr: usize);

static TRAP_HANDLER: Once<TrapHandler> = Once::new();

/// Wasmtime gives the kernel its trap handler, once an engine with
/// signals-based traps (the baseline one) is created.
#[unsafe(no_mangle)]
extern "C" fn wasmtime_init_traps(handler: TrapHandler) -> i32 {
    TRAP_HANDLER.call_once(|| handler);
    0
}

/// The native code Wasmtime has loaded: the pages it made executable. A
/// fault anywhere else is the kernel's own (see [`redirect_fault`]).
static CODE: Mutex<Vec<Range<usize>>> = Mutex::new(Vec::new());

/// Executable memory for Wasmtime: the pages of native code it loads,
/// read-only and executable while it is loaded.
struct CodeMemory;

impl CustomCodeMemory for CodeMemory {
    fn required_alignment(&self) -> usize {
        PAGE_SIZE
    }

    fn publish_executable(&self, ptr: *const u8, len: usize) -> Result<()> {
        let range = ptr.addr()..ptr.addr() + len;
        if let Err(e) = mmu::make_executable(range.clone()) {
            // Part of the range may be code already: undo that, since the
            // memory goes back to the heap.
            if let Err(again) = mmu::make_data(range) {
                panic!("cannot make code data again after making it executable failed ({e}): {again}");
            }
            return Err(format_err!("making code executable: {e}"));
        }
        CODE.lock().push(range);
        Ok(())
    }

    fn unpublish_executable(&self, ptr: *const u8, len: usize) -> Result<()> {
        let range = ptr.addr()..ptr.addr() + len;
        let mut code = CODE.lock();
        let Some(at) = code.iter().position(|c| *c == range) else {
            // Publishing failed (and was undone), but Wasmtime still
            // unpublishes when it drops the code.
            return Ok(());
        };
        code.swap_remove(at);
        drop(code);
        mmu::make_data(range).map_err(|e| format_err!("making code data again: {e}"))
    }
}

/// Create the engines.
pub fn init() {
    let engine = |tier: Tier| {
        let config = tier.config(Some(DEVICE_TARGET)).map(|mut config| {
            if tier != Tier::Pulley {
                config.with_custom_code_memory(Some(Arc::new(CodeMemory)));
            }
            config
        });
        match config.and_then(|c| Engine::new(&c)) {
            Ok(engine) => engine,
            Err(e) => panic!(
                "cannot create the Wasmtime engine for {} code: {e:?}",
                tier.name()
            ),
        }
    };
    ENGINES.call_once(|| [Tier::Pulley, Tier::Baseline, Tier::Optimized].map(engine));
    println!("wasm: Wasmtime engines ready: Pulley, and {DEVICE_TARGET} from Winch and from Cranelift");
}

/// Called from the timer interrupt: advance the epochs, so running guests
/// reach their deadlines. Only touches atomic counters.
pub fn tick() {
    for engine in ENGINES.get().into_iter().flatten() {
        engine.increment_epoch();
    }
}

/// The stack Wasmtime's trap handler runs on (see [`redirect_fault`]).
#[repr(C, align(16))]
struct TrapStack([u8; TRAP_STACK_SIZE]);

const TRAP_STACK_SIZE: usize = 64 << 10;

static mut TRAP_STACK: TrapStack = TrapStack([0; TRAP_STACK_SIZE]);

/// Called from the exception handler for a synchronous exception in the
/// kernel (`frame`): an undefined instruction, or a data abort at
/// `fault_address` if there is one. If it was in native code that
/// Wasmtime loaded, have the exception return to Wasmtime's trap handler
/// rather than to the faulting instruction, and return true: Winch's code
/// raises traps this way (signals-based traps).
///
/// The handler cannot run in the exception handler: it does not return,
/// but resumes the WebAssembly call's caller, which has to run as the
/// kernel normally does (on SP_EL0, with the interrupt masks it had). So
/// the exception returns to [`wasm_fault`], with the fault in its
/// arguments, on a stack of its own: below the faulting code's stack
/// pointer could be Winch's frames, which Wasmtime reads to find where the
/// trap happened.
pub fn redirect_fault(frame: &mut TrapFrame, fault_address: Option<u64>) -> bool {
    if TRAP_HANDLER.get().is_none() {
        return false;
    }
    let pc = frame.elr as usize;
    // Locked only to publish or unpublish code, never by WebAssembly.
    let Some(code) = CODE.try_lock() else {
        return false;
    };
    if !code.iter().any(|range| range.contains(&pc)) {
        return false;
    }
    frame.x[0] = pc as u64;
    frame.x[1] = frame.x[29];
    frame.x[2] = u64::from(fault_address.is_some());
    frame.x[3] = fault_address.unwrap_or(0);
    frame.elr = wasm_fault as *const () as u64;
    // The kernel runs on one core, and WebAssembly runs only in the kernel's
    // tasks, never in interrupt handlers: one fault is handled at a time,
    // and the handler leaves the stack before the next can happen.
    let top = (&raw const TRAP_STACK).addr() + TRAP_STACK_SIZE;
    // SAFETY: SP_EL0 is the stack the exception returns to. The faulting
    // code does not get it back: the exception returns to `wasm_fault`,
    // on the trap stack, which nothing else uses.
    unsafe { core::arch::asm!("msr sp_el0, {}", in(reg) top, options(nomem, nostack)) };
    true
}

/// Where an exception in Wasmtime's native code returns to (see
/// [`redirect_fault`]): Wasmtime's trap handler, which unwinds to the
/// WebAssembly call's caller with a trap if the fault was a trap, and
/// returns if it was not (a bug in the compiler or in Wasmtime).
extern "C" fn wasm_fault(pc: usize, fp: usize, has_faulting_addr: bool, faulting_addr: usize) -> ! {
    let handler = TRAP_HANDLER.get().expect("only redirected with a handler");
    handler(pc, fp, has_faulting_addr, faulting_addr);
    match has_faulting_addr {
        true => {
            panic!("WebAssembly code at {pc:#x} accessed {faulting_addr:#x}, and Wasmtime has no trap there")
        }
        false => panic!("WebAssembly code at {pc:#x} faulted, and Wasmtime has no trap there"),
    }
}

/// The serial console and the generic timer, for the runtime and the
/// scheduler.
struct Kernel;

/// The kernel's clock, to schedule by.
pub fn clock() -> &'static dyn Clock {
    &Kernel
}

impl Clock for Kernel {
    fn now_ns(&self) -> u64 {
        let ns = u128::from(timer::counter()) * 1_000_000_000 / u128::from(timer::counter_freq());
        ns as u64
    }

    /// Wait for the next interrupt. The timer ticks 100 times a second, so
    /// that is at most a tick away, which is as precise as timers get.
    fn idle(&self, _until: Option<u64>) {
        arch::wait_for_interrupt();
    }
}

impl Platform for Kernel {
    fn log(&self, line: fmt::Arguments<'_>) {
        println!("{line}");
    }

    fn guest_line(&self, name: &str, line: &str) {
        println!("[{}] {}", Untrusted(name), Untrusted(line));
    }

    fn report(&self, prefix: &str, text: &str) {
        let mut lines = text.lines();
        println!("{prefix}{}", Untrusted(lines.next().unwrap_or("")));
        for line in lines {
            println!("    {}", Untrusted(line));
        }
    }

    fn unix_time(&self) -> u64 {
        crate::rtc::unix_time()
    }

    fn devices(&self) -> &'static [&'static squire_runtime::devices::Device] {
        crate::devices::all()
    }
}

/// The task that compiles init from the boot image and runs it, with `args`
/// after its name, on `scheduler`. The compiler is the native one, or the
/// Pulley one if `compiler` says `pulley`; components are compiled as
/// `code` says (`squire_runtime::Code`: tiered unless it says `optimized`
/// or `pulley`). Whatever fails or traps after that is reported on the
/// console; only a broken boot image, compiler or init is an error.
pub fn boot(
    image: BootImage<'_>,
    compiler: Option<&str>,
    code: Option<&str>,
    args: &[&str],
    scheduler: Handle,
) -> Result<impl Future<Output = Result<()>> + Send + use<>> {
    let engines = ENGINES.get().expect("wasm::init not called");
    let code = match code {
        None => Code::Tiered,
        Some(name) => match Code::parse(name) {
            Some(code) => code,
            None => bail!("code={name}: components are tiered, optimized or pulley code"),
        },
    };
    let files = image
        .files()
        .map(|file| {
            file.map(|f| File {
                name: f.name,
                data: f.data,
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(wasmtime::Error::msg)?;
    let (path, kind, compiler_engine) = match compiler {
        None | Some("native") => (NATIVE_COMPILER, "native aarch64", &engines[OPTIMIZED]),
        Some("pulley") => (PULLEY_COMPILER, "Pulley", &engines[PULLEY]),
        Some(other) => bail!("compiler={other}: the compiler is native or pulley"),
    };
    let Some(compiler_file) = files.iter().find(|f| f.name == path) else {
        bail!("the boot image has no {path}");
    };
    let compiler = CompilerCode {
        kind,
        code: compiler_file.data,
        engine: compiler_engine,
    };
    let options = Options { args, code };
    let engines = Engines {
        pulley: engines[PULLEY].clone(),
        baseline: engines[BASELINE].clone(),
        optimized: engines[OPTIMIZED].clone(),
        target: DEVICE_TARGET.to_string(),
    };
    // SAFETY: the boot image is as trusted as the kernel itself, and its
    // compilers and precompiled components were precompiled by
    // `tools/mkimage` with the same Wasmtime version and configurations as
    // these engines.
    unsafe { squire_runtime::boot(engines, compiler, &Kernel, scheduler, &files, &options) }
}
