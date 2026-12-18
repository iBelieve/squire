//! The Wasmtime configurations Squire uses.
//!
//! Code compiled by Wasmtime only loads into an engine with the same
//! version, target and settings. Three programs have to agree:
//!
//! - the boot image builder (`tools/mkimage`), which precompiles the compiler
//!   component on the host,
//! - the compiler component (`components/compiler`), which compiles
//!   everything else on the device,
//! - the kernel, which runs what they produce.
//!
//! All three take their [`Config`] from here, and the workspace pins one
//! Wasmtime version.
//!
//! There are two configurations, the same but for the target:
//!
//! - [`config`]: everything the compiler component compiles on the device
//!   (init, drivers, services, apps) is Pulley bytecode, run by Wasmtime's
//!   interpreter. Native code for them comes later (the native code
//!   milestone, with guard pages).
//! - [`compiler_config`]: the compiler component itself runs as native
//!   aarch64 code (milestone 7, "compile once, compile fast"). Interpreting
//!   Cranelift was most of what compiling on the device cost.

#![no_std]

use wasmtime::Config;

/// What the compiler component compiles everything else to: Pulley,
/// Wasmtime's portable interpreter bytecode.
pub const TARGET: &str = "pulley64";

/// What the boot image builder compiles the compiler component to for the
/// kernel: native code for the kernel's own target, so that the kernel's
/// Wasmtime can run it.
pub const COMPILER_TARGET: &str = "aarch64-unknown-none";

/// The Wasmtime version that the workspace pins (`Cargo.toml`). Part of
/// [`fingerprint`]; a unit test in `tools/mkimage` keeps it in step.
pub const WASMTIME_VERSION: &str = "51.0.1";

/// The engine configuration for everything the compiler component compiles:
/// the kernel's engine for components, and the compiler's output.
pub fn config() -> Config {
    let mut config = shared();
    config
        .target(TARGET)
        .expect("Wasmtime was built without Pulley support");
    config
}

/// The engine configuration that the compiler component itself runs in:
/// [`config`], but native code for `target`, or for the host if `None`.
/// The kernel's target is [`COMPILER_TARGET`].
///
/// Native code needs no signal handlers here: with signals-based traps off,
/// Cranelift checks bounds, division and the stack explicitly and raises
/// traps through calls into Wasmtime, as it does for Pulley. All the kernel
/// has to give it is memory it can execute (see the kernel's `wasm.rs`).
pub fn compiler_config(target: Option<&str>) -> wasmtime::Result<Config> {
    let mut config = shared();
    if let Some(target) = target {
        config.target(target)?;
    }
    Ok(config)
}

/// A summary of what compiled code depends on besides its source: the
/// Wasmtime version, the target and the engine configuration of the code
/// the compiler produces. Compile caches key their entries by it along with
/// the component's own hash, so that a new Wasmtime or a changed setting
/// never picks up old code. (Wasmtime also refuses code from another
/// version or configuration when loading it.) It is the same for every run
/// of one program, but the kernel's differs from a host tool's: Wasmtime
/// shows compiler settings only where it has a compiler.
pub fn fingerprint() -> impl core::fmt::Display {
    struct Fingerprint;
    impl core::fmt::Display for Fingerprint {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(f, "wasmtime {WASMTIME_VERSION} {TARGET} {:?}", config())
        }
    }
    Fingerprint
}

/// The settings both configurations share.
fn shared() -> Config {
    let mut config = Config::new();

    // The timer interrupt bumps the engine's epoch, and compiled code checks
    // it at function entries and loop headers. When it has moved on, the
    // running guest yields to the kernel's scheduler: that is how guests that
    // never call the kernel still share the CPU (milestone 6).
    config.epoch_interruption(true);

    // Components may use the component model's async ABI (async functions,
    // futures and streams, which WASI 0.3 is built on), and the kernel runs
    // them concurrently. Wasmtime only loads code compiled with the same
    // setting, so it lives here.
    config.concurrency_support(true);
    config.wasm_component_model_async(true);

    // The kernel gives Wasmtime no virtual memory tricks yet, so linear
    // memories are plain heap allocations: no address space reservation, no
    // guard pages, explicit bounds checks, and memories that move when they
    // grow. Pulley needs explicit bounds checks anyway. Without signals,
    // native code raises traps by calling into Wasmtime rather than by
    // faulting.
    config.signals_based_traps(false);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    config.memory_reservation_for_growth(1 << 20);
    config.memory_may_move(true);
    config.memory_init_cow(false);
    config
}
