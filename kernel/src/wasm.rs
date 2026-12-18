//! The WebAssembly runtime: Wasmtime, running Pulley bytecode, and the
//! compiler component as native code.
//!
//! Nothing is compiled on a host except the compiler itself. At boot the
//! kernel loads the compiler component, which the boot image carries already
//! compiled to native aarch64 code (and to Pulley, to compare with:
//! `compiler=pulley` on the command line), has it compile init on the
//! device, and starts init, which compiles, links and runs everything else
//! as its composition graph says. That is the `squire-runtime` crate
//! (`crates/runtime`), which `squire-mkimage run` shares; this module gives
//! Wasmtime what it needs from the kernel, and the runtime and the
//! scheduler (`squire-sched`) their console and clock.
//!
//! There are two engines: one for components, which are Pulley bytecode,
//! and one for the compiler, which is native code (milestone 7). Native code
//! needs memory it can execute: Wasmtime copies the compiler's code into the
//! heap, and [`CodeMemory`] has the MMU make those pages read-only and
//! executable, and plain data again when Wasmtime is done with them. Traps
//! need nothing more from the kernel: with signals-based traps off,
//! compiled code checks for them and calls into Wasmtime to raise them.

use crate::{arch, mmu, timer};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::sync::atomic::{AtomicPtr, Ordering};
use spin::Once;
use squire_kernel::bootimage::BootImage;
use squire_kernel::console::Untrusted;
use squire_kernel::paging::PAGE_SIZE;
use squire_runtime::{CompilerCode, File, NATIVE_COMPILER, Options, PULLEY_COMPILER, Platform};
use squire_sched::{Clock, Handle};
use wasmtime::{Config, CustomCodeMemory, Engine, Result, bail, format_err};

/// The engine components run in: Pulley bytecode. The timer interrupt bumps
/// its epoch.
static ENGINE: Once<Engine> = Once::new();

/// The engine the compiler component runs in: native code. The timer
/// interrupt bumps its epoch too.
static COMPILER_ENGINE: Once<Engine> = Once::new();

// Wasmtime's platform interface for `no_std` embedders (declared in
// wasmtime's `runtime/vm/sys/custom/capi.rs`; the C header is
// `wasmtime-platform.h`). Without virtual memory or signals-based traps it
// only needs thread-local storage: slot 0 for the runtime and slot 1 for
// component-model async state. The kernel runs WebAssembly on one core and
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

/// Executable memory for Wasmtime: the pages of native code it loads,
/// read-only and executable while it is loaded.
struct CodeMemory;

impl CustomCodeMemory for CodeMemory {
    fn required_alignment(&self) -> usize {
        PAGE_SIZE
    }

    fn publish_executable(&self, ptr: *const u8, len: usize) -> Result<()> {
        mmu::make_executable(ptr.addr()..ptr.addr() + len)
            .map_err(|e| format_err!("making code executable: {e}"))
    }

    fn unpublish_executable(&self, ptr: *const u8, len: usize) -> Result<()> {
        mmu::make_data(ptr.addr()..ptr.addr() + len).map_err(|e| format_err!("making code data again: {e}"))
    }
}

/// Create the engines.
pub fn init() {
    let engine = |kind: &str, config: Result<Config>| match config.and_then(|c| Engine::new(&c)) {
        Ok(engine) => engine,
        Err(e) => panic!("cannot create the Wasmtime engine for {kind}: {e:?}"),
    };
    ENGINE.call_once(|| engine("components", Ok(squire_engine::config())));
    COMPILER_ENGINE.call_once(|| {
        let config =
            squire_engine::compiler_config(Some(squire_engine::COMPILER_TARGET)).map(|mut config| {
                config.with_custom_code_memory(Some(Arc::new(CodeMemory)));
                config
            });
        engine("the compiler", config)
    });
    println!(
        "wasm: Wasmtime engines ready: components {}, compiler {}",
        squire_engine::TARGET,
        squire_engine::COMPILER_TARGET
    );
}

/// Called from the timer interrupt: advance the epochs, so running guests
/// reach their deadlines. Only touches atomic counters.
pub fn tick() {
    for engine in [&ENGINE, &COMPILER_ENGINE] {
        if let Some(engine) = engine.get() {
            engine.increment_epoch();
        }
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

    fn devices(&self) -> &'static [&'static squire_runtime::devices::Device] {
        &crate::devices::DEVICES
    }
}

/// The task that compiles init from the boot image and runs it, with `args`
/// after its name, on `scheduler`. The compiler is the native one, or the
/// Pulley one if `compiler` says `pulley`. Whatever fails or traps after
/// that is reported on the console; only a broken boot image, compiler or
/// init is an error.
pub fn boot(
    image: BootImage<'_>,
    compiler: Option<&str>,
    args: &[&str],
    scheduler: Handle,
) -> Result<impl Future<Output = Result<()>> + Send + use<>> {
    let engine = ENGINE.get().expect("wasm::init not called");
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
        None | Some("native") => (
            NATIVE_COMPILER,
            "native aarch64",
            COMPILER_ENGINE.get().expect("wasm::init not called"),
        ),
        Some("pulley") => (PULLEY_COMPILER, "Pulley", engine),
        Some(other) => bail!("compiler={other}: the compiler is native or pulley"),
    };
    let Some(code) = files.iter().find(|f| f.name == path) else {
        bail!("the boot image has no {path}");
    };
    let compiler = CompilerCode {
        kind,
        code: code.data,
        engine: compiler_engine,
    };
    let options = Options { args };
    // SAFETY: the boot image is as trusted as the kernel itself, and its
    // compilers were precompiled by `tools/mkimage` with the same Wasmtime
    // version and configurations as these engines.
    unsafe { squire_runtime::boot(engine, compiler, &Kernel, scheduler, &files, &options) }
}
