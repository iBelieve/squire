//! Runs a Squire boot image on Wasmtime.
//!
//! The kernel and `squire-mkimage run` (the same thing on a host, for
//! debugging) both call [`boot`] and run the task it returns on their
//! scheduler (`squire-sched`); only printing, the clock and idling differ,
//! and those come from a [`Platform`].
//!
//! The boot image holds:
//!
//! - The compiler component, the one thing compiled on a host, twice:
//!   [`NATIVE_COMPILER`], native aarch64 code for the kernel, and
//!   [`PULLEY_COMPILER`], Pulley bytecode, to compare with (milestone 7).
//!   Whichever the platform picks ([`CompilerCode`]) compiles everything
//!   else on the device, to Pulley, and composes components. What it
//!   compiles is kept in a [`cache`] for the rest of the boot.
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
//!
//! Init can also link a driver to a device (milestone 8): the device's
//! registers and interrupt line, through `squire:hw/device` (see
//! [`devices`]), or a virtio device, whose queues and DMA memory the kernel
//! owns, through `squire:virtio/device` (see [`virtio`]). And it says what happens when an instance traps: the
//! instance is gone, the call that trapped fails (its caller gets an error
//! where the function has one), and the instance stays stopped or a fresh
//! one takes its place, up to [`MAX_RESTARTS`] times a minute.
//!
//! All of it runs as tasks on the kernel's scheduler (milestone 6). Every
//! call into WebAssembly is async: a guest gives the CPU back when it waits
//! (for a timer, or for a busy component it calls) and when the timer
//! interrupt advances the engine's epoch, so guests that never wait share
//! the CPU too. Init can spawn an instance's `run` as a task of its own,
//! which keeps running after init is done.

#![no_std]

extern crate alloc;

pub mod cache;
pub mod devices;
mod init;
mod table;
pub mod virtio;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use squire_link::Links;
use squire_sched::Handle;
use wasmtime::component::{Accessor, Component, HasSelf, Linker};
use wasmtime::{
    Engine, ResourceLimiter, Result, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline, bail,
};

/// Bindings for the compiler component (`wit/compiler.wit`).
mod compiler {
    wasmtime::component::bindgen!({
        path: "../../wit/compiler.wit",
        exports: { default: async },
    });
}

/// Bindings for apps (`wit/console.wit`).
mod console {
    wasmtime::component::bindgen!({
        path: "../../wit/console.wit",
        world: "app",
        exports: { default: async },
    });
}

/// Bindings for the kernel's own capabilities, which init can link
/// components to (`wit/init.wit`).
mod capabilities {
    wasmtime::component::bindgen!({
        path: [
            "../../wit/console.wit",
            "../../wit/clock.wit",
            "../../wit/hw.wit",
            "../../wit/virtio.wit",
            "../../wit/init.wit",
        ],
        world: "squire:init/capabilities",
        imports: {
            "squire:clock/timer.wait-for": trappable,
            "squire:hw/irq.[method]line.wait": async | trappable,
            "squire:virtio/virtqueue.[method]queue.wait": async | trappable,
            default: trappable,
        },
        with: {
            "squire:console/console": crate::console::squire::console::console,
            "squire:hw/mmio.registers": crate::devices::Registers,
            "squire:hw/irq.line": crate::devices::Line,
            "squire:virtio/dma.buffer": squire_virtio::Buffer,
            "squire:virtio/virtqueue.queue": crate::virtio::QueueHandle,
        },
    });
}

/// What the runtime needs from wherever it runs: a console, and a clock to
/// schedule by.
pub trait Platform: squire_sched::Clock {
    /// Print a line of the runtime's own.
    fn log(&self, line: fmt::Arguments<'_>);

    /// Print a line that the guest `name` printed through its console. It
    /// is untrusted: the platform has to show it safely, on one line.
    fn guest_line(&self, name: &str, line: &str);

    /// Print `text` after `prefix`. The text may come from a guest (an error
    /// message, a trap with its backtrace) and span lines: the platform has
    /// to show each line safely, the ones after the first indented.
    fn report(&self, prefix: &str, text: &str);

    /// The devices that init can link drivers to. None by default (a host
    /// has no devices to give).
    fn devices(&self) -> &'static [&'static devices::Device] {
        &[]
    }
}

macro_rules! log {
    ($platform:expr, $($arg:tt)*) => { $platform.log(format_args!($($arg)*)) };
}
pub(crate) use log;

/// Where the boot image has the compiler component as native aarch64 code.
pub const NATIVE_COMPILER: &str = "compiler/aarch64.cwasm";

/// Where the boot image has the compiler component as Pulley bytecode.
pub const PULLEY_COMPILER: &str = "compiler/pulley.cwasm";

/// The compiler component, compiled, and the engine to run it in.
pub struct CompilerCode<'a> {
    /// What the code is, for the log: "native aarch64", say.
    pub kind: &'a str,
    /// Wasmtime's output for `engine`: one of the compilers in the boot
    /// image, say.
    pub code: &'a [u8],
    /// An engine for `squire_engine::compiler_config`, or for
    /// `squire_engine::config` if `code` is Pulley bytecode.
    pub engine: &'a Engine,
}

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

/// The timer interface, which the kernel provides.
const TIMER: &str = "squire:clock/timer@0.1.0";

/// The device interface, which the kernel provides with a device.
const DEVICE: &str = "squire:hw/device@0.1.0";

/// The interfaces of a device's resources, which the kernel provides with
/// [`DEVICE`]: a driver imports them too, and the device's link covers
/// them.
const DEVICE_TYPES: [&str; 2] = ["squire:hw/mmio@0.1.0", "squire:hw/irq@0.1.0"];

/// The virtio device interface, which the kernel provides with a virtio
/// device.
const VIRTIO_DEVICE: &str = "squire:virtio/device@0.1.0";

/// The interfaces of a virtio device's resources, which the kernel
/// provides with [`VIRTIO_DEVICE`], as [`DEVICE_TYPES`] for [`DEVICE`].
const VIRTIO_TYPES: [&str; 2] = ["squire:virtio/dma@0.1.0", "squire:virtio/virtqueue@0.1.0"];

/// The most times an instance restarts within [`RESTART_WINDOW_NS`]. After
/// that it stays stopped: a component that traps whenever it starts would
/// otherwise keep the CPU busy restarting.
pub const MAX_RESTARTS: usize = 5;

/// See [`MAX_RESTARTS`]: a minute.
pub const RESTART_WINDOW_NS: u64 = 60_000_000_000;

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

/// Times a guest was preempted: the timer advanced the epoch while it ran,
/// and it yielded to the scheduler.
static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);

/// Times guests were preempted so far.
pub fn preemptions() -> u64 {
    PREEMPTIONS.load(Ordering::Relaxed)
}

/// Load the boot image `files`, for a task that has `compiler` compile init
/// and runs it with `options.args` after its name, on `scheduler`. Init
/// failing or trapping is reported, and the instances it spawned keep
/// running; only a broken boot image, or a compiler or init that will not
/// start, is an error. Components run in `engine`, which is for
/// `squire_engine::config`.
///
/// # Safety
///
/// `compiler.code` is loaded as Wasmtime output for `compiler.engine`,
/// which Wasmtime cannot fully check: it must have been made by
/// `tools/mkimage` with this Wasmtime version and that engine's
/// configuration. The boot image is as trusted as the kernel.
pub unsafe fn boot(
    engine: &Engine,
    compiler: CompilerCode<'_>,
    platform: &'static dyn Platform,
    scheduler: Handle,
    files: &[File<'_>],
    options: &Options<'_>,
) -> Result<impl Future<Output = Result<()>> + Send + use<>> {
    let start = platform.now_ns();
    // SAFETY: the caller vouches for the compiler's code (see above).
    let compiler_component = unsafe { Component::deserialize(compiler.engine, compiler.code)? };
    log!(
        platform,
        "wasm: loaded the compiler component ({} KiB of {} code) in {} ms",
        compiler.code.len() >> 10,
        compiler.kind,
        (platform.now_ns() - start) / 1_000_000
    );

    // Init can read every other file, so keep them (they are small).
    let files: Vec<(String, Arc<[u8]>)> = files
        .iter()
        .filter(|f| !f.name.starts_with("compiler/"))
        .map(|f| (f.name.to_string(), Arc::from(f.data)))
        .collect();
    let args: Vec<String> = options.args.iter().map(ToString::to_string).collect();
    let engine = engine.clone();
    let compiler_engine = compiler.engine.clone();
    Ok(async move {
        let compiler = Compiler::start(&engine, &compiler_engine, platform, compiler_component).await?;
        init::run(&engine, platform, scheduler, compiler, files, &args).await
    })
}

/// The compiler component, in a store of its own, and what it compiled.
struct Compiler {
    /// The engine for what it compiles.
    engine: Engine,
    /// The engine it runs in.
    compiler_engine: Engine,
    platform: &'static dyn Platform,
    component: Component,
    instance: compiler::Compiler,
    store: Store<StoreLimits>,
    cache: cache::Cache<Component>,
}

impl Compiler {
    /// Instantiate the compiler component, in `compiler_engine`, to compile
    /// for `engine`.
    async fn start(
        engine: &Engine,
        compiler_engine: &Engine,
        platform: &'static dyn Platform,
        component: Component,
    ) -> Result<Self> {
        let (store, instance) = Self::instantiate(compiler_engine, &component).await?;
        Ok(Compiler {
            engine: engine.clone(),
            compiler_engine: compiler_engine.clone(),
            platform,
            component,
            instance,
            store,
            cache: cache::Cache::default(),
        })
    }

    /// A fresh instance of the compiler component.
    async fn instantiate(
        compiler_engine: &Engine,
        component: &Component,
    ) -> Result<(Store<StoreLimits>, compiler::Compiler)> {
        let mut store = Store::new(compiler_engine, limits(COMPILER_MEMORY));
        store.limiter(|limits| limits);
        preempt_on_tick(&mut store);
        let instance =
            compiler::Compiler::instantiate_async(&mut store, component, &Linker::new(compiler_engine))
                .await?;
        Ok((store, instance))
    }

    /// Compile `wasm` (a component called `name`) on the device, unless it
    /// was compiled before this boot (see [`cache`]). An error is a message
    /// for whoever asked: the compiler's own error message, or its trap
    /// (say, running out of memory on a big input).
    async fn compile(&mut self, name: &str, wasm: &[u8]) -> Result<Result<Component, String>> {
        let start = self.platform.now_ns();
        let key = self.cache.key(wasm);
        if let Some(component) = self.cache.get(&key) {
            log!(
                self.platform,
                "wasm: {name} ({} bytes) is in the compile cache ({}), found in {} us",
                wasm.len(),
                key.short(),
                (self.platform.now_ns() - start) / 1_000,
            );
            return Ok(Ok(component));
        }
        let preempted_before = preemptions();
        let result = self.instance.call_compile_component(&mut self.store, wasm).await;
        let compiled = match self.result(&format!("compile {name}"), result).await? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        log!(
            self.platform,
            "wasm: compiled {name} ({} bytes) on the device in {} ms ({} preemptions)",
            wasm.len(),
            (self.platform.now_ns() - start) / 1_000_000,
            preemptions() - preempted_before,
        );
        // SAFETY: deserializing trusts the bytes to be Wasmtime output for
        // this engine. They come from the compiler component, which uses
        // the same Wasmtime and configuration. Pulley bytecode is trusted
        // like native code, so the compiler is part of the trusted
        // computing base (see the planning doc).
        let component = unsafe { Component::deserialize(&self.engine, &compiled)? };
        self.cache.insert(key, component.clone(), compiled.len());
        Ok(Ok(component))
    }

    /// Compose `socket` with `plugs` (see `wit/compiler.wit`).
    async fn compose(
        &mut self,
        name: &str,
        socket: &[u8],
        plugs: &[Vec<u8>],
    ) -> Result<Result<Vec<u8>, String>> {
        let result = self.instance.call_compose(&mut self.store, socket, plugs).await;
        self.result(&format!("compose {name}"), result).await
    }

    /// What the compiler gave back for `what` ("compile x"). After a trap
    /// the compiler instance cannot be used again, so it is replaced; only
    /// failing to start it again is an error.
    async fn result(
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
                // The cache stays: what is in it was compiled before.
                (self.store, self.instance) =
                    Self::instantiate(&self.compiler_engine, &self.component).await?;
                Ok(Err(format!("the compiler trapped: {}", trap.root_cause())))
            }
        }
    }
}

/// A component instance's store data: its name, limits, kernel links, and
/// the device it drives, if it is a driver.
struct Guest {
    name: String,
    limits: Limits,
    links: Links<Guest>,
    /// Declared before `buffers`, so a virtio device is reset before any
    /// of its memory goes back (the buffers in the table are not in
    /// flight, but this keeps the rule simple).
    device: Option<devices::Claim>,
    /// A virtio driver's DMA buffers, by handle.
    buffers: table::Table<squire_virtio::Buffer>,
    /// The memory they take, in flight or not (see
    /// [`virtio::DMA_BUDGET`]).
    dma_used: usize,
    platform: &'static dyn Platform,
    scheduler: Handle,
    /// Its `wait-for` calls in progress (see [`MAX_TIMERS`]).
    timers: Arc<AtomicUsize>,
}

/// The most `wait-for` calls one instance can have in progress at once.
pub const MAX_TIMERS: usize = 256;

impl Guest {
    /// The data for the guest `name`, taking memory from `budget`.
    fn new(platform: &'static dyn Platform, scheduler: &Handle, name: &str, budget: &Budget) -> Guest {
        Guest {
            name: name.into(),
            limits: Limits::new(budget),
            links: Links::new(scheduler.clone(), Default::default()),
            device: None,
            buffers: table::Table::new(virtio::MAX_BUFFERS),
            dma_used: 0,
            platform,
            scheduler: scheduler.clone(),
            timers: Arc::default(),
        }
    }

    /// A store for `guest`, with its limits, preempted by the timer.
    fn store(engine: &Engine, guest: Guest) -> Store<Guest> {
        let mut store = Store::new(engine, guest);
        store.limiter(|guest| &mut guest.limits);
        preempt_on_tick(&mut store);
        store
    }
}

impl console::squire::console::console::Host for Guest {
    fn print(&mut self, line: String) {
        self.platform.guest_line(&self.name, &line);
    }
}

impl capabilities::squire::clock::clock::Host for Guest {
    fn now(&mut self) -> Result<u64> {
        Ok(self.platform.now_ns())
    }
}

impl capabilities::squire::clock::timer::Host for Guest {}

impl<T> capabilities::squire::clock::timer::HostWithStore<T> for HasSelf<Guest> {
    /// A trap past [`MAX_TIMERS`] waits at once: each is a timer in the
    /// kernel's heap, outside the guest's memory limit.
    async fn wait_for(accessor: &Accessor<T, Self>, ns: u64) -> Result<()> {
        let (sleep, timers) = accessor.with(|mut access| {
            let guest = access.get();
            (guest.scheduler.sleep(ns), guest.timers.clone())
        });
        // Counted until done, or until the guest cancels the call.
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let counted = Counted(timers);
        if counted.0.fetch_add(1, Ordering::AcqRel) >= MAX_TIMERS {
            bail!("too many timers at once (at most {MAX_TIMERS})");
        }
        sleep.await;
        drop(counted);
        Ok(())
    }
}

/// Link `interface` to the kernel's own implementation of it in `linker`.
/// An error if the kernel does not provide it, or only with a device.
fn link_to_kernel(linker: &mut Linker<Guest>, interface: &str) -> Result<()> {
    match interface {
        CONSOLE => console::squire::console::console::add_to_linker::<_, HasSelf<_>>(linker, |g| g),
        CLOCK => capabilities::squire::clock::clock::add_to_linker::<_, HasSelf<_>>(linker, |g| g),
        TIMER => capabilities::squire::clock::timer::add_to_linker::<_, HasSelf<_>>(linker, |g| g),
        DEVICE | VIRTIO_DEVICE => bail!("the kernel provides {interface} only with a device"),
        _ if DEVICE_TYPES.contains(&interface) || VIRTIO_TYPES.contains(&interface) => {
            bail!("the kernel provides {interface} with a device")
        }
        _ => bail!("the kernel does not provide {interface}"),
    }
}

/// Link `interface`, which must be the one `device` provides
/// (`squire:hw/device` or `squire:virtio/device`), to the kernel's
/// implementation of it in `linker`, with the interfaces of its resources.
fn link_to_device(linker: &mut Linker<Guest>, device: &devices::Device, interface: &str) -> Result<()> {
    use capabilities::squire::{hw, virtio};
    let provided = device.interface();
    if interface != provided {
        bail!("{} provides {provided}, not {interface}", device.name);
    }
    match device.kind {
        devices::Kind::Registers { .. } => {
            hw::mmio::add_to_linker::<_, HasSelf<_>>(linker, |g| g)?;
            hw::irq::add_to_linker::<_, HasSelf<_>>(linker, |g| g)?;
            hw::device::add_to_linker::<_, HasSelf<_>>(linker, |g| g)
        }
        devices::Kind::Virtio { .. } => {
            virtio::dma::add_to_linker::<_, HasSelf<_>>(linker, |g| g)?;
            virtio::virtqueue::add_to_linker::<_, HasSelf<_>>(linker, |g| g)?;
            virtio::device::add_to_linker::<_, HasSelf<_>>(linker, |g| g)
        }
    }
}

/// Have a store's guests yield to the scheduler whenever the timer advances
/// the epoch, so that they get one tick's worth of CPU at a time, and count
/// each time.
fn preempt_on_tick<T: 'static>(store: &mut Store<T>) {
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|_| {
        PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
        Ok(UpdateDeadline::Yield(1))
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
