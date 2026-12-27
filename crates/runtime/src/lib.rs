//! Runs a Squire boot image on Wasmtime.
//!
//! The kernel calls [`boot`] and runs the task it returns on its scheduler
//! (`squire-sched`). It gives the runtime a console, a clock and its devices
//! as a [`Platform`], so that this crate's tests run on a host.
//!
//! The boot image holds:
//!
//! - The compiler component ([`COMPILER`]), compiled on a host to native
//!   aarch64 code. It compiles the rest on the device and composes
//!   components. Components run as native
//!   code from Winch first, and from Cranelift once the compiler has
//!   recompiled them in the background ([`compiler`]). What it compiles is
//!   kept in a [`cache`] for the rest of the boot.
//! - Init and the services that boot starts (the block driver, the store,
//!   the shell and others; `tools/build-image.sh` lists them),
//!   precompiled on the host with Cranelift too, so that the device need
//!   not compile them at every boot ([`precompiled`]).
//! - `system/init.wasm`: init, the root component (`system/init`).
//! - Everything else init asks for: the composition graph
//!   (`system/boot.sqd`) and the components it names, such as
//!   `apps/hello.wasm`.
//!
//! The runtime starts init with two imports: the console,
//! and `squire:init/kernel` (`wit/init.wit`), which only init gets. Through
//! it, init compiles components, composes them, starts instances of them
//! with each import linked to the kernel or to another instance (see
//! [`squire_link`]), and runs them. Nothing else is started by the runtime,
//! so what init links is all that any component can do.
//!
//! Init can also link a driver to a device: the device's registers and
//! interrupt line, through `squire:hw/device` (see [`devices`]), or a virtio
//! device, whose queues and DMA memory the kernel owns, through
//! `squire:virtio/device` (see [`virtio`]). The driver's import says which
//! device it is for, and gets no other. And it says what happens when an
//! instance traps: the instance is gone, the call that trapped fails (its
//! caller gets an error where the function has one), and the instance stays
//! stopped or a fresh one takes its place, up to [`MAX_RESTARTS`] times a
//! minute.
//!
//! All of it runs as tasks on the kernel's scheduler. Every call into
//! WebAssembly is async: a guest gives the CPU back when it waits (for a
//! timer, or for a busy component it calls) and when the timer interrupt
//! advances the engine's epoch, so guests that never wait share the CPU
//! too. Init can spawn an instance's `run` as a task of its own, which
//! keeps running after init is done.

#![no_std]

extern crate alloc;

pub mod cache;
pub mod compiler;
pub mod devices;
mod init;
mod instances;
mod launch;
mod memory;
mod output;
pub mod precompiled;
pub mod shared;
mod table;
pub mod virtio;

pub use compiler::Engines;

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use squire_link::Links;
use squire_sched::Handle;
use wasmtime::component::{Accessor, Component, ComponentType, HasSelf, Linker, Lower};
use wasmtime::{
    Engine, ResourceLimiter, Result, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline, bail,
};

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
            "../../wit/shared.wit",
            "../../wit/virtio.wit",
            "../../wit/launch.wit",
            "../../wit/power.wit",
            "../../wit/init.wit",
        ],
        world: "squire:init/capabilities",
        // A driver can import a device under a name of its own, and so
        // several devices: each import is linked with its device's slot.
        named_imports: {
            "squire:hw/device": crate::devices::Slot,
            "squire:virtio/device": crate::devices::Slot,
        },
        imports: {
            "squire:clock/timer.wait-for": trappable,
            "squire:hw/irq.[method]line.wait": trappable,
            "squire:virtio/virtqueue.[method]queue.wait": async | trappable,
            "squire:virtio/virtqueue.[method]queue.wait-up-to": trappable,
            "squire:launch/launcher.[method]instance.output": trappable,
            "squire:virtio/gpu.attach-backing": async | trappable,
            "squire:launch/launcher": async | trappable,
            default: trappable,
        },
        with: {
            "squire:console/console": crate::console::squire::console::console,
            "squire:hw/mmio.registers": crate::devices::Registers,
            "squire:hw/irq.line": crate::devices::Line,
            "squire:virtio/dma.buffer": squire_virtio::Buffer,
            "squire:virtio/virtqueue.queue": crate::virtio::QueueHandle,
            "squire:virtio/gpu.backing": squire_virtio::Backing,
            "squire:shared/memory.shared-buffer": squire_link::SharedBuffer,
            "squire:launch/launcher.component": crate::launch::Component,
            "squire:launch/launcher.instance": crate::launch::Instance,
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

    /// Seconds since 1970-01-01 00:00 UTC, or 0 if that is not known: for
    /// `squire:clock/wall-clock`.
    fn unix_time(&self) -> u64;

    /// It is now `ns` nanoseconds after 1970-01-01 00:00 UTC
    /// (`squire:clock/set-clock`): [`Platform::unix_time`] counts on from there.
    fn set_unix_time(&self, ns: u64);

    /// Make `change` once [`compiled_code_is_saved`], for the instance `asker`
    /// (`squire:power/power`), or say why the machine cannot. By default it
    /// cannot.
    fn change_power(&self, _asker: &str, _change: PowerChange) -> Result<(), &'static str> {
        Err("there is no machine to power off or restart")
    }

    /// The devices that init can link drivers to. None by default.
    fn devices(&self) -> &'static [&'static devices::Device] {
        &[]
    }
}

/// What can happen to the machine's power.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerChange {
    Off,
    /// Off, and on again.
    Restart,
}

impl PowerChange {
    /// What the log calls making the change.
    pub fn doing(self) -> &'static str {
        match self {
            PowerChange::Off => "powering off",
            PowerChange::Restart => "restarting",
        }
    }
}

macro_rules! log {
    ($platform:expr, $($arg:tt)*) => { $platform.log(format_args!($($arg)*)) };
}
pub(crate) use log;

/// Where the boot image has the compiler component as native aarch64 code.
pub const COMPILER: &str = "compiler/aarch64.cwasm";

/// Where the boot image has the key that signs compiled components kept
/// on disk (see [`cache::seal`]): 32 random bytes, new with every boot
/// image. Like everything under `compiler/`, no component can read it.
pub const CACHE_KEY: &str = "compiler/cache.key";

/// One file in the boot image.
#[derive(Clone, Copy)]
pub struct File<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

/// The console interface, which the kernel provides.
pub const CONSOLE: &str = "squire:console/console@0.1.0";

/// The clock interface, which the kernel provides.
pub const CLOCK: &str = "squire:clock/clock@0.1.0";

/// The timer interface, which the kernel provides.
pub const TIMER: &str = "squire:clock/timer@0.1.0";

/// The wall clock interface, which the kernel provides.
pub const WALL_CLOCK: &str = "squire:clock/wall-clock@0.1.0";

/// The interface that sets the wall clock, which the kernel provides.
pub const SET_CLOCK: &str = "squire:clock/set-clock@0.1.0";

/// The launcher interface, which the kernel provides.
pub const LAUNCHER: &str = "squire:launch/launcher@0.1.0";

/// The power interface, which the kernel provides.
pub const POWER: &str = "squire:power/power@0.1.0";

/// The interface of the buffers that components share, which the kernel
/// provides.
pub use squire_link::MEMORY;

/// What a component can ask about its own links (`wit/link.wit`): the kernel
/// gives it to each one that imports it.
pub const LINK: &str = "squire:link/optional@0.1.0";

/// The device interface, which the kernel provides with a device.
pub const DEVICE: &str = "squire:hw/device@0.1.0";

/// The interfaces of a device's resources, which the kernel provides with
/// [`DEVICE`]: a driver imports them too, and the device's link covers
/// them.
pub const DEVICE_TYPES: [&str; 2] = [MMIO, IRQ];
const MMIO: &str = "squire:hw/mmio@0.1.0";
const IRQ: &str = "squire:hw/irq@0.1.0";

/// The virtio device interface, which the kernel provides with a virtio
/// device.
pub const VIRTIO_DEVICE: &str = "squire:virtio/device@0.1.0";

/// The interfaces of a virtio device's resources, which the kernel
/// provides with [`VIRTIO_DEVICE`], as [`DEVICE_TYPES`] for [`DEVICE`].
/// (`squire:virtio/gpu` goes with every virtio device, but only a GPU's
/// driver can use it.)
pub const VIRTIO_TYPES: [&str; 3] = [DMA, VIRTQUEUE, GPU];
const DMA: &str = "squire:virtio/dma@0.1.0";
const VIRTQUEUE: &str = "squire:virtio/virtqueue@0.1.0";
const GPU: &str = "squire:virtio/gpu@0.1.0";

/// The most times an instance restarts within [`RESTART_WINDOW_NS`]. After
/// that it stays stopped: a component that traps whenever it starts would
/// otherwise keep the CPU busy restarting.
pub const MAX_RESTARTS: usize = 5;

/// See [`MAX_RESTARTS`]: a minute.
pub const RESTART_WINDOW_NS: u64 = 60_000_000_000;

/// Where init is in the boot image.
pub const INIT: &str = "system/init.wasm";

/// The limit on each memory of a component instance: each linear memory,
/// and its GC heap.
pub const APP_MEMORY: usize = 64 << 20;

/// The memory all component instances share, init's included (not the
/// compilers'). Sized for QEMU's 1 GiB: the kernel heap is about 870 MiB.
/// The rest goes to the two compilers (256 + 128 MiB), the compile cache
/// (64 MiB), the compilers' own code (about 50 MiB), precompiled code (the
/// shared JavaScript engine's is about 75 MiB), and growing memories, which
/// briefly need their old and new size at once.
pub const INSTANCES_MEMORY: usize = 256 << 20;

/// The compiler's memory limit. It is trusted code, but its input is not.
/// A JavaScript engine (SpiderMonkey, about 14 MiB of code) would need
/// about 1 GiB even with Winch, so it is precompiled on the host and shared
/// by every TypeScript app instead.
pub const COMPILER_MEMORY: usize = 256 << 20;

/// The background compiler's memory limit, which runs alongside the
/// foreground compiler: less than [`COMPILER_MEMORY`], so that the two fit in
/// the heap together. A component too big to optimize within it keeps its
/// baseline code.
pub const BACKGROUND_COMPILER_MEMORY: usize = 128 << 20;

/// The biggest component the background compiler optimizes: what is bigger
/// keeps its baseline code. Something as big as a JavaScript engine would
/// take Cranelift over 12 minutes under QEMU, and more memory than the
/// background compiler gets.
pub const OPTIMIZE_MAX_BYTES: usize = 4 << 20;

/// Times a guest was preempted: the timer advanced the epoch while it ran,
/// and it yielded to the scheduler.
static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);

/// Times guests were preempted so far.
pub fn preemptions() -> u64 {
    PREEMPTIONS.load(Ordering::Relaxed)
}

/// Tasks that are writing compiled code to disk.
static SAVE_TASKS: AtomicUsize = AtomicUsize::new(0);

/// Whether no compiled code waits to go to disk. The kernel waits for this
/// before it powers off, so that the next boot finds on disk what this one
/// compiled. It does not wait for the background compiler: code that is not
/// optimized yet works too, and the next boot can optimize it.
pub fn compiled_code_is_saved() -> bool {
    SAVE_TASKS.load(Ordering::Acquire) == 0
}

/// A task that writes compiled code to disk, counted in
/// [`compiled_code_is_saved`] from when it is made, before the task is
/// spawned, until it is dropped, when the task ends.
pub(crate) struct SaveTask(());

impl SaveTask {
    pub(crate) fn start() -> SaveTask {
        SAVE_TASKS.fetch_add(1, Ordering::AcqRel);
        SaveTask(())
    }
}

impl Drop for SaveTask {
    fn drop(&mut self) {
        SAVE_TASKS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Load the boot image `files`, for a task that runs init with `args`
/// after its name, on `scheduler`. Init
/// failing or trapping is reported, and the instances it spawned keep
/// running; only a broken boot image, or a compiler or init that will not
/// start, is an error. Components run in `engines`.
///
/// # Safety
///
/// The compiler ([`COMPILER`]) and the components precompiled in the boot
/// image ([`precompiled`]) are loaded as Wasmtime output for
/// `engines.optimized`, which Wasmtime cannot fully check: they must have
/// been made by `tools/mkimage` with this Wasmtime version and that
/// engine's configuration. The boot image is as trusted as the kernel.
pub unsafe fn boot(
    engines: Engines,
    platform: &'static dyn Platform,
    scheduler: Handle,
    files: &[File<'_>],
    args: &[&str],
) -> Result<impl Future<Output = Result<()>> + Send + use<>> {
    let start = platform.now_ns();
    let Some(compiler_file) = files.iter().find(|f| f.name == COMPILER) else {
        bail!("the boot image has no {COMPILER}");
    };
    // SAFETY: the caller vouches for the compiler's code (see above).
    let compiler = unsafe { Component::deserialize(&engines.optimized, compiler_file.data)? };
    log!(
        platform,
        "wasm: loaded the compiler component ({} KiB of native aarch64 code) in {} ms",
        compiler_file.data.len() >> 10,
        (platform.now_ns() - start) / 1_000_000
    );

    let all_files = files;
    // Init can read every other file, so keep them (they are small).
    let files: Vec<(String, Arc<[u8]>)> = all_files
        .iter()
        .filter(|f| !f.name.starts_with("compiler/"))
        .map(|f| (f.name.to_string(), Arc::from(f.data)))
        .collect();
    let cache_key = all_files
        .iter()
        .find(|f| f.name == CACHE_KEY)
        .and_then(|f| <[u8; 32]>::try_from(f.data).ok());
    let modules = shared::Modules::new(all_files);
    // SAFETY: the caller vouches for the boot image (see above).
    let precompiled = unsafe { precompiled::Precompiled::load(&engines, platform, all_files, &modules) };
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    Ok(async move {
        let compiler = compiler::Compiler::start(
            engines,
            compiler,
            platform,
            scheduler.clone(),
            compiler::FromImage {
                signing_key: cache_key,
                precompiled,
                modules,
            },
        )
        .await?;
        init::run(platform, scheduler, compiler, files, &args).await
    })
}

/// A component instance's store data: its name, limits, kernel links, and
/// the devices it drives, if it is a driver.
struct Guest {
    name: String,
    limits: Limits,
    links: Links<Guest>,
    /// What the shared buffers that it makes can still take, of
    /// [`APP_MEMORY`] (and of the shared budget).
    shared: Budget,
    /// Its devices, one for each device it imports, by [`devices::Slot`].
    /// Declared before `buffers`, so a virtio device is reset before any
    /// of its memory goes back (the buffers in the table are not in
    /// flight, but this keeps the rule simple).
    devices: Vec<devices::Claim>,
    /// A virtio driver's DMA buffers, by handle.
    buffers: table::Table<squire_virtio::Buffer>,
    /// The memory they take, in flight or not (see
    /// [`virtio::DMA_BUDGET`]).
    dma_used: usize,
    /// A GPU driver's backings, by handle.
    backings: table::Table<squire_virtio::Backing>,
    /// The memory they take, and those the driver dropped after attaching
    /// them (see [`virtio::BACKING_BUDGET`]).
    backing_used: usize,
    platform: &'static dyn Platform,
    scheduler: Handle,
    /// Its `wait-for` calls in progress (see [`MAX_TIMERS`]).
    timers: Arc<AtomicUsize>,
    /// Set when someone stops it: the next timer tick while it runs traps
    /// it.
    stop: Arc<core::sync::atomic::AtomicBool>,
    /// Its optional imports, and why each was not there as it started, if it
    /// was not.
    optional: Vec<(String, Option<Missing>)>,
    /// Its launcher, if it is linked to one.
    launcher: Option<launch::Launcher>,
    /// Where the lines it prints go, if not to the console.
    output: Option<Arc<output::Output>>,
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
            shared: Budget::new(APP_MEMORY),
            devices: Vec::new(),
            buffers: table::Table::new(virtio::MAX_BUFFERS),
            dma_used: 0,
            backings: table::Table::new(virtio::MAX_BACKINGS),
            backing_used: 0,
            platform,
            scheduler: scheduler.clone(),
            timers: Arc::default(),
            stop: Arc::default(),
            optional: Vec::new(),
            launcher: None,
            output: None,
        }
    }

    /// A store for `guest`, with its limits, preempted by the timer, and
    /// trapped by it once someone stops the guest.
    fn store(engine: &Engine, guest: Guest) -> Store<Guest> {
        let mut store = Store::new(engine, guest);
        store.limiter(|guest| &mut guest.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|store| {
            if store.data().stop.load(Ordering::Relaxed) {
                bail!("stopped");
            }
            PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
            Ok(UpdateDeadline::Yield(1))
        });
        store
    }
}

impl console::squire::console::console::Host for Guest {
    fn print(&mut self, line: String) {
        match &self.output {
            Some(output) => output.print(line),
            None => self.platform.guest_line(&self.name, &line),
        }
    }
}

impl capabilities::squire::clock::clock::Host for Guest {
    fn now(&mut self) -> Result<u64> {
        Ok(self.platform.now_ns())
    }
}

impl capabilities::squire::clock::timer::Host for Guest {}

impl capabilities::squire::clock::wall_clock::Host for Guest {
    fn now(&mut self) -> Result<u64> {
        Ok(self.platform.unix_time())
    }
}

impl capabilities::squire::clock::set_clock::Host for Guest {
    fn set(&mut self, ns: u64) -> Result<()> {
        self.platform.set_unix_time(ns);
        Ok(())
    }
}

impl capabilities::squire::power::power::Host for Guest {
    fn off(&mut self) -> Result<Result<(), String>> {
        Ok(self.change_power(PowerChange::Off))
    }

    fn restart(&mut self) -> Result<Result<(), String>> {
        Ok(self.change_power(PowerChange::Restart))
    }
}

impl Guest {
    fn change_power(&self, change: PowerChange) -> Result<(), String> {
        self.platform
            .change_power(&self.name, change)
            .map_err(String::from)
    }
}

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

/// Link the import `name`, of `interface`, to the kernel's own
/// implementation of it in `linker`. An error if the kernel does not provide
/// it, or only with a device.
fn link_to_kernel(linker: &mut Linker<Guest>, name: &str, interface: &str) -> Result<()> {
    use capabilities::squire::{clock, launch, power, shared};
    let linker = &mut linker.instance(name)?;
    match interface {
        CONSOLE => console::squire::console::console::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        CLOCK => clock::clock::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        TIMER => clock::timer::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        WALL_CLOCK => clock::wall_clock::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        SET_CLOCK => clock::set_clock::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        LAUNCHER => launch::launcher::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        POWER => power::power::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        MEMORY => shared::memory::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        DEVICE | VIRTIO_DEVICE => bail!("the kernel provides {interface} only with a device"),
        _ if DEVICE_TYPES.contains(&interface) || VIRTIO_TYPES.contains(&interface) => {
            bail!("the kernel provides {interface} with a device")
        }
        _ => bail!("the kernel does not provide {interface}"),
    }
}

/// Why an optional import is not there, as `wit/link.wit` has it.
#[derive(Clone, Debug, PartialEq, Eq, ComponentType, Lower)]
#[component(variant)]
enum Missing {
    #[component(name = "no-provider")]
    NoProvider,
    #[component(name = "unsupported")]
    Unsupported(String),
    #[component(name = "failed")]
    Failed(String),
}

impl Guest {
    /// Why its import `name` is not there, if it is not.
    fn missing(&self, name: &str) -> Option<&Missing> {
        let import = self.optional.iter().find(|(import, _)| *import == name);
        import.and_then(|(_, missing)| missing.as_ref())
    }
}

/// Link [`LINK`] in `linker`.
fn link_optional(linker: &mut Linker<Guest>) -> Result<()> {
    type Store<'a> = wasmtime::StoreContextMut<'a, Guest>;
    let mut link = linker.instance(LINK)?;
    link.func_wrap("is-available", |store: Store<'_>, (name,): (String,)| {
        Ok((store.data().missing(&name).is_none(),))
    })?;
    link.func_wrap(
        "why-missing",
        |store: Store<'_>, (name,): (String,)| match store.data().missing(&name) {
            Some(why) => Ok((why.clone(),)),
            None => bail!("{name} is not missing"),
        },
    )
}

/// Link the import `name`, of `interface`, to the device in `slot` of the
/// guest's, in `linker`: `squire:hw/device` or `squire:virtio/device`.
fn link_to_device(
    linker: &mut Linker<Guest>,
    name: &str,
    interface: &str,
    slot: devices::Slot,
) -> Result<()> {
    use capabilities::named_imports::squire::{hw, virtio};
    let linker = &mut linker.instance(name)?;
    match interface {
        DEVICE => hw::device::add_to_linker_instance::<_, HasSelf<_>>(linker, slot, |g| g),
        VIRTIO_DEVICE => virtio::device::add_to_linker_instance::<_, HasSelf<_>>(linker, slot, |g| g),
        _ => bail!("no device provides {interface}"),
    }
}

/// Link the import `name`, of `interface`, which has the resources that
/// devices hand out ([`DEVICE_TYPES`] and [`VIRTIO_TYPES`]), in `linker`.
/// Their handles say which device they are of.
fn link_device_types(linker: &mut Linker<Guest>, name: &str, interface: &str) -> Result<()> {
    use capabilities::squire::{hw, virtio};
    let linker = &mut linker.instance(name)?;
    match interface {
        MMIO => hw::mmio::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        IRQ => hw::irq::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        DMA => virtio::dma::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        VIRTQUEUE => virtio::virtqueue::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        GPU => virtio::gpu::add_to_linker_instance::<_, HasSelf<_>>(linker, |g| g),
        _ => bail!("no device provides {interface}"),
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

    /// A store's GC heap grows through its limiter as a linear memory does:
    /// the limit on each memory bounds it, it takes from the shared budget, and
    /// what it took goes back with the store.
    #[test]
    fn memory_limits_bound_the_gc_heap() {
        use wasmtime::{Engine, Instance, Module, Store};

        let budget = Budget::new(1 << 30);
        let engine = Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        // Keeps 64 KiB arrays alive until allocating traps.
        let module = Module::new(
            &engine,
            r#"(module
                (type $bytes (array (mut i8)))
                (type $chunk (struct (field (ref $bytes)) (field (ref null $chunk))))
                (func (export "hog")
                    (local $kept (ref null $chunk))
                    (loop $more
                        (local.set $kept
                            (struct.new $chunk
                                (array.new_default $bytes (i32.const 65536))
                                (local.get $kept)))
                        (br $more))))"#,
        )
        .unwrap();
        let mut store = Store::new(&engine, Limits::new(&budget));
        store.limiter(|limits| limits);
        store.set_epoch_deadline(1);
        let instance = Instance::new(&mut store, &module, &[]).unwrap();
        let hog = instance.get_typed_func::<(), ()>(&mut store, "hog").unwrap();
        let err = hog.call(&mut store, ()).unwrap_err();
        assert!(
            alloc::format!("{err:?}").contains("GC heap out of memory"),
            "{err:?}"
        );
        let taken = (1 << 30) - left(&budget);
        assert!(
            taken > APP_MEMORY / 2 && taken <= APP_MEMORY,
            "the GC heap took {taken} bytes"
        );
        drop(store);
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
