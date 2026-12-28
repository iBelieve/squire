//! The WebAssembly runtime: Wasmtime, running native code.
//!
//! Little is compiled on a host: the compiler itself, and init and the
//! services that every boot starts, such as the block driver, the store and
//! the shell (`squire_runtime::precompiled`). At boot the kernel loads the
//! compiler component, which the boot image carries already compiled to
//! native aarch64 code, and starts init, which compiles, links and runs
//! everything else as its composition graph says, compiled on the device.
//! That is the `squire-runtime` crate (`crates/runtime`); this module gives
//! Wasmtime what it needs from the kernel, and the runtime its console and
//! clock.
//!
//! There is an engine per tier of code (`squire_engine::Tier`): baseline
//! code from Winch, which components run first, and optimized code from
//! Cranelift, which the compiler component itself is and which components
//! run once the compiler has recompiled them in the background.
//!
//! Native code needs memory it can execute: Wasmtime copies code into the
//! heap, and [`CodeMemory`] has the MMU make those pages read-only and
//! executable, and plain data again when Wasmtime is done with them.
//!
//! Traps: native code raises them by faulting (an undefined instruction
//! where the trap is, or a read through null, whose page `mmu` leaves
//! unmapped), and Wasmtime expects a signal handler to hand it such faults:
//! [`redirect_fault`] does that from the exception handler.
//!
//! Time slices: baseline code looks at the engine's epoch by itself, which
//! the timer advances. Optimized code does not, as that would take up to a
//! fifth of its time. Instead, the timer's interrupt has it do what it would
//! do then, wherever it is ([`interrupted`]).

use crate::cores::{self, MAX_CORES};
use crate::exceptions::TrapFrame;
use crate::gc_heap::Memories;
use crate::{mmu, schedule};
use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt;
use core::future::Future;
use core::ops::Range;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::{Mutex, Once};
use squire_engine::{DEVICE_TARGET, Tier};
use squire_kernel::bootimage::BootImage;
use squire_kernel::console::Untrusted;
use squire_kernel::paging::PAGE_SIZE;
use squire_kernel::spinlocks;
use squire_runtime::{Engines, File, Platform, PowerChange};
use squire_sched::Handle;
use wasmtime::{CustomCodeMemory, Engine, Result, format_err};

/// The engines, one per tier of code. The timer interrupt bumps their
/// epochs.
static ENGINES: Once<Engines> = Once::new();

// Wasmtime's platform interface for `no_std` embedders (declared in
// wasmtime's `runtime/vm/sys/custom/capi.rs`; the C header is
// `wasmtime-platform.h`). It needs thread-local storage (slot 0 for the
// runtime and slot 1 for component-model async state), locks, and for
// signals-based traps, `wasmtime_init_traps`. A core is a thread here, as
// WebAssembly never runs in an interrupt handler. (Tasks switch, and move to
// other cores, only where Wasmtime suspends a fiber, and Wasmtime saves and
// restores both slots there.)

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    cores::tls(slot).load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    cores::tls(slot).store(ptr, Ordering::Relaxed);
}

/// Defines Wasmtime's functions for its locks, by those in `spinlocks`.
macro_rules! locks {
    ($($name:ident: $function:path,)*) => {$(
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(lock: *mut usize) {
            // SAFETY: Wasmtime passes a word of its own that is only a lock,
            // and stays one while any core uses it.
            $function(unsafe { AtomicUsize::from_ptr(lock) });
        }
    )*};
}

locks! {
    wasmtime_sync_lock_acquire: spinlocks::write,
    wasmtime_sync_lock_release: spinlocks::write_release,
    wasmtime_sync_lock_free: spinlocks::free,
    wasmtime_sync_rwlock_read: spinlocks::read,
    wasmtime_sync_rwlock_read_release: spinlocks::read_release,
    wasmtime_sync_rwlock_write: spinlocks::write,
    wasmtime_sync_rwlock_write_release: spinlocks::write_release,
    wasmtime_sync_rwlock_free: spinlocks::free,
}

/// What Wasmtime calls when native code faults (see [`redirect_fault`]):
/// with the faulting instruction's address, the frame pointer there, and
/// the address the code tried to access, if it was a data abort.
type TrapHandler = extern "C" fn(pc: usize, fp: usize, has_faulting_addr: bool, faulting_addr: usize);

static TRAP_HANDLER: Once<TrapHandler> = Once::new();

/// Wasmtime gives the kernel its trap handler, once an engine with
/// signals-based traps (those for native code) is created.
#[unsafe(no_mangle)]
extern "C" fn wasmtime_init_traps(handler: TrapHandler) -> i32 {
    TRAP_HANDLER.call_once(|| handler);
    0
}

/// The native code Wasmtime has loaded: the pages it made executable. A
/// fault anywhere else is the kernel's own (see [`redirect_fault`]).
static CODE: Mutex<Vec<(Range<usize>, Tier)>> = Mutex::new(Vec::new());

/// Executable memory for Wasmtime: the pages of native code it loads,
/// read-only and executable while it is loaded. For code of this tier.
struct CodeMemory(Tier);

impl CustomCodeMemory for CodeMemory {
    fn required_alignment(&self) -> usize {
        PAGE_SIZE
    }

    fn publish_executable(&self, ptr: *const u8, len: usize) -> Result<()> {
        let range = ptr.addr()..ptr.addr() + len;
        mmu::make_executable(range.clone()).map_err(|e| format_err!("making code executable: {e}"))?;
        CODE.lock().push((range, self.0));
        Ok(())
    }

    fn unpublish_executable(&self, ptr: *const u8, len: usize) -> Result<()> {
        let range = ptr.addr()..ptr.addr() + len;
        CODE.lock().retain(|(code, _)| *code != range);
        mmu::make_data(range).map_err(|e| format_err!("making code data again: {e}"))
    }
}

/// Create the engines.
pub fn init() {
    let engine = |tier: Tier| {
        let config = tier.config(Some(DEVICE_TARGET)).map(|mut config| {
            config.with_custom_code_memory(Some(Arc::new(CodeMemory(tier))));
            config.with_host_memory(Arc::new(Memories));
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
    ENGINES.call_once(|| Engines {
        baseline: engine(Tier::Baseline),
        optimized: engine(Tier::Optimized),
    });
    println!("wasm: Wasmtime engines ready: {DEVICE_TARGET} from Winch and from Cranelift");
}

/// Called from the timer interrupt: advance the epochs, so running guests
/// reach their deadlines. Only touches atomic counters.
pub fn tick() {
    if let Some(engines) = ENGINES.get() {
        engines.baseline.increment_epoch();
        engines.optimized.increment_epoch();
    }
}

/// The stack Wasmtime's trap handler runs on (see [`redirect_fault`]).
#[repr(C, align(16))]
struct TrapStack(UnsafeCell<[u8; TRAP_STACK_SIZE]>);

// SAFETY: only its address is taken, and each core uses its own.
unsafe impl Sync for TrapStack {}

const TRAP_STACK_SIZE: usize = 64 << 10;

/// One for each core.
static TRAP_STACKS: [TrapStack; MAX_CORES] =
    [const { TrapStack(UnsafeCell::new([0; TRAP_STACK_SIZE])) }; MAX_CORES];

/// How long [`wasm_code`] waits for [`CODE`], which other cores have
/// locked for far shorter. If it takes this long, it is this core that has it
/// locked, and the fault is the kernel's own.
const CODE_LIMIT_NS: u64 = 1_000_000_000;

/// The tier of the native code that Wasmtime loaded and `pc` is in, if it is in
/// any. For the exception handler.
fn wasm_code(pc: usize) -> Option<Tier> {
    // The kernel may have `CODE` locked where it was interrupted.
    if mmu::is_kernel_code(pc) {
        return None;
    }
    let deadline = schedule::now_ns() + CODE_LIMIT_NS;
    loop {
        // Locked only to publish or unpublish code, never by WebAssembly.
        if let Some(code) = CODE.try_lock() {
            return code
                .iter()
                .find(|(range, _)| range.contains(&pc))
                .map(|(_, tier)| *tier);
        }
        if schedule::now_ns() >= deadline {
            return None;
        }
        // Interrupts are masked here, and the core that has it may have been
        // stopped by one that waits for this one to stop.
        cores::stop_if_asked();
        core::hint::spin_loop();
    }
}

/// Called from the exception handler for a synchronous exception in the
/// kernel (`frame`): an undefined instruction, or a data abort at
/// `fault_address` if there is one. If it was in native code that
/// Wasmtime loaded, have the exception return to Wasmtime's trap handler
/// rather than to the faulting instruction, and return true: native code
/// raises traps this way (signals-based traps).
///
/// The handler cannot run in the exception handler: it does not return,
/// but resumes the WebAssembly call's caller, which has to run as the
/// kernel normally does (on SP_EL0, with the interrupt masks it had). So
/// the exception returns to [`wasm_fault`], with the fault in its
/// arguments, on a stack of its own: below the faulting code's stack
/// pointer could be the code's frames, which Wasmtime reads to find where the
/// trap happened.
pub fn redirect_fault(frame: &mut TrapFrame, fault_address: Option<u64>) -> bool {
    if TRAP_HANDLER.get().is_none() {
        return false;
    }
    let pc = frame.elr as usize;
    if wasm_code(pc).is_none() {
        return false;
    }
    frame.x[0] = pc as u64;
    frame.x[1] = frame.x[29];
    frame.x[2] = u64::from(fault_address.is_some());
    frame.x[3] = fault_address.unwrap_or(0);
    frame.elr = wasm_fault as *const () as u64;
    // WebAssembly runs only in the kernel's tasks, never in interrupt
    // handlers: a core handles one fault at a time, and the handler leaves
    // the stack before the next can happen.
    let top = TRAP_STACKS[cores::number()].0.get().addr() + TRAP_STACK_SIZE;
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
    // Wasmtime looks for the address in the store's linear memories, and
    // panics if it is in none. It does not know of GC heaps, so it is not
    // told of an address there: then the trap at `pc` is all that it reports.
    let known_to_wasmtime = has_faulting_addr && faulting_addr < mmu::UPPER;
    handler(pc, fp, known_to_wasmtime, faulting_addr);
    match has_faulting_addr {
        true => {
            panic!("WebAssembly code at {pc:#x} accessed {faulting_addr:#x}, and Wasmtime has no trap there")
        }
        false => panic!("WebAssembly code at {pc:#x} faulted, and Wasmtime has no trap there"),
    }
}

/// Two words at the top of what [`interrupted`] puts on a stack.
const RECORD_SIZE: usize = size_of::<[u64; 2]>();

/// Called from the exception handler for a tick of the timer that interrupted
/// the kernel (`frame`). If optimized WebAssembly was running, have the
/// interrupt return to [`wasm_let_others_run`] in place of the next instruction, as
/// if the code had called that there, so that the task may go on later, and on
/// another core. The code's registers, all of which it may be using, are on its
/// own stack until then.
///
/// WebAssembly leaves room for that: it stops with a trap well before the end
/// of its stack, for the kernel's functions that it calls.
pub fn interrupted(frame: &mut TrapFrame) {
    let pc = frame.elr;
    if wasm_code(pc as usize) != Some(Tier::Optimized) {
        return;
    }
    unsafe extern "C" {
        /// In `vectors.s`.
        fn wasm_interrupted();
    }
    let sp: usize;
    // SAFETY: SP_EL0 is the stack pointer of the interrupted code, which
    // `exceptions.rs` says ran on it. Nothing is in use below that, and
    // the pages there are mapped.
    unsafe {
        core::arch::asm!("mrs {}, sp_el0", out(reg) sp, options(nomem, nostack));
        let record = sp - RECORD_SIZE;
        (record as *mut [u64; 2]).write([frame.x[29], pc]);
        let saved = record - size_of::<TrapFrame>();
        (saved as *mut TrapFrame).copy_from_nonoverlapping(frame, 1);
        core::arch::asm!("msr sp_el0, {}", in(reg) saved, options(nomem, nostack));
        frame.x[0] = pc;
        frame.x[1] = record as u64;
        frame.x[29] = record as u64;
    }
    frame.elr = wasm_interrupted as *const () as u64;
}

/// Called by `wasm_interrupted` in `vectors.s`, as the task of the WebAssembly
/// that was interrupted at `pc`: do what that does when it finds that the
/// epoch has moved on. If the instance is to stop, this does not return.
#[unsafe(no_mangle)]
extern "C" fn wasm_let_others_run(pc: usize, record: *const [usize; 2]) {
    // SAFETY: `interrupted` found `pc` in code that Wasmtime loaded, and
    // made the record, right below what the code uses of its stack.
    unsafe { wasmtime::epoch_interrupted(pc, record) };
}

/// The kernel, as the runtime sees it.
struct Kernel;

impl Platform for Kernel {
    fn now_ns(&self) -> u64 {
        schedule::now_ns()
    }

    fn log(&self, line: fmt::Arguments<'_>) {
        println!("{line}");
    }

    fn guest_line(&self, name: &str, line: &str) {
        println!("[{}] {}", Untrusted(name), Untrusted(line));
    }

    fn report(&self, prefix: &str, text: &str) {
        // Printed at once, so that no other core's lines get in between.
        let mut lines = text.lines();
        let mut report = format!("{prefix}{}", Untrusted(lines.next().unwrap_or("")));
        for line in lines {
            report += &format!("\n    {}", Untrusted(line));
        }
        println!("{report}");
    }

    fn unix_time(&self) -> u64 {
        crate::rtc::unix_time(schedule::now_ns())
    }

    fn set_unix_time(&self, ns: u64) {
        crate::rtc::set(ns, schedule::now_ns());
    }

    fn change_power(&self, asker: &str, change: PowerChange) -> Result<(), &'static str> {
        if !crate::power::available() {
            return Err("the kernel cannot power this machine off or restart it");
        }
        crate::power::request(change);
        println!(
            "{}: {} once compiled code is saved",
            Untrusted(asker),
            change.doing()
        );
        Ok(())
    }

    fn devices(&self) -> &'static [&'static squire_runtime::devices::Device] {
        crate::devices::all()
    }
}

/// The task that compiles init from the boot image and runs it, with `args`
/// after its name, on `scheduler`. Whatever fails or traps after that is
/// reported on the console; only a broken boot image, compiler or init is
/// an error.
pub fn boot(
    image: BootImage<'_>,
    args: &[&str],
    scheduler: Handle,
) -> Result<impl Future<Output = Result<()>> + Send + use<>> {
    let engines = ENGINES.get().expect("wasm::init not called");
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
    // SAFETY: the boot image is as trusted as the kernel itself, and its
    // compiler and precompiled components were precompiled by
    // `tools/mkimage` with the same Wasmtime version and configurations as
    // these engines.
    unsafe { squire_runtime::boot(engines.clone(), &Kernel, scheduler, &files, args) }
}
