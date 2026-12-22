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
//! What the compiler component compiles (init, drivers, services, apps) can
//! be code of three kinds, its [`Tier`]:
//!
//! - [`Tier::Baseline`]: native code from Winch, Wasmtime's single-pass
//!   compiler. It compiles several times faster than Cranelift, and its
//!   code runs slower than Cranelift's but far faster than Pulley. This is
//!   what a component runs as first.
//! - [`Tier::Optimized`]: native code from Cranelift, Wasmtime's optimizing
//!   compiler. The kernel recompiles components that start to this in the
//!   background and swaps it in (the compile cache's tiers). The compiler
//!   component itself is this too: [`compiler_config`].
//! - [`Tier::Pulley`]: Pulley bytecode, which Wasmtime's interpreter runs.
//!   It costs a full Cranelift compile and runs about ten times slower than
//!   native code; it is there to compare with, and for hosts whose
//!   architecture the compiler component has no backend for.
//!
//! Native code has no guard pages yet (the native code milestone): it checks
//! the bounds of every memory access.
//!
//! Components may use the WebAssembly GC proposal: structs, arrays and
//! `i31ref`, typed function references, and exceptions, which Wasmtime
//! builds on its garbage collector. Every engine has the collector
//! [`COLLECTOR`] (code compiled for one collector only runs with that one),
//! and each store gets a GC heap of its own when it first needs one. The
//! kernel bounds it as it bounds a linear memory: by the limit on each
//! memory of a store, and the budget that all instances share. Winch compiles
//! none of these proposals, so a component that uses them skips the
//! baseline tier: the compiler gives it Cranelift's code from the start.

#![no_std]

use core::fmt;
use wasmtime::{Collector, Config};

/// The garbage collector of every engine: Wasmtime's copying collector
/// (its default). It collects cycles, which the deferred reference-counting
/// collector cannot (they leak until the store goes), and allocates by
/// bumping a pointer. The cost: only half of a GC heap holds objects at a
/// time, and a collection copies every live object at once, in Wasmtime's
/// code, which nothing preempts: on Squire's one CPU, nothing else runs
/// until it is done (a GC heap at its 64 MiB limit holds at most 32 MiB of
/// live objects to copy). Part of
/// [`Tier::fingerprint`], since Wasmtime's `Debug` for [`Config`] leaves the
/// collector out.
pub const COLLECTOR: Collector = Collector::Copying;

/// The target of Pulley bytecode.
pub const PULLEY_TARGET: &str = "pulley64";

/// The kernel's target: what native code for the device is compiled for.
pub const DEVICE_TARGET: &str = "aarch64-unknown-none";

/// The Wasmtime version that the workspace pins (`Cargo.toml`). Part of
/// [`Tier::fingerprint`]; a unit test in `tools/mkimage` keeps it in step.
pub const WASMTIME_VERSION: &str = "52.0.0";

/// What kind of code a component is compiled to. See the crate docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Pulley bytecode, interpreted.
    Pulley,
    /// Native code from Winch: quick to compile.
    Baseline,
    /// Native code from Cranelift: quick to run.
    Optimized,
}

impl Tier {
    /// A name for the log.
    pub fn name(self) -> &'static str {
        match self {
            Tier::Pulley => "Pulley",
            Tier::Baseline => "baseline (Winch)",
            Tier::Optimized => "optimized (Cranelift)",
        }
    }

    /// The engine configuration for code of this tier: native code for
    /// `target`, or for the host if `None`. Pulley ignores the target.
    ///
    /// Native code reports traps by faulting (signals-based traps): on an
    /// undefined instruction where a trap is, or, in Cranelift's code, by
    /// reading through null. The kernel hands such faults to Wasmtime, and
    /// keeps the page at address 0 unmapped. Winch cannot do without.
    /// Cranelift could call into Wasmtime for each trap instead, but that
    /// takes 24 bytes of code for every check, up to a third of a
    /// component's code. Pulley's interpreter reports traps itself, and
    /// needs nothing from the kernel.
    pub fn config(self, target: Option<&str>) -> wasmtime::Result<Config> {
        let mut config = shared();
        // Loads and stores of many of a GC array's bytes at once: what a
        // compiled Squire program copies its `Bytes` and strings with
        // (`lang/rt/rt.wat`). Only Cranelift compiles them, for native code
        // and for Pulley, and only in Squire's Wasmtime fork. Winch refuses
        // the option, as it refuses the arrays themselves.
        config.wasm_multibyte_array_access(self != Tier::Baseline);
        match self {
            Tier::Pulley => {
                config.target(PULLEY_TARGET)?;
            }
            Tier::Optimized => {
                if let Some(target) = target {
                    config.target(target)?;
                }
                config.signals_based_traps(true);
            }
            Tier::Baseline => {
                if let Some(target) = target {
                    config.target(target)?;
                }
                config.signals_based_traps(true);
                // An engine with a compiler says it compiles with Winch; one
                // without (the kernel's) says it loads Winch's code. The
                // second needs Squire's Wasmtime fork (see the root Cargo.toml).
                #[cfg(feature = "compiler")]
                config.strategy(wasmtime::Strategy::Winch);
                config.winch_callable(true);
            }
        }
        Ok(config)
    }

    /// A summary of what code of this tier, for `target`, depends on
    /// besides its source: the Wasmtime version, the tier, the target and
    /// the engine configuration. Compile caches key their entries by it
    /// along with the component's own hash, so that a new Wasmtime or a
    /// changed setting (the collector too) never picks up old code.
    /// (Wasmtime also refuses code from another version or configuration
    /// when loading it.) The kernel's
    /// differs from a host tool's: Wasmtime shows compiler settings only
    /// where it has a compiler.
    pub fn fingerprint(self, target: Option<&str>) -> impl fmt::Display {
        struct Fingerprint(Tier, Option<Config>);
        impl fmt::Display for Fingerprint {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(
                    f,
                    "wasmtime {WASMTIME_VERSION} {:?} {COLLECTOR:?} {:?}",
                    self.0, self.1
                )
            }
        }
        Fingerprint(self, self.config(target).ok())
    }
}

/// The engine configuration for Pulley bytecode: [`Tier::Pulley`].
pub fn config() -> Config {
    Tier::Pulley
        .config(None)
        .expect("Wasmtime was built without Pulley support")
}

/// The engine configuration that the compiler component itself runs in:
/// native Cranelift code ([`Tier::Optimized`]) for `target`, or for the
/// host if `None` (milestone 7: interpreting Cranelift was most of what
/// compiling on the device cost).
pub fn compiler_config(target: Option<&str>) -> wasmtime::Result<Config> {
    Tier::Optimized.config(target)
}

/// The settings every tier shares.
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

    // The native stack that WebAssembly frames may take, of the 2 MiB stack
    // each call runs on (Wasmtime's `async_stack_size` default): 1 MiB, not
    // Wasmtime's default 512 KiB. Cranelift's frames can be bigger than
    // Winch's: under QEMU, the Squire language's interpreter ran out of
    // 512 KiB after about 150 nested Squire calls in Cranelift's code,
    // before its own limit on nesting (`lang/src/interp.rs`, `MAX_DEPTH`)
    // stopped it with an error, and trapped. With 1 MiB, recursion through
    // calls, matches, lets and closures all reach `MAX_DEPTH` first.
    config.max_wasm_stack(1 << 20);
    config.wasm_component_model_async(true);

    // Components may import one interface under several names, and say what
    // an import is for (`(implements ..)` and `(external-id ..)`): how a
    // driver declares the device it drives (`wit/virtio.wit`). An engine
    // without this refuses such a component.
    config.wasm_component_model_implements(true);

    // The kernel gives Wasmtime no virtual memory tricks yet, so linear
    // memories are plain heap allocations: no address space reservation, no
    // guard pages, explicit bounds checks, and memories that move when they
    // grow. Pulley needs explicit bounds checks anyway, and raises traps
    // without signals; native code has them (see `Tier::config`).
    config.signals_based_traps(false);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    config.memory_reservation_for_growth(1 << 20);
    config.memory_may_move(true);
    config.memory_init_cow(false);

    // A store's GC heap, the same way: a heap allocation that moves when it
    // grows, with explicit bounds checks. (Wasmtime would copy the settings
    // above if none of these were set, but only then.) Like a linear memory,
    // it grows through the store's resource limiter: the limit on each
    // memory and the shared budget apply to it too.
    config.collector(COLLECTOR);
    config.gc_heap_reservation(0);
    config.gc_heap_guard_size(0);
    config.gc_heap_reservation_for_growth(1 << 20);
    config.gc_heap_may_move(true);
    config
}
