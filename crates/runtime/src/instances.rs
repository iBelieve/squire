//! Starting, running and supervising instances: what init's kernel
//! interface and the launcher capability have in common.
//!
//! Every instance alive is in one registry, whoever started it, so
//! that names stay unique and the number of instances bounded, and so that
//! the launcher can list them all.

use crate::backoff::Backoff;
use crate::compiler::{Compiled, Compiler, Optimizer};
use crate::devices::resource_interfaces;
use crate::devices::{Claim, Device, Slot};
use crate::launch::Grant;
use crate::output::Output;
use crate::{
    APP_MEMORY, Budget, Guest, LINK, Missing, Platform, console, link_device_types, link_optional,
    link_to_device, link_to_kernel,
};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use squire_link::{Callee, Cleanups, Links, Live, Next, Restarted, Supervisor};
use squire_optional::EVERY;
use squire_sched::{Handle, OwnedMutexGuard};
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Component, Instance, Linker};
use wasmtime::{Error, Store, WasmBacktrace};

/// The interface whose `start` an instance runs as it starts, if its
/// component exports it (`wit/lifecycle.wit`): every compiled Squire
/// file's does, its top-level code being its start.
const LIFECYCLE: &str = "squire:lifecycle/lifecycle@0.1.0";

/// The most instances alive at once, whoever started them, and whether
/// they run in the background or not. Their memory is bounded by
/// `INSTANCES_MEMORY`, which they share; this bounds the rest (stores,
/// fiber stacks, links, the kernel's tables).
pub const MAX_INSTANCES: usize = 48;

/// The longest name an instance can have.
pub const MAX_NAME: usize = 64;

/// How long starting an instance waits for callers that are gone to drop
/// the resources they held in their callees (see [`Cleanups`]), so that
/// their callees' memory is back in the budget.
const CLEANUP_WAIT_NS: u64 = 100_000_000;

/// What starting instances takes, shared by init and every launcher.
pub(crate) struct Context {
    pub platform: &'static dyn Platform,
    pub scheduler: Handle,
    /// The memory instances share.
    pub budget: Budget,
    pub cleanups: Cleanups,
    /// The foreground compiler, one compile at a time.
    pub compiler: Arc<squire_sched::Mutex<Compiler>>,
    /// The background compiler, and the compile cache.
    pub optimizer: Optimizer,
    registry: spin::Mutex<Vec<Registered>>,
}

/// An instance alive, for the registry.
struct Registered {
    name: String,
    component: String,
    callee: Weak<Callee<Guest>>,
    spawned: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    /// Set to stop it.
    stop: Arc<AtomicBool>,
    /// Who started it: 0 for init, a launcher's number otherwise.
    owner: usize,
}

impl Registered {
    /// Whether it still counts: someone holds it, and it is not done.
    fn alive(&self) -> bool {
        self.callee.strong_count() > 0 && !self.done.load(Ordering::Acquire)
    }
}

/// An instance alive, as [`Context::instances`] lists it.
pub(crate) struct Listed {
    pub name: String,
    pub component: String,
    pub spawned: bool,
    pub owner: usize,
}

/// A component, which init or a launcher holds a handle to.
#[derive(Clone)]
pub struct Loaded {
    /// A short name for the log, such as `hello` for `apps/hello.wasm`.
    pub(crate) name: String,
    /// Its WebAssembly, for composing and optimizing.
    pub(crate) wasm: Arc<[u8]>,
    /// Its code, once something needed it. Init compiles a component when
    /// it is first started or asked for its imports, so one that is only
    /// composed into others (a JavaScript app, whose engine alone takes
    /// minutes to compile, composed with its WASI adapter) is never
    /// compiled by itself. A compile that failed is not tried again: the
    /// error stays.
    pub(crate) compiled: Option<Result<Compiled, String>>,
}

impl Loaded {
    /// Its code, compiled now if it was not before. An error is the
    /// compiler's message.
    pub(crate) async fn compiled(&mut self, context: &Context) -> wasmtime::Result<Result<Compiled, String>> {
        if let Some(compiled) = &self.compiled {
            return Ok(compiled.clone());
        }
        let compiled = context
            .compiler
            .lock()
            .await
            .compile(&self.name, &self.wasm)
            .await?;
        self.compiled = Some(compiled.clone());
        Ok(compiled)
    }

    /// What it imports, compiling it first if it was not. An error is the compiler's message.
    pub(crate) async fn imports(
        &mut self,
        context: &Context,
    ) -> wasmtime::Result<Result<Vec<Import>, String>> {
        let compiled = match self.compiled(context).await? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        let (component, _) = compiled.current();
        Ok(squire_optional::read(&self.wasm).map(|optional| linkable_imports(&component, &optional)))
    }
}

/// An import of a component that something has to be linked to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Import {
    /// What links name it by: its interface's full name
    /// (`squire:console/console@0.1.0`), or the name the component gave it
    /// (`tablet`).
    pub name: String,
    /// Its interface's full name; after [`EVERY`], if the import has every
    /// provider of it.
    pub interface: String,
    /// What the component says it is for, if anything: a device's ID.
    pub external_id: Option<String>,
    /// Whether the component can do without it ([`squire_optional`]).
    pub optional: bool,
}

/// The imports of `component` that something has to be linked to: all
/// but the shared modules it imports, and the interface it asks about its
/// own links ([`LINK`]), which the kernel gives it. It can do without those
/// that `optional` names.
fn linkable_imports(component: &Component, optional: &[String]) -> Vec<Import> {
    component
        .component_type()
        .imports(component.engine())
        .filter(|(name, item)| !matches!(item.ty, ComponentItem::Module(_)) && *name != LINK)
        .map(|(name, item)| Import {
            name: name.into(),
            interface: match item.external_id {
                Some(id) if id.starts_with(EVERY) => id.into(),
                _ => item.implements.unwrap_or(name).into(),
            },
            external_id: item.external_id.map(Into::into),
            optional: optional.iter().any(|o| o == name),
        })
        .collect()
}

/// A running instance, which init or a launcher holds a handle to.
#[derive(Clone)]
pub struct Running {
    pub(crate) callee: Arc<Callee<Guest>>,
    pub(crate) name: String,
    /// Whether its `run` goes on in the background.
    spawned: Arc<AtomicBool>,
    /// Whether it is [`Outcome::Absent`].
    absent: bool,
    /// Set to make it trap at the next timer tick while it runs.
    pub(crate) stop: Arc<AtomicBool>,
    /// How its `run` in the background ended, and what it printed, if that is
    /// captured.
    pub(crate) output: Arc<Output>,
}

impl Running {
    /// It, as what provides an import of another.
    pub(crate) fn provided(&self) -> Provided {
        match self.absent {
            true => Provided::Absent(self.callee.clone()),
            false => Provided::Instance(self.callee.clone()),
        }
    }
}

/// Who provides an import of an instance.
#[derive(Clone)]
pub(crate) enum Provided {
    Kernel,
    Device(&'static Device),
    /// A device of this name, which the machine does not have.
    NoDevice(String),
    Instance(Arc<Callee<Guest>>),
    /// The place of an instance that is [`Outcome::Absent`].
    Absent(Arc<Callee<Guest>>),
    /// All of these instances, by name, which an import after [`EVERY`] has,
    /// and one that such an import has its types from.
    Every(Vec<(String, Arc<Callee<Guest>>)>),
    /// Nothing, which only an import that is optional can have.
    Nothing,
}

/// What became of an instance that was asked for properly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Running,
    /// It cannot run on this machine as it is, for this reason: it has no
    /// device to drive, or something it needs (an import that is not
    /// optional) comes from an instance that is absent.
    Absent(String),
    /// It should have started, and did not, for this reason.
    Failed(String),
}

impl Provided {
    /// Why it is not there as an instance linked to it starts, if it is not:
    /// what that goes by for as long as it runs.
    fn missing(&self) -> Option<Missing> {
        match self {
            // (It can ask which are there.)
            Provided::Kernel | Provided::Device(_) | Provided::Every(_) => None,
            Provided::Nothing => Some(Missing::NoProvider),
            Provided::NoDevice(device) => Some(Missing::Unsupported(no_device(device))),
            Provided::Absent(callee) => callee.stopped().map(Missing::Unsupported),
            Provided::Instance(callee) => callee.stopped().map(Missing::Failed),
        }
    }
}

/// Why a driver of `device` cannot run on this machine.
fn no_device(device: &str) -> String {
    format!("the machine has no {device}")
}

impl Context {
    pub(crate) fn new(
        platform: &'static dyn Platform,
        scheduler: Handle,
        budget: Budget,
        compiler: Compiler,
    ) -> Arc<Context> {
        Arc::new(Context {
            platform,
            scheduler,
            budget,
            cleanups: Cleanups::default(),
            optimizer: compiler.optimizer(),
            compiler: Arc::new(squire_sched::Mutex::new(compiler)),
            registry: spin::Mutex::new(Vec::new()),
        })
    }

    /// Every instance alive.
    pub(crate) fn instances(&self) -> Vec<Listed> {
        let mut registry = self.registry.lock();
        registry.retain(Registered::alive);
        registry
            .iter()
            .map(|r| Listed {
                name: r.name.clone(),
                component: r.component.clone(),
                spawned: r.spawned.load(Ordering::Relaxed),
                owner: r.owner,
            })
            .collect()
    }

    /// Stop the instance `name` that `owner` started: whether there is one.
    pub(crate) fn stop(&self, name: &str, owner: usize) -> bool {
        let registry = self.registry.lock();
        let found = registry
            .iter()
            .find(|r| r.alive() && r.name == name && r.owner == owner);
        if let Some(found) = found {
            found.stop.store(true, Ordering::Relaxed);
        }
        found.is_some()
    }

    /// Start an instance of `loaded` called `name`, with each import in
    /// `links` linked to its provider, which stops or restarts when it
    /// traps as `restart` says, for `owner`. One that is absent or failed
    /// is an empty place, which others can link to. An error is a message
    /// for whoever asked: the component does not compile, or its links are
    /// wrong.
    pub(crate) async fn start(
        self: &Arc<Self>,
        name: String,
        loaded: &mut Loaded,
        links: Vec<(String, Provided)>,
        restart: bool,
        captured: bool,
        owner: usize,
    ) -> wasmtime::Result<Result<(Running, Outcome), String>> {
        let compiled = match loaded.compiled(self).await? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        Ok(self
            .start_compiled(name, loaded, compiled, links, restart, captured, owner)
            .await)
    }

    /// [`Context::start`], once `loaded` is compiled to `compiled`.
    #[allow(clippy::too_many_arguments)]
    async fn start_compiled(
        self: &Arc<Self>,
        name: String,
        loaded: &Loaded,
        compiled: Compiled,
        links: Vec<(String, Provided)>,
        restart: bool,
        captured: bool,
        owner: usize,
    ) -> Result<(Running, Outcome), String> {
        // Let instances that are gone go first, with their memory.
        let deadline = self.scheduler.now_ns().saturating_add(CLEANUP_WAIT_NS);
        while self.cleanups.pending() > 0 && self.scheduler.now_ns() < deadline {
            squire_sched::yield_now().await;
        }
        self.check_name(&name)?;
        let stop = Arc::new(AtomicBool::new(false));
        let output = Arc::new(Output::default());
        let spawned = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let recipe = Recipe {
            context: self.clone(),
            name: name.clone(),
            compiled: compiled.clone(),
            optional: squire_optional::read(&loaded.wasm)?,
            links,
            stop: stop.clone(),
            shared: Budget::new(APP_MEMORY),
            output: output.clone(),
            captured,
            spawned: spawned.clone(),
            done: (owner != 0).then(|| done.clone()),
        };
        let (callee, outcome) = start(recipe, restart).await?;
        if outcome == Outcome::Running {
            // In use: worth optimizing, if it is not yet.
            self.optimizer.started(&loaded.name, &loaded.wasm, &compiled);
            let mut registry = self.registry.lock();
            // Started meanwhile by someone else?
            registry.retain(Registered::alive);
            if registry.iter().any(|r| r.name == name) {
                return Err(format!("the name {name} is taken"));
            }
            registry.push(Registered {
                name: name.clone(),
                component: loaded.name.clone(),
                callee: Arc::downgrade(&callee),
                spawned: spawned.clone(),
                done,
                stop: stop.clone(),
                owner,
            });
        }
        let running = Running {
            callee,
            name,
            spawned,
            absent: matches!(outcome, Outcome::Absent(_)),
            stop,
            output,
        };
        Ok((running, outcome))
    }

    /// Fail unless an instance could be called `name` now.
    fn check_name(&self, name: &str) -> Result<(), String> {
        // The console labels an instance's lines with its name, so it has
        // to be plain and its own, while any instance with it is alive.
        if !valid_name(name) {
            return Err(format!(
                "an instance name is 1 to {MAX_NAME} letters, digits and - _ + ."
            ));
        }
        let mut registry = self.registry.lock();
        registry.retain(Registered::alive);
        if registry.len() >= MAX_INSTANCES {
            return Err(format!("too many instances (at most {MAX_INSTANCES})"));
        }
        if name == "init" || registry.iter().any(|r| r.name == name) {
            return Err(format!("the name {name} is taken"));
        }
        Ok(())
    }

    /// Call `running`'s `run` with `args`, and wait for it.
    pub(crate) async fn run(&self, running: &Running, args: Vec<String>) -> Result<(), String> {
        self.app(running).await?.run(args).await
    }

    /// Call `running`'s `run` with `args` in the background, and again in each
    /// instance that takes its place after a trap.
    pub(crate) async fn spawn(&self, running: &Running, args: Vec<String>) -> Result<(), String> {
        let callee = &running.callee;
        let locked = callee.run_in_background(&self.scheduler, args).await?;
        // Before it is told that its `run` is over, which takes the lock.
        running.spawned.store(true, Ordering::Relaxed);
        drop(locked);
        Ok(())
    }

    /// `running` as an app, ready to run, once it is done with the calls it
    /// is serving, and has had its chance to start again if it does that
    /// later. An error if it runs in the background, is stopped, or is not an
    /// app.
    async fn app(&self, running: &Running) -> Result<App, String> {
        let mut live = running.callee.lock_owned().await;
        if let Some(time) = live.starts_at() {
            // (Whoever starts it may lock it after this does. Once it did, there
            // is no such time, or a later one, if that failed.)
            while live.starts_at() == Some(time) {
                drop(live);
                self.scheduler.sleep_until(time).await;
                squire_sched::yield_now().await;
                live = running.callee.lock_owned().await;
            }
        }
        if live.runs_in_background() {
            return Err(format!("{} runs in the background already", running.name));
        }
        let app = match live.running() {
            None => return Err(format!("{} is stopped: {}", running.name, live.stopped())),
            Some((store, instance)) => console::App::new(store, &instance),
        };
        match app {
            Ok(app) => Ok(App { app, live }),
            Err(e) => Err(format!("{} is not an app: {}", running.name, e.root_cause())),
        }
    }
}

/// An instance with a `run` export (from the `squire:console/app` world),
/// held until the call is done: the instance runs one call at a time.
struct App {
    app: console::App,
    live: OwnedMutexGuard<Live<Guest>>,
}

impl App {
    /// Call `run` with `args`. A trap is an error, and its supervisor
    /// reports it, and stops or restarts the instance.
    async fn run(mut self, args: Vec<String>) -> Result<(), String> {
        let app = self.app;
        let Some((store, _)) = self.live.running() else {
            return Err(format!("{} is stopped", self.live.name()));
        };
        let run = store
            .run_concurrent(async |accessor| app.call_run(accessor, args).await)
            .await
            .and_then(|result| result);
        match run {
            Ok(result) => result,
            Err(trap) => {
                let message = format!("trapped: {}", trap.root_cause());
                self.live.trapped(trap).await;
                Err(message)
            }
        }
    }
}

/// All it takes to start an instance, again and again.
#[derive(Clone)]
struct Recipe {
    context: Arc<Context>,
    name: String,
    /// Its code: whatever is the best there is when it starts (see
    /// [`Compiled`]), so that a restart may run faster code.
    compiled: Compiled,
    /// The names of the imports it can do without.
    optional: Vec<String>,
    /// Who provides each of its imports.
    links: Vec<(String, Provided)>,
    /// Set when someone stops it: it is not restarted then.
    stop: Arc<AtomicBool>,
    /// What its shared buffers can still take. Those that it gave away before
    /// it was restarted still count.
    shared: Budget,
    /// Where what it prints goes, if that is `captured`, and how its `run` in
    /// the background ended.
    output: Arc<Output>,
    captured: bool,
    /// Whether its `run` goes on in the background.
    spawned: Arc<AtomicBool>,
    /// Set when that is over, for an instance that a launcher started: it is
    /// not listed then, and its name is free, though the launcher still holds
    /// it. One that init started may have others linked to it.
    done: Option<Arc<AtomicBool>>,
}

/// Fail unless `links` link each of `imports`, those of the instance `name`,
/// once, and each device to an import that is for it, or to one for a
/// device, if the machine does not have it. Only one that is optional can
/// be linked to nothing. This is before any of the instance's code runs, or
/// a device is taken.
fn check_links(name: &str, imports: &[Import], links: &[(String, Provided)]) -> Result<(), String> {
    for (i, (link, provider)) in links.iter().enumerate() {
        let Some(import) = imports.iter().find(|i| i.name == *link) else {
            return Err(format!("{name} does not import {link}"));
        };
        if links[..i].iter().any(|(other, _)| other == link) {
            return Err(format!("{link} is linked twice"));
        }
        if let Some(interface) = import.interface.strip_prefix(EVERY)
            && !matches!(provider, Provided::Every(_))
        {
            return Err(format!("{link} takes every provider of {interface}, not one"));
        }
        match provider {
            Provided::Device(device) => {
                if import.interface != device.interface() {
                    return Err(format!(
                        "{} provides {}, not {}",
                        device.name,
                        device.interface(),
                        import.interface
                    ));
                }
                device.is_for(link, import.external_id.as_deref())?;
            }
            Provided::NoDevice(device) if resource_interfaces(&import.interface).is_empty() => {
                return Err(format!("the device {device} cannot provide {}", import.interface));
            }
            Provided::Nothing if !import.optional => {
                return Err(format!(
                    "nothing provides its import {link}, which is not optional"
                ));
            }
            _ => {}
        }
    }
    let linked = |import: &&Import| {
        links.iter().any(|(link, _)| *link == import.name) || with_a_device(&import.interface, imports, links)
    };
    match imports.iter().find(|i| !linked(i)) {
        Some(open) => Err(format!("nothing is linked to its import {}", open.name)),
        None => Ok(()),
    }
}

/// The interface of the import `name` among `imports`.
fn interface_of<'a>(name: &'a str, imports: &'a [Import]) -> &'a str {
    let import = imports.iter().find(|i| i.name == name);
    import.map_or(name, |i| &i.interface)
}

/// Whether `interface` comes with a device in `links`, those of the
/// `imports`: a device provides the interfaces of its resources too.
fn with_a_device(interface: &str, imports: &[Import], links: &[(String, Provided)]) -> bool {
    links.iter().any(|(link, provider)| {
        matches!(
            provider,
            Provided::Device(_) | Provided::NoDevice(_) | Provided::Nothing
        ) && resource_interfaces(interface_of(link, imports)).contains(&interface)
    })
}

/// What to link to nothing, for an instance with `links` for `imports`: each
/// optional one without a link, but for what comes with a device.
pub(crate) fn left_open(imports: &[Import], links: &[(String, Provided)]) -> Vec<(String, Provided)> {
    let with_a_device = |interface: &str| {
        let mut devices = imports.iter().map(|i| resource_interfaces(&i.interface));
        devices.any(|types| types.contains(&interface))
    };
    imports
        .iter()
        .filter(|i| i.optional && !with_a_device(&i.interface))
        .filter(|i| links.iter().all(|(link, _)| *link != i.name))
        .map(|i| (i.name.clone(), Provided::Nothing))
        .collect()
}

/// Why an instance with `links`, which are right, for `imports` cannot run
/// on this machine, if it cannot: what an import that is not optional comes
/// from is absent, or is a device that the machine lacks.
fn missing(imports: &[Import], links: &[(String, Provided)]) -> Option<String> {
    let optional = |link: &str| imports.iter().any(|i| i.name == link && i.optional);
    let mut needed = links.iter().filter(|(link, _)| !optional(link));
    needed.find_map(|(link, provider)| match provider {
        Provided::NoDevice(device) => Some(no_device(device)),
        Provided::Absent(callee) => Some(format!("it needs {link}: {}", callee.stopped()?)),
        _ => None,
    })
}

/// Start an instance as `recipe` says, which stops or restarts when it
/// traps as `restart` says, or leave its place empty. An error is a message
/// for whoever asked: its links are wrong.
async fn start(recipe: Recipe, restart: bool) -> Result<(Arc<Callee<Guest>>, Outcome), String> {
    let name = recipe.name.clone();
    let (component, _) = recipe.compiled.current();
    let imports = linkable_imports(&component, &recipe.optional);
    check_links(&name, &imports, &recipe.links)?;
    if let Some(why) = missing(&imports, &recipe.links) {
        let message = format!("{name} is not there: {why}");
        return Ok((Callee::empty(&name, &component, message), Outcome::Absent(why)));
    }
    let platform = recipe.context.platform;
    let began = platform.now_ns();
    let (store, instance, component) = match instantiate(&recipe, component.clone()).await {
        Ok(instantiated) => instantiated,
        Err(NotStarted::Links(e)) => return Err(e),
        Err(NotStarted::Refused(e) | NotStarted::Failed(e)) => {
            let message = format!("{name} did not start: {e}");
            return Ok((Callee::empty(&name, &component, message), Outcome::Failed(e)));
        }
    };
    crate::log!(
        platform,
        "wasm: instantiated {name} in {} ms, with {} KiB of memory",
        (platform.now_ns() - began) / 1_000_000,
        store.data().limits.taken >> 10,
    );
    let supervisor = Supervise {
        recipe,
        restart,
        backoff: Backoff::default(),
    };
    let callee = Callee::new(
        &name,
        store,
        instance,
        &component,
        Some(Box::new(supervisor)),
        Some(|guest| &mut guest.links),
    );
    Ok((callee, Outcome::Running))
}

/// Why there is no instance.
#[derive(Debug, PartialEq, Eq)]
enum NotStarted {
    /// A link cannot be made.
    Links(String),
    /// Its [`LIFECYCLE`] `start` returned an error.
    Refused(String),
    /// It trapped, or ran out of something, as it started.
    Failed(String),
}

impl NotStarted {
    fn message(&self) -> &str {
        match self {
            NotStarted::Links(e) | NotStarted::Refused(e) | NotStarted::Failed(e) => e,
        }
    }
}

/// A store with an instance of `component` in it, as `recipe` says, its
/// imports checked already, and the component.
async fn instantiate(
    recipe: &Recipe,
    component: Component,
) -> Result<(Store<Guest>, Instance, Component), NotStarted> {
    let context = &recipe.context;
    let engine = component.engine().clone();
    let mut guest = Guest::new(
        context.platform,
        &context.scheduler,
        &recipe.name,
        &context.budget,
    );
    guest.stop = recipe.stop.clone();
    guest.shared = recipe.shared.clone();
    guest.output = recipe.captured.then(|| recipe.output.clone());
    let mut linker = Linker::new(&engine);
    let mut kernel_links = Links::new(context.scheduler.clone(), context.cleanups.clone());
    let imports = linkable_imports(&component, &recipe.optional);
    // What nothing provides comes last: it can use a provided resource.
    let is_nothing = |link: &&(String, Provided)| matches!(link.1, Provided::Nothing);
    let provided = recipe.links.iter().filter(|link| !is_nothing(link));
    for (name, provider) in provided.chain(recipe.links.iter().filter(is_nothing)) {
        let interface = interface_of(name, &imports);
        let linked = match provider {
            Provided::Kernel => link_to_kernel(&mut linker, name, interface).map(|()| {
                if interface == crate::LAUNCHER {
                    // It can pass on what it was given, but no device.
                    let grants = recipe
                        .links
                        .iter()
                        .filter(|(_, p)| {
                            !matches!(p, Provided::Device(_) | Provided::NoDevice(_) | Provided::Nothing)
                        })
                        .map(|(name, provider)| Grant {
                            name: name.clone(),
                            interface: interface_of(name, &imports).into(),
                            provider: provider.clone(),
                        })
                        .collect();
                    guest.launcher = Some(crate::launch::Launcher::new(context.clone(), grants));
                }
            }),
            Provided::Device(device) => {
                let slot = Slot(guest.devices.len() as u32);
                link_to_device(&mut linker, name, interface, slot).and_then(|()| {
                    let claim = Claim::new(device, context.platform).map_err(Error::msg)?;
                    guest.devices.push(claim);
                    Ok(())
                })
            }
            Provided::NoDevice(_) | Provided::Nothing if !resource_interfaces(interface).is_empty() => {
                link_to_device(&mut linker, name, interface, Slot::NONE)
            }
            Provided::NoDevice(_) | Provided::Nothing => {
                let why = format!("nothing provides {name}");
                kernel_links.link_nothing(&mut linker, &component, name, &why, |guest: &mut Guest| {
                    &mut guest.links
                })
            }
            Provided::Every(callees) => {
                let each: Vec<_> = callees
                    .iter()
                    .map(|(name, callee)| (name.clone(), kernel_links.add(callee.clone())))
                    .collect();
                let get: squire_link::GetLinks<Guest> = |guest| &mut guest.links;
                match interface.strip_prefix(EVERY) {
                    Some(interface) => {
                        kernel_links.link_every(&mut linker, &component, name, interface, &each, get)
                    }
                    None => {
                        let each: Vec<_> = each.iter().map(|&(_, id)| id).collect();
                        kernel_links.link_shared(&mut linker, &component, name, &each, get)
                    }
                }
            }
            Provided::Instance(callee) | Provided::Absent(callee) => {
                let id = kernel_links.add(callee.clone());
                kernel_links.link(&mut linker, &component, name, id, |guest: &mut Guest| {
                    &mut guest.links
                })
            }
        };
        let import = imports.iter().find(|i| i.name == *name);
        if import.is_some_and(|i| i.optional) {
            guest.optional.push((name.clone(), provider.missing()));
        }
        linked.map_err(|e| NotStarted::Links(format!("cannot link {name}: {}", e.root_cause())))?;
    }
    // What comes with its devices.
    for Import { name, interface, .. } in &imports {
        if !recipe.links.iter().any(|(link, _)| link == name) {
            link_device_types(&mut linker, name, interface)
                .map_err(|e| NotStarted::Links(format!("cannot link {name}: {}", e.root_cause())))?;
        }
    }
    // What it asks about its own links, if it asks.
    link_optional(&mut linker)
        .map_err(|e| NotStarted::Links(format!("cannot link {LINK}: {}", e.root_cause())))?;
    // The shared modules it imports, compiled with it.
    for (import, module) in recipe.compiled.modules().iter() {
        linker.root().module(import, module).map_err(|e| {
            NotStarted::Links(format!(
                "cannot link the shared module {import}: {}",
                e.root_cause()
            ))
        })?;
    }
    guest.links = kernel_links;
    let mut store = Guest::store(&engine, guest);
    let instance = linker
        .instantiate_async(&mut store, &component)
        .await
        .map_err(|e| NotStarted::Failed(format!("{}", e.root_cause())))?;
    // It sets itself up before anyone can call it: if it cannot, it is
    // dropped here, and with it any device it claimed.
    lifecycle_start(&mut store, &instance).await?;
    Ok((store, instance, component))
}

/// Run the [`LIFECYCLE`] `start` of `instance`, if it exports it: what
/// it failed with, or how it trapped.
async fn lifecycle_start<T: Send + 'static>(
    store: &mut Store<T>,
    instance: &Instance,
) -> Result<(), NotStarted> {
    let Some(interface) = instance.get_export_index(&mut *store, None, LIFECYCLE) else {
        return Ok(());
    };
    let start = instance
        .get_export_index(&mut *store, Some(&interface), "start")
        .ok_or_else(|| NotStarted::Failed(format!("its {LIFECYCLE} has no start")))?;
    let start = instance
        .get_typed_func::<(), (Result<(), String>,)>(&mut *store, start)
        .map_err(|e| NotStarted::Failed(format!("its {LIFECYCLE} start has the wrong type: {e}")))?;
    match start.call_async(&mut *store, ()).await {
        Ok((Ok(()),)) => Ok(()),
        Ok((Err(e),)) => Err(NotStarted::Refused(format!("it failed to start: {e}"))),
        Err(trap) => Err(NotStarted::Failed(format!(
            "it trapped as it started: {}",
            trap_report(&trap)
        ))),
    }
}

/// An instance's supervisor: when it traps, report it, and restart it if
/// asked to, after a while if it does so again and again (see [`Backoff`]),
/// unless someone stopped it.
struct Supervise {
    recipe: Recipe,
    restart: bool,
    backoff: Backoff,
}

impl Supervise {
    /// When to try again, after a crash.
    fn next(&mut self) -> Next {
        let (platform, scheduler) = (self.recipe.context.platform, &self.recipe.context.scheduler);
        match self.backoff.crashed(scheduler.now_ns()) {
            0 => Next::Now,
            wait => {
                let seconds = wait / 1_000_000_000;
                crate::log!(platform, "wasm: {} starts again in {seconds} s", self.recipe.name);
                Next::After(scheduler.clone(), wait)
            }
        }
    }

    async fn fresh(&mut self) -> Result<(Store<Guest>, Instance, Component), Next> {
        let (platform, name) = (self.recipe.context.platform, &self.recipe.name);
        let (component, tier) = self.recipe.compiled.current();
        match instantiate(&self.recipe, component).await {
            Ok(fresh) => {
                crate::log!(platform, "wasm: restarted {name}, running {} code", tier.name());
                Ok(fresh)
            }
            Err(e) => {
                platform.report(&format!("wasm: cannot restart {name}: "), e.message());
                // Only a crash is tried again, not an error it returned.
                Err(match e {
                    NotStarted::Failed(_) => self.next(),
                    NotStarted::Links(_) | NotStarted::Refused(_) => Next::Never,
                })
            }
        }
    }
}

/// What to report about the trap `error`: its cause first, then where it
/// happened.
fn trap_report(error: &Error) -> String {
    match error.downcast_ref::<WasmBacktrace>() {
        Some(backtrace) => format!("{}\n{backtrace}", error.root_cause()),
        None => format!("{error:?}"),
    }
}

impl Supervisor<Guest> for Supervise {
    fn trapped(&mut self, error: &Error) -> Next {
        let (platform, name) = (self.recipe.context.platform, &self.recipe.name);
        if self.recipe.stop.load(Ordering::Relaxed) {
            crate::log!(platform, "wasm: stopped {name}");
            return Next::Never;
        }
        platform.report(&format!("wasm: {name} trapped: "), &trap_report(error));
        match self.restart {
            true => self.next(),
            false => Next::Never,
        }
    }

    fn restart(&mut self) -> Restarted<'_, Guest> {
        Box::pin(self.fresh())
    }

    fn ran(&mut self, end: Result<(), String>) {
        let recipe = &self.recipe;
        let (platform, name) = (recipe.context.platform, &recipe.name);
        match &end {
            // Whoever has its output says how it ended.
            _ if recipe.captured => {}
            Ok(()) => crate::log!(platform, "wasm: {name} finished"),
            // It was said that it stopped.
            Err(_) if recipe.stop.load(Ordering::Relaxed) => {}
            Err(e) => platform.report(&format!("wasm: {name} failed: "), e),
        }
        recipe.spawned.store(false, Ordering::Relaxed);
        if let Some(done) = &recipe.done {
            done.store(true, Ordering::Release);
        }
        // Last, as whoever waits for this may start another of its name.
        recipe.output.end(end);
    }
}

/// Whether `name` can name an instance.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.'))
}

/// `apps/hello.wasm` is `hello`.
pub(crate) fn short_name(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".wasm").unwrap_or(name)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::VIRTIO_DEVICE;
    use crate::devices::{Interrupt, Kind};
    use alloc::string::ToString;
    use squire_sched::Signal;
    use squire_virtio::{Dma, Mmio, Region};

    /// A platform, a clock, an interrupt and DMA memory that do nothing.
    pub(crate) struct Nothing;

    /// A virtio transport whose registers all read as this.
    struct Reads(u32);

    impl squire_sched::Clock for Nothing {
        fn now_ns(&self) -> u64 {
            0
        }
        fn idle(&self, _: usize, _: Option<u64>, _: &dyn Fn() -> bool) {}
    }

    impl Platform for Nothing {
        fn now_ns(&self) -> u64 {
            0
        }
        fn log(&self, _: core::fmt::Arguments<'_>) {}
        fn guest_line(&self, _: &str, _: &str) {}
        fn report(&self, _: &str, _: &str) {}
        fn unix_time(&self) -> u64 {
            0
        }
        fn set_unix_time(&self, _: u64) {}
    }

    impl Interrupt for Nothing {
        fn unmask(&self) {}
        fn mask(&self) {}
    }

    impl Mmio for Reads {
        fn read32(&self, _: usize) -> u32 {
            self.0
        }
        fn write32(&self, _: usize, _: u32) {}
        fn read16(&self, _: usize) -> u16 {
            0
        }
        fn read8(&self, _: usize) -> u8 {
            0
        }
        fn write16(&self, _: usize, _: u16) {}
        fn write8(&self, _: usize, _: u8) {}
        fn window(&self) -> usize {
            0x200
        }
    }

    // SAFETY: it never allocates.
    unsafe impl Dma for Nothing {
        fn alloc(&self, _: usize) -> Option<Region> {
            None
        }
        unsafe fn free(&self, _: Region) {}
    }

    const fn virtio(
        name: &'static str,
        ids: &'static [&'static str],
        io: &'static Reads,
        irq: &'static Signal,
    ) -> Device {
        let kind = Kind::Virtio { io, dma: &Nothing };
        Device::new(name, ids, kind, &Nothing, irq)
    }

    static RNG_IRQ: Signal = Signal::new();
    static RNG: Device = virtio("virtio-rng", &["virtio:rng"], &Reads(4), &RNG_IRQ);
    static NET_IRQ: Signal = Signal::new();
    static NET: Device = virtio("virtio-net", &["virtio:net"], &Reads(1), &NET_IRQ);

    /// A driver of two devices, an entropy device and a network card, which
    /// it imports as `entropy` and `card`. Its `both` is the first's
    /// configuration generation times 100, plus the second's.
    const TWO_DEVICES: &str = r#"(component
        (import "entropy" (implements "squire:virtio/device@0.1.0") (external-id "virtio:rng")
            (instance $entropy (export "config-generation" (func (result u32)))))
        (import "card" (implements "squire:virtio/device@0.1.0") (external-id "virtio:net")
            (instance $card (export "config-generation" (func (result u32)))))
        (core func $entropy-lowered (canon lower (func $entropy "config-generation")))
        (core func $card-lowered (canon lower (func $card "config-generation")))
        (core module $m
            (import "" "entropy" (func $entropy (result i32)))
            (import "" "card" (func $card (result i32)))
            (func (export "both") (result i32)
                (i32.add (i32.mul (call $entropy) (i32.const 100)) (call $card))))
        (core instance $i (instantiate $m (with "" (instance
            (export "entropy" (func $entropy-lowered))
            (export "card" (func $card-lowered))))))
        (func (export "both") (result u32) (canon lift (core func $i "both"))))"#;

    /// Poll `future`, which has nothing to wait for, to its end.
    fn ready<T>(future: impl Future<Output = T>) -> T {
        let mut future = core::pin::pin!(future);
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        loop {
            if let core::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return value;
            }
        }
    }

    #[test]
    fn a_driver_can_have_two_devices() {
        let engine = wasmtime::Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        let component = Component::new(&engine, TWO_DEVICES).unwrap();
        let mut linker = Linker::new(&engine);
        link_to_device(&mut linker, "entropy", VIRTIO_DEVICE, Slot(0)).unwrap();
        link_to_device(&mut linker, "card", VIRTIO_DEVICE, Slot(1)).unwrap();
        let scheduler = squire_sched::Scheduler::new(&Nothing);
        let mut guest = Guest::new(&Nothing, &scheduler.handle(), "two", &Budget::new(1 << 20));
        for device in [&RNG, &NET] {
            guest.devices.push(Claim::new(device, &Nothing).unwrap());
        }
        let mut store = Guest::store(&engine, guest);
        let both = ready(async {
            let instance = linker.instantiate_async(&mut store, &component).await.unwrap();
            let both = instance.get_typed_func::<(), (u32,)>(&mut store, "both").unwrap();
            both.call_async(&mut store, ()).await.unwrap().0
        });
        assert_eq!(both, 401);
    }

    #[test]
    fn a_device_links_only_to_an_import_for_it() {
        let engine = wasmtime::Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        let component = Component::new(&engine, TWO_DEVICES).unwrap();
        let imports = linkable_imports(&component, &[]);
        let link = |name: &str, device| (String::from(name), Provided::Device(device));
        let check = |links: &[(String, Provided)]| check_links("two", &imports, links);
        assert_eq!(check(&[link("entropy", &RNG), link("card", &NET)]), Ok(()));
        assert_eq!(
            check(&[link("entropy", &NET), link("card", &RNG)]).unwrap_err(),
            "its import entropy is for virtio:rng, and virtio-net is virtio:net"
        );
        assert_eq!(
            check(&[link("entropy", &RNG)]).unwrap_err(),
            "nothing is linked to its import card"
        );
        assert_eq!(
            check(&[link("entropy", &RNG), link("entropy", &RNG)]).unwrap_err(),
            "entropy is linked twice"
        );
        assert_eq!(
            check(&[link("squire:virtio/device@0.1.0", &RNG)]).unwrap_err(),
            "two does not import squire:virtio/device@0.1.0"
        );
    }

    #[test]
    fn a_driver_without_its_device_has_nothing_to_run_for() {
        let engine = wasmtime::Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        let component = Component::new(&engine, TWO_DEVICES).unwrap();
        let no_card = (String::from("card"), Provided::NoDevice("virtio-net".into()));
        let links = [(String::from("entropy"), Provided::Device(&RNG)), no_card];
        let imports = linkable_imports(&component, &[]);
        assert_eq!(check_links("two", &imports, &links), Ok(()));
        assert_eq!(
            missing(&imports, &links).as_deref(),
            Some("the machine has no virtio-net")
        );
        assert_eq!(missing(&imports, &links[..1]), None);

        // Only an import for a device can be left without one.
        let imports = [Import {
            name: "squire:block/block-device@0.1.0".into(),
            interface: "squire:block/block-device@0.1.0".into(),
            external_id: None,
            optional: false,
        }];
        let links = [(imports[0].name.clone(), Provided::NoDevice("uart".into()))];
        assert_eq!(
            check_links("store", &imports, &links).unwrap_err(),
            "the device uart cannot provide squire:block/block-device@0.1.0"
        );
    }

    /// A driver that can do without its card starts without it, and what it
    /// does with it traps.
    #[test]
    fn a_driver_can_do_without_a_device() {
        let engine = wasmtime::Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        let component = Component::new(&engine, TWO_DEVICES).unwrap();
        let imports = linkable_imports(&component, &["card".into()]);
        for no_card in [Provided::NoDevice("virtio-net".into()), Provided::Nothing] {
            let links = [
                (String::from("entropy"), Provided::Device(&RNG)),
                (String::from("card"), no_card),
            ];
            assert_eq!(check_links("two", &imports, &links), Ok(()));
            assert_eq!(missing(&imports, &links), None);
        }
        let mut linker = Linker::new(&engine);
        for import in ["entropy", "card"] {
            link_to_device(&mut linker, import, VIRTIO_DEVICE, Slot::NONE).unwrap();
        }
        let scheduler = squire_sched::Scheduler::new(&Nothing);
        let guest = Guest::new(&Nothing, &scheduler.handle(), "two", &Budget::new(1 << 20));
        let mut store = Guest::store(&engine, guest);
        let error = ready(async {
            let instance = linker.instantiate_async(&mut store, &component).await.unwrap();
            let both = instance.get_typed_func::<(), (u32,)>(&mut store, "both").unwrap();
            both.call_async(&mut store, ()).await.unwrap_err()
        });
        assert_eq!(error.root_cause().to_string(), "two has no such device");
    }

    /// An import of `a:b/c`, and what is to be linked to it.
    fn mac(optional: bool, provided: Provided) -> (Vec<Import>, [(String, Provided); 1]) {
        let import = Import {
            name: "a:b/c".into(),
            interface: "a:b/c".into(),
            external_id: None,
            optional,
        };
        (Vec::from([import]), [("a:b/c".into(), provided)])
    }

    /// The place of a driver without its device.
    fn no_driver() -> Provided {
        let engine = wasmtime::Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        let provider = Component::new(&engine, "(component)").unwrap();
        let why = "nic is not there: the machine has no virtio-net";
        Provided::Absent(Callee::empty("nic", &provider, why.into()))
    }

    #[test]
    fn what_needs_something_absent_is_absent() {
        let (imports, links) = mac(false, no_driver());
        assert_eq!(
            missing(&imports, &links).unwrap(),
            "it needs a:b/c: nic is not there: the machine has no virtio-net"
        );
        let (imports, links) = mac(true, no_driver());
        assert_eq!(missing(&imports, &links), None);
        // One that failed to start is as one that trapped.
        let Provided::Absent(failed) = no_driver() else {
            unreachable!()
        };
        let (imports, links) = mac(false, Provided::Instance(failed));
        assert_eq!(missing(&imports, &links), None);
    }

    #[test]
    fn only_an_optional_import_is_linked_to_nothing() {
        let check = |optional| {
            let (imports, links) = mac(optional, Provided::Nothing);
            check_links("caller", &imports, &links)
        };
        assert_eq!(check(true), Ok(()));
        assert_eq!(
            check(false).unwrap_err(),
            "nothing provides its import a:b/c, which is not optional"
        );
    }

    /// What a launcher gives a component nothing for.
    #[test]
    fn what_comes_with_a_device_is_not_left_open() {
        let import = |name: &str, optional| Import {
            name: name.into(),
            interface: name.into(),
            external_id: None,
            optional,
        };
        let imports = [
            import(crate::DMA, true),
            import(crate::VIRTQUEUE, true),
            import(VIRTIO_DEVICE, true),
            import("a:b/given", true),
            import("a:b/open", true),
            import("a:b/needed", false),
        ];
        let mut links = Vec::from([(String::from("a:b/given"), Provided::Kernel)]);
        let open = left_open(&imports, &links);
        let names: Vec<&str> = open.iter().map(|(name, _)| &**name).collect();
        assert_eq!(names, [VIRTIO_DEVICE, "a:b/open"]);
        links.extend(open);
        assert_eq!(check_links("driver", &imports[..5], &links), Ok(()));
    }

    /// A component can ask whether an optional import is there.
    #[test]
    fn a_component_knows_what_it_can_use() {
        let engine = wasmtime::Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        let asks = format!(
            r#"(component
                (import "{LINK}" (instance $link
                    (export "is-available" (func (param "name" string) (result bool)))))
                (core module $memory (memory (export "memory") 1) (data (i32.const 0) "a:b/c"))
                (core instance $memory (instantiate $memory))
                (core func $ask (canon lower (func $link "is-available")
                    (memory (core memory $memory "memory"))))
                (core module $m
                    (import "" "ask" (func $ask (param i32 i32) (result i32)))
                    (func (export "ask") (param i32) (result i32) (call $ask (i32.const 0) (local.get 0))))
                (core instance $i (instantiate $m (with "" (instance (export "ask" (func $ask))))))
                (func (export "ask") (param "length" u32) (result bool) (canon lift (core func $i "ask"))))"#
        );
        let component = Component::new(&engine, asks).unwrap();
        // It needs no link.
        assert_eq!(linkable_imports(&component, &[]), []);
        let scheduler = squire_sched::Scheduler::new(&Nothing);
        // One that failed to start is not there either.
        let Provided::Absent(failed) = no_driver() else {
            unreachable!()
        };
        let why = "nic is not there: the machine has no virtio-net";
        for (provided, missing) in [
            (Provided::Kernel, None),
            (Provided::Nothing, Some(Missing::NoProvider)),
            (
                Provided::NoDevice("uart".into()),
                Some(Missing::Unsupported("the machine has no uart".into())),
            ),
            (no_driver(), Some(Missing::Unsupported(why.into()))),
            (Provided::Instance(failed), Some(Missing::Failed(why.into()))),
        ] {
            assert_eq!(provided.missing(), missing);
            let mut linker = Linker::new(&engine);
            link_optional(&mut linker).unwrap();
            let mut guest = Guest::new(&Nothing, &scheduler.handle(), "asks", &Budget::new(1 << 20));
            guest.optional.push(("a:b/c".into(), provided.missing()));
            let mut store = Guest::store(&engine, guest);
            let answers = ready(async {
                let instance = linker.instantiate_async(&mut store, &component).await.unwrap();
                let ask = instance
                    .get_typed_func::<(u32,), (bool,)>(&mut store, "ask")
                    .unwrap();
                let known = ask.call_async(&mut store, (5,)).await.unwrap().0;
                // `a:b` is not one of its optional imports.
                (known, ask.call_async(&mut store, (3,)).await.unwrap().0)
            });
            assert_eq!(answers, (missing.is_none(), true));
        }
    }

    /// What [`lifecycle_start`] makes of a component whose lifecycle
    /// start returns `start` (the body of a core function returning a
    /// pointer to its result), or of one without it.
    fn started(start: Option<&str>) -> Result<(), NotStarted> {
        let engine = wasmtime::Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
        let wat = match start {
            Some(body) => alloc::format!(
                r#"(component
                    (core module $m
                        (memory (export "memory") 1)
                        ;; result<_, string>: the case, then the string's
                        ;; pointer and length.
                        (data (i32.const 16) "\01\00\00\00\20\00\00\00\05\00\00\00")
                        (data (i32.const 32) "no go")
                        (func (export "start") (result i32) {body}))
                    (core instance $i (instantiate $m))
                    (func $start (result (result (error string)))
                        (canon lift (core func $i "start") (memory (core memory $i "memory"))))
                    (instance $lifecycle (export "start" (func $start)))
                    (export "{LIFECYCLE}" (instance $lifecycle)))"#
            ),
            None => "(component)".into(),
        };
        let component = Component::new(&engine, wat).unwrap();
        let mut store = Store::new(&engine, ());
        store.set_epoch_deadline(1);
        let run = async {
            let instance = Linker::new(&engine)
                .instantiate_async(&mut store, &component)
                .await
                .unwrap();
            lifecycle_start(&mut store, &instance).await
        };
        ready(run)
    }

    #[test]
    fn an_instance_that_cannot_start_fails() {
        // The case at 0 is ok, the one at 16 an error.
        assert_eq!(started(Some("i32.const 0")), Ok(()));
        assert_eq!(
            started(Some("i32.const 16")),
            Err(NotStarted::Refused("it failed to start: no go".into()))
        );
        let Err(NotStarted::Failed(trapped)) = started(Some("unreachable")) else {
            panic!("it did not trap");
        };
        assert!(trapped.starts_with("it trapped as it started: "), "{trapped}");
        // A component that does not export it just starts.
        assert_eq!(started(None), Ok(()));
    }

    #[test]
    fn short_names_drop_the_directory_and_extension() {
        assert_eq!(short_name("apps/hello.wasm"), "hello");
        assert_eq!(short_name("a/b/c.wasm"), "c");
        assert_eq!(short_name("pong.wasm"), "pong");
        assert_eq!(short_name("system/boot.sqd"), "boot.sqd");
    }

    #[test]
    fn instance_names_are_plain() {
        assert!(valid_name("ping+pong"));
        assert!(valid_name("hello-2.x_y"));
        for name in ["", "a b", "a\u{1b}[2J", "a\nb", "naïve", &"x".repeat(65)] {
            assert!(!valid_name(name), "{name:?}");
        }
    }
}
