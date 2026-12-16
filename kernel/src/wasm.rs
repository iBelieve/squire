//! The WebAssembly runtime: Wasmtime, running Pulley bytecode.
//!
//! Nothing is compiled on a host except the compiler itself. At boot the
//! kernel loads the compiler component, which the boot image carries already
//! compiled to Pulley, and has it compile every service and app in the image
//! on the device, link them and run the apps. That is the `squire-runtime`
//! crate (`crates/runtime`), which `squire-mkimage run` shares; this module
//! gives Wasmtime what it needs from the kernel, and the runtime its console
//! and clock.

use crate::timer;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicPtr, Ordering};
use spin::Once;
use squire_kernel::bootimage::BootImage;
use squire_kernel::console::Untrusted;
use squire_runtime::{File, Options, Platform};
use wasmtime::{Engine, Result};

/// The one engine. The timer interrupt bumps its epoch.
static ENGINE: Once<Engine> = Once::new();

// Wasmtime's platform interface for `no_std` embedders (declared in
// wasmtime's `runtime/vm/sys/custom/capi.rs`; the C header is
// `wasmtime-platform.h`). Without virtual memory or signals-based traps it
// only needs thread-local storage: slot 0 for the runtime and slot 1 for
// component-model async state. The kernel runs WebAssembly on one core and
// never from an interrupt handler, so plain globals will do.
static TLS: [AtomicPtr<u8>; 2] = [const { AtomicPtr::new(core::ptr::null_mut()) }; 2];

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    TLS[slot].load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    TLS[slot].store(ptr, Ordering::Relaxed);
}

/// Create the engine.
pub fn init() {
    ENGINE.call_once(|| match Engine::new(&squire_engine::config()) {
        Ok(engine) => engine,
        Err(e) => panic!("cannot create the Wasmtime engine: {e:?}"),
    });
    println!("wasm: Wasmtime engine ready, target {}", squire_engine::TARGET);
}

/// Called from the timer interrupt: advance the epoch, so running guests
/// reach their deadlines. Only touches an atomic counter.
pub fn tick() {
    if let Some(engine) = ENGINE.get() {
        engine.increment_epoch();
    }
}

/// The serial console and the generic timer, for the runtime.
struct Kernel;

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

    fn now_ns(&self) -> u64 {
        let ns = u128::from(timer::counter()) * 1_000_000_000 / u128::from(timer::counter_freq());
        ns as u64
    }
}

/// Compile and run the services and apps in the boot image, passing each
/// app `args` after its name. An app that fails or traps is reported on the
/// console and does not stop the others; only a broken boot image or
/// compiler is an error.
pub fn run_boot_image(image: BootImage<'_>, args: &[&str], bench_iterations: u32) -> Result<()> {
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
    let options = Options {
        args,
        bench_iterations,
    };
    // SAFETY: the boot image is as trusted as the kernel itself, and its
    // compiler was precompiled by `tools/mkimage` with the same Wasmtime
    // version and `squire_engine::config()`, as `engine`.
    unsafe { squire_runtime::run_boot_image(engine, &Kernel, &files, &options) }
}
