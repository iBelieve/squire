//! The one Wasmtime configuration Squire uses.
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

#![no_std]

use wasmtime::Config;

/// Code is compiled to Pulley, Wasmtime's portable interpreter bytecode.
/// Native aarch64 code comes later (milestone 9).
pub const TARGET: &str = "pulley64";

/// The engine configuration shared by the kernel and both compilers.
pub fn config() -> Config {
    let mut config = Config::new();
    config
        .target(TARGET)
        .expect("Wasmtime was built without Pulley support");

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
    // grow. Pulley needs explicit bounds checks anyway.
    config.signals_based_traps(false);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    config.memory_reservation_for_growth(1 << 20);
    config.memory_may_move(true);
    config.memory_init_cow(false);
    config
}
