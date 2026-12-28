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
//! be code of two kinds, its [`Tier`]:
//!
//! - [`Tier::Baseline`]: native code from Winch, Wasmtime's single-pass
//!   compiler. It compiles several times faster than Cranelift, and its
//!   code runs slower than Cranelift's. This is what a component runs as
//!   first.
//! - [`Tier::Optimized`]: native code from Cranelift, Wasmtime's optimizing
//!   compiler. The kernel recompiles components that start to this in the
//!   background and swaps it in (the compile cache's tiers). The compiler
//!   component itself is this too.
//!
//! Native code has no guard pages yet: it checks the bounds of every memory
//! access.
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
/// code, which nothing preempts: nothing else runs on that core
/// until it is done (a GC heap at its 64 MiB limit holds at most 32 MiB of
/// live objects to copy). Part of
/// [`Tier::fingerprint`], since Wasmtime's `Debug` for [`Config`] leaves the
/// collector out.
pub const COLLECTOR: Collector = Collector::Copying;

/// The kernel's target: what native code for the device is compiled for.
pub const DEVICE_TARGET: &str = "aarch64-unknown-none";

/// The tag of Squire's Wasmtime that the workspace pins (`Cargo.toml`). Part
/// of [`Tier::fingerprint`]; a unit test in `tools/mkimage` keeps it in step.
/// The tag, not the version: a patch can change what compiled code looks
/// like (where a GC object's fields are), and Wasmtime would not notice.
pub const WASMTIME_TAG: &str = "squire-52.0.1-3";

/// What kind of code a component is compiled to. See the crate docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Native code from Winch: quick to compile.
    Baseline,
    /// Native code from Cranelift: quick to run.
    Optimized,
}

impl Tier {
    /// A name for the log.
    pub fn name(self) -> &'static str {
        match self {
            Tier::Baseline => "baseline (Winch)",
            Tier::Optimized => "optimized (Cranelift)",
        }
    }

    /// The engine configuration for code of this tier: native code for
    /// `target`, or for the host if `None`.
    ///
    /// Native code reports traps by faulting (signals-based traps): on an
    /// undefined instruction where a trap is, or, in Cranelift's code, by
    /// reading through null. The kernel hands such faults to Wasmtime, and
    /// keeps the page at address 0 unmapped. Winch cannot do without.
    /// Cranelift could call into Wasmtime for each trap instead, but that
    /// takes 24 bytes of code for every check, up to a third of a
    /// component's code.
    pub fn config(self, target: Option<&str>) -> wasmtime::Result<Config> {
        let mut config = shared();
        // Loads and stores of many of a GC array's bytes at once: what a
        // compiled Squire program copies its `Bytes` and strings with
        // (`lang/rt/rt.wat`). Only Cranelift compiles them, and only in
        // Squire's Wasmtime fork. Winch refuses the option, as it refuses
        // the arrays themselves.
        config.wasm_multibyte_array_access(self != Tier::Baseline);
        if self == Tier::Optimized {
            // The instance's context has a register of its own, so calls do not
            // pass it on, and functions do not save it. Tail calls would
            // leave another instance's there.
            config.pinned_vmctx(true);
            config.wasm_tail_call(false);
            // The kernel interrupts this tier's code when the epoch moves on,
            // wherever it is. The code runs without that on a host, for tests
            // and tools, and looks for itself there.
            config.epoch_checks(target != Some(DEVICE_TARGET));
        }
        // Most programs run fast enough, and all of them take room: in the boot
        // image, in the cache of compiled code, and in memory.
        #[cfg(feature = "compiler")]
        config.cranelift_opt_level(wasmtime::OptLevel::SpeedAndSize);
        if let Some(target) = target {
            config.target(target)?;
        }
        if self == Tier::Baseline {
            // An engine with a compiler says it compiles with Winch; one
            // without (the kernel's) says it loads Winch's code. The
            // second needs Squire's Wasmtime fork (see the root Cargo.toml).
            #[cfg(feature = "compiler")]
            config.strategy(wasmtime::Strategy::Winch);
            config.winch_callable(true);
        }
        Ok(config)
    }

    /// A summary of what code of this tier, for `target`, depends on
    /// besides its source: the Wasmtime tag, the tier, the target and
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
                    "wasmtime {WASMTIME_TAG} {:?} {COLLECTOR:?} {:?}",
                    self.0, self.1
                )
            }
        }
        Fingerprint(self, self.config(target).ok())
    }
}

/// Bytes of addresses for each store's GC heap: all that its references, of
/// 32 bits, can name.
pub const GC_HEAP_RESERVATION: u64 = 4 << 30;

/// Bytes of addresses after those that stay unmapped too. An access to a
/// field adds the field's place in its object to the reference, so it can go
/// past the reservation; this is far more than any object's fields take.
/// (An array's elements are checked against its end, which is a 32-bit
/// address itself.)
pub const GC_HEAP_GUARD: u64 = 32 << 20;

/// Bytes to allocate beyond what a new linear memory needs, so that it can
/// grow a little without moving.
pub const LINEAR_MEMORY_SPARE: u64 = 1 << 20;

/// The settings every tier shares.
fn shared() -> Config {
    let mut config = Config::new();

    // The timer interrupt bumps the engine's epoch. When it has moved on, the
    // running guest yields to the kernel's scheduler: that is how guests that
    // never call the kernel still share the CPU. Compiled code finds out at
    // function entries and loop headers, or the timer interrupts it
    // (`Tier::config`).
    config.epoch_interruption(true);

    // Components may use the component model's async ABI (async functions,
    // futures and streams, which WASI 0.3 is built on), and the kernel runs
    // them concurrently. Wasmtime only loads code compiled with the same
    // setting, so it lives here.
    config.concurrency_support(true);

    // The native stack that WebAssembly frames may take, of the 2 MiB stack
    // each call runs on (Wasmtime's `async_stack_size` default): 1 MiB, not
    // Wasmtime's default 512 KiB. The Squire language's component goes
    // through code as deep as that nests, in Cranelift's frames, which can be
    // bigger than Winch's. Its own limits (`MAX_NESTING` and `MAX_CHAIN` in
    // `lang/parser/parser.sq`, `MOST_RUNS` in `run_limits.sq`) have to stop it
    // with an error before the stack ends, which would be a trap.
    config.max_wasm_stack(1 << 20);
    config.wasm_component_model_async(true);

    // Components may import one interface under several names, and say what
    // an import is for (`(implements ..)` and `(external-id ..)`): how a
    // driver declares the device it drives (`wit/virtio.wit`). An engine
    // without this refuses such a component.
    config.wasm_component_model_implements(true);

    // Linear memories are plain heap allocations: no address space
    // reservation, no guard pages, explicit bounds checks, and memories that
    // move when they grow.
    config.signals_based_traps(true);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    config.memory_reservation_for_growth(LINEAR_MEMORY_SPARE);
    config.memory_may_move(true);
    config.memory_init_cow(false);

    // A store's GC heap has addresses of its own: as many as its 32-bit
    // references can name, and a guard after them, of which only what the
    // heap has grown to is mapped (in the kernel, `gc_heap.rs`). So
    // compiled code does not check each access against the heap's size: one
    // past it faults. Those checks took about a third of the time of programs
    // written in Squire. Like a linear memory, a GC heap grows through the
    // store's resource limiter: the limit on each memory and the shared
    // budget apply to it too.
    config.collector(COLLECTOR);
    config.gc_heap_reservation(GC_HEAP_RESERVATION);
    config.gc_heap_guard_size(GC_HEAP_GUARD);
    config.gc_heap_may_move(false);
    // Nothing is mapped at a null reference either, so reading a field of what
    // it refers to finds that out without a check.
    config.gc_heap_null_guard(true);

    // Tables that only help to look into native code from outside: where each
    // instruction comes from in the WebAssembly, how a debugger of the host
    // finds a function's caller, and names for it. A trap's backtrace has the
    // functions' names from the WebAssembly without them. They would take
    // more than a quarter of the room.
    config.generate_address_map(false);
    config.native_unwind_info(false);
    config.debug_symbols(false);
    config
}
