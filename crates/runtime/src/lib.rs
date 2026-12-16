//! Runs a Squire boot image on Wasmtime.
//!
//! The kernel and `squire-mkimage run` (the same thing on a host, for
//! debugging) both call [`run_boot_image`]; only printing and the clock
//! differ, and those come from a [`Platform`].
//!
//! The boot image holds:
//!
//! - `compiler.cwasm`: the compiler component, already compiled to Pulley.
//!   It compiles everything else on the device, and composes components.
//! - `system/init.wasm`: init, the root component (`system/init`).
//! - Everything else init asks for: the composition graph
//!   (`system/boot.graph`) and the components it names, such as
//!   `apps/hello.wasm`.
//!
//! The runtime compiles init and starts it with two imports: the console,
//! and `squire:init/kernel` (`wit/init.wit`), which only init gets. Through
//! it, init compiles components, composes them, starts instances of them
//! with each import linked to the kernel or to another instance (see
//! [`squire_link`]), and runs them (milestone 5). Nothing else is started
//! by the runtime, so what init links is all that any component can do.

#![no_std]

extern crate alloc;

mod init;

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use squire_link::Links;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{
    Engine, ResourceLimiter, Result, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline, bail,
};

/// Bindings for the compiler component (`wit/compiler.wit`).
mod compiler {
    wasmtime::component::bindgen!({ path: "../../wit/compiler.wit" });
}

/// Bindings for apps (`wit/console.wit`).
mod console {
    wasmtime::component::bindgen!({ path: "../../wit/console.wit", world: "app" });
}

/// Bindings for the kernel's own capabilities, which init can link
/// components to (`wit/init.wit`).
mod capabilities {
    wasmtime::component::bindgen!({
        path: ["../../wit/console.wit", "../../wit/clock.wit", "../../wit/init.wit"],
        world: "squire:init/capabilities",
        with: { "squire:console/console": crate::console::squire::console::console },
    });
}

/// What the runtime needs from wherever it runs.
pub trait Platform: Sync {
    /// Print a line of the runtime's own.
    fn log(&self, line: fmt::Arguments<'_>);

    /// Print a line that the guest `name` printed through its console. It
    /// is untrusted: the platform has to show it safely, on one line.
    fn guest_line(&self, name: &str, line: &str);

    /// Print `text` after `prefix`. The text may come from a guest (an error
    /// message, a trap with its backtrace) and span lines: the platform has
    /// to show each line safely, the ones after the first indented.
    fn report(&self, prefix: &str, text: &str);

    /// A clock, in nanoseconds from any starting point.
    fn now_ns(&self) -> u64;
}

macro_rules! log {
    ($platform:expr, $($arg:tt)*) => { $platform.log(format_args!($($arg)*)) };
}
pub(crate) use log;

/// One file in the boot image.
#[derive(Clone, Copy)]
pub struct File<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

/// How to run the boot image.
pub struct Options<'a> {
    /// Arguments for init, after its name.
    pub args: &'a [&'a str],
}

/// The console interface, which the kernel provides.
const CONSOLE: &str = "squire:console/console@0.1.0";

/// The clock interface, which the kernel provides.
const CLOCK: &str = "squire:clock/clock@0.1.0";

/// Where init is in the boot image.
pub const INIT: &str = "system/init.wasm";

/// Each component instance's memory limit.
pub const APP_MEMORY: usize = 64 << 20;

/// The memory all component instances share, init's included (not the
/// compiler's). Sized for QEMU's 1 GiB: the kernel heap is about 870 MiB,
/// and the compiler, compiled code and growing memories (which briefly need
/// their old and new size at once) need the rest.
pub const INSTANCES_MEMORY: usize = 256 << 20;

/// The compiler's memory limit. It is trusted code, but its input is not.
pub const COMPILER_MEMORY: usize = 256 << 20;

/// Epoch deadlines reached by guests, counted for the log. A guest that
/// reaches its deadline is where a scheduler will preempt it later
/// (milestone 6); for now it just carries on.
static YIELDS: AtomicU64 = AtomicU64::new(0);

/// Epoch deadlines reached by guests so far.
pub fn yields() -> u64 {
    YIELDS.load(Ordering::Relaxed)
}

/// Compile init from the boot image `files` and run it, with `options.args`
/// after its name. Init failing or trapping is reported; only a broken boot
/// image, or a compiler or init that will not start, is an error.
///
/// # Safety
///
/// `compiler.cwasm` in `files` is loaded as Wasmtime output for `engine`,
/// which Wasmtime cannot fully check: it must have been made by
/// `tools/mkimage` with this Wasmtime version and `squire_engine::config()`.
/// The boot image is as trusted as the kernel.
pub unsafe fn run_boot_image(
    engine: &Engine,
    platform: &'static dyn Platform,
    files: &[File<'_>],
    options: &Options<'_>,
) -> Result<()> {
    let start = platform.now_ns();
    let Some(cwasm) = files.iter().find(|f| f.name == "compiler.cwasm") else {
        bail!("the boot image has no compiler.cwasm");
    };
    // SAFETY: the caller vouches for the boot image (see above).
    let compiler_component = unsafe { Component::deserialize(engine, cwasm.data)? };
    let compiler = Compiler::start(engine, platform, compiler_component)?;
    log!(
        platform,
        "wasm: loaded the compiler component ({} KiB of Pulley bytecode) in {} ms",
        cwasm.data.len() >> 10,
        (platform.now_ns() - start) / 1_000_000
    );

    // Init can read every other file, so keep them (they are small).
    let files: Vec<(String, Rc<[u8]>)> = files
        .iter()
        .filter(|f| f.name != "compiler.cwasm")
        .map(|f| (f.name.to_string(), Rc::from(f.data)))
        .collect();
    init::run(engine, platform, compiler, files, options.args)
}

/// The compiler component, in a store of its own.
struct Compiler {
    engine: Engine,
    platform: &'static dyn Platform,
    component: Component,
    instance: compiler::Compiler,
    store: Store<StoreLimits>,
}

impl Compiler {
    /// Instantiate the compiler component.
    fn start(engine: &Engine, platform: &'static dyn Platform, component: Component) -> Result<Self> {
        let mut store = Store::new(engine, limits(COMPILER_MEMORY));
        store.limiter(|limits| limits);
        count_epochs(&mut store);
        let instance = compiler::Compiler::instantiate(&mut store, &component, &Linker::new(engine))?;
        Ok(Compiler {
            engine: engine.clone(),
            platform,
            component,
            instance,
            store,
        })
    }

    /// Compile `wasm` (a component called `name`) on the device. An error is
    /// a message for whoever asked: the compiler's own error message, or its
    /// trap (say, running out of memory on a big input).
    fn compile(&mut self, name: &str, wasm: &[u8]) -> Result<Result<Component, String>> {
        let start = self.platform.now_ns();
        let yields_before = yields();
        let result = self.instance.call_compile_component(&mut self.store, wasm);
        let compiled = match self.result(&format!("compile {name}"), result)? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        log!(
            self.platform,
            "wasm: compiled {name} ({} bytes) on the device in {} ms ({} epoch ticks)",
            wasm.len(),
            (self.platform.now_ns() - start) / 1_000_000,
            yields() - yields_before,
        );
        // SAFETY: deserializing trusts the bytes to be Wasmtime output for
        // this engine. They come from the compiler component, which uses
        // the same Wasmtime and configuration. Pulley bytecode is trusted
        // like native code, so the compiler is part of the trusted
        // computing base (see the planning doc).
        Ok(Ok(unsafe { Component::deserialize(&self.engine, &compiled)? }))
    }

    /// Compose `socket` with `plugs` (see `wit/compiler.wit`).
    fn compose(&mut self, name: &str, socket: &[u8], plugs: &[Vec<u8>]) -> Result<Result<Vec<u8>, String>> {
        let result = self.instance.call_compose(&mut self.store, socket, plugs);
        self.result(&format!("compose {name}"), result)
    }

    /// What the compiler gave back for `what` ("compile x"). After a trap
    /// the compiler instance cannot be used again, so it is replaced; only
    /// failing to start it again is an error.
    fn result(
        &mut self,
        what: &str,
        result: Result<Result<Vec<u8>, String>>,
    ) -> Result<Result<Vec<u8>, String>> {
        match result {
            Ok(result) => Ok(result),
            Err(trap) => {
                self.platform.report(
                    &format!("wasm: the compiler trapped trying to {what}: "),
                    &format!("{trap:?}"),
                );
                *self = Compiler::start(&self.engine, self.platform, self.component.clone())?;
                Ok(Err(format!("the compiler trapped: {}", trap.root_cause())))
            }
        }
    }
}

/// A component instance's store data: its name, limits and kernel links.
struct Guest {
    name: String,
    limits: Limits,
    links: Links<Guest>,
    platform: &'static dyn Platform,
}

impl Guest {
    /// A store for the guest `name`, with its limits, taking memory from
    /// `budget`.
    fn store(engine: &Engine, platform: &'static dyn Platform, name: &str, budget: &Budget) -> Store<Guest> {
        let guest = Guest {
            name: name.into(),
            limits: Limits::new(budget),
            links: Links::new(),
            platform,
        };
        let mut store = Store::new(engine, guest);
        store.limiter(|guest| &mut guest.limits);
        count_epochs(&mut store);
        store
    }
}

impl console::squire::console::console::Host for Guest {
    fn print(&mut self, line: String) {
        self.platform.guest_line(&self.name, &line);
    }
}

impl capabilities::squire::clock::clock::Host for Guest {
    fn now(&mut self) -> u64 {
        self.platform.now_ns()
    }
}

/// Link `interface` to the kernel's own implementation of it in `linker`.
/// An error if the kernel does not provide it.
fn link_to_kernel(linker: &mut Linker<Guest>, interface: &str) -> Result<()> {
    match interface {
        CONSOLE => console::squire::console::console::add_to_linker::<_, HasSelf<_>>(linker, |g| g),
        CLOCK => capabilities::squire::clock::clock::add_to_linker::<_, HasSelf<_>>(linker, |g| g),
        _ => bail!("the kernel does not provide {interface}"),
    }
}

/// Let a store's guests run indefinitely, counting each epoch they cross.
fn count_epochs<T: 'static>(store: &mut Store<T>) {
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|_| {
        YIELDS.fetch_add(1, Ordering::Relaxed);
        Ok(UpdateDeadline::Continue(1))
    });
}

/// Bytes left of [`INSTANCES_MEMORY`], shared by every instance's store.
/// (An atomic only because Wasmtime wants limiters to be `Send`.)
#[derive(Clone)]
struct Budget(Arc<AtomicUsize>);

impl Budget {
    fn new(bytes: usize) -> Self {
        Budget(Arc::new(AtomicUsize::new(bytes)))
    }

    /// Take `bytes`, if there are that many left.
    fn take(&self, bytes: usize) -> bool {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(bytes)
            })
            .is_ok()
    }

    fn give_back(&self, bytes: usize) {
        self.0.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// An instance's limits: its own ([`limits`]), and what its memories and
/// tables take from the shared [`Budget`], so that many instances together
/// cannot run the kernel heap dry either. What a store took goes back when
/// it is dropped.
struct Limits {
    own: StoreLimits,
    budget: Budget,
    /// Bytes this store took from the budget.
    taken: usize,
    /// Bytes taken for the growth in progress, given back if it fails.
    growing: usize,
}

impl Limits {
    fn new(budget: &Budget) -> Self {
        Limits {
            own: limits(APP_MEMORY),
            budget: budget.clone(),
            taken: 0,
            growing: 0,
        }
    }

    /// Take `bytes` more from the budget, if the store's own limit allowed
    /// the growth.
    fn take(&mut self, allowed: bool, bytes: usize) -> bool {
        self.growing = 0;
        if !allowed || !self.budget.take(bytes) {
            return false;
        }
        self.taken += bytes;
        self.growing = bytes;
        true
    }

    /// Give back what the failed growth took.
    fn grow_failed(&mut self) {
        self.budget.give_back(self.growing);
        self.taken -= self.growing;
        self.growing = 0;
    }
}

impl ResourceLimiter for Limits {
    fn memory_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> Result<bool> {
        let allowed = self.own.memory_growing(current, desired, maximum)?;
        Ok(self.take(allowed, desired.saturating_sub(current)))
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> Result<()> {
        self.grow_failed();
        self.own.memory_grow_failed(error)
    }

    fn table_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> Result<bool> {
        let allowed = self.own.table_growing(current, desired, maximum)?;
        // Wasmtime takes a pointer's worth of memory per table element.
        let bytes = desired
            .saturating_sub(current)
            .saturating_mul(core::mem::size_of::<usize>());
        Ok(self.take(allowed, bytes))
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> Result<()> {
        self.grow_failed();
        self.own.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.own.instances()
    }

    fn tables(&self) -> usize {
        self.own.tables()
    }

    fn memories(&self) -> usize {
        self.own.memories()
    }
}

impl Drop for Limits {
    fn drop(&mut self) {
        self.budget.give_back(self.taken);
    }
}

/// Limits for a store, so a guest cannot run the kernel heap dry: Wasmtime
/// allocates linear memories and tables on the heap, and an allocation
/// failure there panics the kernel. With `memory_may_move`, growing a
/// memory briefly needs its old and new size at once.
fn limits(memory_size: usize) -> StoreLimits {
    StoreLimitsBuilder::new()
        .memory_size(memory_size)
        .memories(4)
        .instances(32)
        .tables(32)
        .table_elements(1 << 16)
        .build()
}

#[cfg(test)]
mod tests {
    use super::{APP_MEMORY, Budget, Limits};
    use wasmtime::ResourceLimiter;

    const MIB: usize = 1 << 20;

    fn left(budget: &Budget) -> usize {
        budget.0.load(core::sync::atomic::Ordering::Relaxed)
    }

    #[test]
    fn instances_share_one_memory_budget() {
        let budget = Budget::new(100 * MIB);
        let mut a = Limits::new(&budget);
        let mut b = Limits::new(&budget);
        assert!(a.memory_growing(0, 60 * MIB, None).unwrap());
        // Within b's own limit, but not what is left of the budget.
        assert!(!b.memory_growing(0, 60 * MIB, None).unwrap());
        assert!(b.memory_growing(0, 40 * MIB, None).unwrap());
        assert_eq!(left(&budget), 0);
        // Dropping a store gives its memory back.
        drop(a);
        assert_eq!(left(&budget), 60 * MIB);
        assert!(b.memory_growing(40 * MIB, 50 * MIB, None).unwrap());
        assert_eq!(left(&budget), 50 * MIB);
    }

    #[test]
    fn the_own_limit_still_applies() {
        let budget = Budget::new(1 << 30);
        let mut limits = Limits::new(&budget);
        assert!(!limits.memory_growing(0, APP_MEMORY + 1, None).unwrap());
        assert_eq!(left(&budget), 1 << 30);
    }

    #[test]
    fn failed_growth_gives_back_what_it_took() {
        let budget = Budget::new(10 * MIB);
        let mut limits = Limits::new(&budget);
        assert!(limits.memory_growing(0, 4 * MIB, None).unwrap());
        limits
            .memory_grow_failed(wasmtime::format_err!("out of memory"))
            .unwrap();
        assert_eq!(left(&budget), 10 * MIB);
        assert!(limits.table_growing(0, 1024, None).unwrap());
        assert_eq!(left(&budget), 10 * MIB - 1024 * size_of::<usize>());
        drop(limits);
        assert_eq!(left(&budget), 10 * MIB);
    }
}
