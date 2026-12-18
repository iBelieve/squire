//! Init, the root component, and the kernel interface only it gets
//! (`squire:init/kernel` in `wit/init.wit`).
//!
//! Init reads the composition graph and asks for the rest through that
//! interface: compile a component, compose components, start an instance
//! with each import linked to the kernel or to another instance, run an
//! instance. The kernel holds every component and instance; init holds
//! handles to them.
//!
//! The kernel still checks what init asks: an instance starts only if every
//! import it has is linked, each to something that provides it with the
//! same type (see [`squire_link`]). A component cannot be started with an
//! import left open, so taking a link out of the graph takes the capability
//! away.
//!
//! Init is a task on the kernel's scheduler, and so is each instance it
//! spawns (milestone 6): `spawn` runs an instance's `run` export in a task
//! of its own, which outlives init's handle to the instance. The kernel
//! keeps count of every instance that is alive, spawned or not, so names
//! stay unique and the number of instances bounded.
//!
//! Init also says what happens when an instance traps (milestone 8): it
//! stays stopped, or a fresh instance of the same component, linked the
//! same way, takes its place ([`Supervise`]). Init can link a driver to a
//! device ([`crate::devices`]), which the instance holds until it is gone.

use crate::compiler::{Compiled, Compiler};
use crate::devices::{Claim, Device};
use crate::{
    Budget, DEVICE_TYPES, Guest, INIT, INSTANCES_MEMORY, MAX_RESTARTS, Platform, RESTART_WINDOW_NS, console,
    link_to_device, link_to_kernel,
};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use squire_link::{Callee, Cleanups, Links, Live, Restarted, Supervisor};
use squire_sched::{Handle, OwnedMutexGuard};
use wasmtime::component::{Component, HasSelf, Instance, Linker, Resource};
use wasmtime::{Error, Result, Store, WasmBacktrace, bail, format_err};

mod bindings {
    wasmtime::component::bindgen!({
        path: [
            "../../wit/console.wit",
            "../../wit/clock.wit",
            "../../wit/hw.wit",
            "../../wit/init.wit",
        ],
        world: "squire:init/init",
        imports: { default: async | trappable },
        exports: { default: async },
        with: {
            "squire:console/console": crate::console::squire::console::console,
            "squire:init/kernel.component": super::Loaded,
            "squire:init/kernel.instance": super::Running,
        },
    });
}

use bindings::squire::init::kernel::{self, Link, OnTrap, Provider};

/// The most instances alive at once, whether init holds handles to them or
/// they run in tasks of their own. Their memory is bounded by
/// `INSTANCES_MEMORY`, which they share; this bounds the rest (stores,
/// fiber stacks, links, the kernel's tables).
pub const MAX_INSTANCES: usize = 32;

/// How long starting an instance waits for callers that are gone to drop
/// the resources they held in their callees (see [`Cleanups`]), so that
/// their callees' memory is back in the budget.
const CLEANUP_WAIT_NS: u64 = 100_000_000;

/// The longest name an instance can have.
pub const MAX_NAME: usize = 64;

/// The most components init may hold at once.
pub const MAX_COMPONENTS: usize = 64;

/// A compiled component that init holds a handle to.
pub struct Loaded {
    /// A short name for the log, such as `hello` for `apps/hello.wasm`.
    name: String,
    /// Its WebAssembly, for composing.
    wasm: Arc<[u8]>,
    compiled: Compiled,
    /// Whether it was composed: its parts call each other over fused links.
    composed: bool,
}

/// A running instance that init holds a handle to.
pub struct Running {
    callee: Arc<Callee<Guest>>,
    name: String,
    /// Whether its `run` is in a task of its own, which holds its store
    /// for as long as it runs.
    spawned: bool,
}

/// Init's store data: its own console, and what the kernel interface works
/// with.
struct Init {
    guest: Guest,
    platform: &'static dyn Platform,
    compiler: Compiler,
    files: Vec<(String, Arc<[u8]>)>,
    /// The memory instances share.
    budget: Budget,
    scheduler: Handle,
    components: Table<Loaded>,
    instances: Table<Running>,
    /// Every instance started, by name, for as long as it is alive.
    live: Vec<(String, Weak<Callee<Guest>>)>,
    cleanups: Cleanups,
}

/// Compile init from `files` and run it with `args` after its name.
pub async fn run(
    platform: &'static dyn Platform,
    scheduler: Handle,
    mut compiler: Compiler,
    files: Vec<(String, Arc<[u8]>)>,
    args: &[String],
) -> Result<()> {
    let Some((_, wasm)) = files.iter().find(|(name, _)| name == INIT) else {
        bail!("the boot image has no {INIT}");
    };
    let (component, _) = match compiler.compile("init", wasm).await? {
        Ok(compiled) => compiled.current(),
        Err(e) => bail!("cannot compile init: {e}"),
    };
    let engine = component.engine().clone();

    let budget = Budget::new(INSTANCES_MEMORY);
    let mut linker = Linker::<Init>::new(&engine);
    console::squire::console::console::add_to_linker::<_, HasSelf<Guest>>(&mut linker, |init| {
        &mut init.guest
    })?;
    kernel::add_to_linker::<_, HasSelf<Init>>(&mut linker, |init| init)?;
    let init = Init {
        guest: Guest::new(platform, &scheduler, "init", &budget),
        platform,
        compiler,
        files,
        budget,
        scheduler,
        components: Table::new(MAX_COMPONENTS),
        instances: Table::new(MAX_INSTANCES),
        live: Vec::new(),
        cleanups: Cleanups::default(),
    };
    let mut store = Store::new(&engine, init);
    store.limiter(|init| &mut init.guest.limits);
    crate::preempt_on_tick(&mut store);
    let init = bindings::Init::instantiate_async(&mut store, &component, &linker).await?;

    let argv: Vec<String> = core::iter::once("init".to_string())
        .chain(args.iter().cloned())
        .collect();
    crate::log!(platform, "wasm: starting init");
    let run = store
        .run_concurrent(async |accessor| init.call_run(accessor, argv).await)
        .await
        .and_then(|result| result);
    match run {
        Ok(Ok(())) => crate::log!(platform, "wasm: init finished"),
        Ok(Err(message)) => platform.report("wasm: init failed: ", &message),
        Err(trap) => platform.report("wasm: init trapped: ", &format!("{trap:?}")),
    }
    let (hits, misses) = store.data().compiler.cache_stats();
    crate::log!(
        platform,
        "wasm: compiled {misses} components, found {hits} in the compile cache"
    );
    Ok(())
}

impl kernel::Host for Init {
    async fn read(&mut self, path: String) -> Result<Result<String, String>> {
        let Some((_, data)) = self.files.iter().find(|(name, _)| *name == path) else {
            return Ok(Err(format!("the boot image has no {path}")));
        };
        Ok(String::from_utf8(data.to_vec()).map_err(|_| format!("{path} is not UTF-8 text")))
    }
}

impl kernel::HostComponent for Init {
    async fn load(&mut self, path: String) -> Result<Result<Resource<Loaded>, String>> {
        let Some((_, wasm)) = self.files.iter().find(|(name, _)| *name == path) else {
            return Ok(Err(format!("the boot image has no {path}")));
        };
        let wasm = wasm.clone();
        if self.components.is_full() {
            return Ok(Err(format!("too many components (at most {MAX_COMPONENTS})")));
        }
        let name = short_name(&path).to_string();
        let compiled = match self.compiler.compile(&name, &wasm).await? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        self.components.insert(Loaded {
            name,
            wasm,
            compiled,
            composed: false,
        })
    }

    async fn compose(
        &mut self,
        socket: Resource<Loaded>,
        plugs: Vec<Resource<Loaded>>,
    ) -> Result<Result<Resource<Loaded>, String>> {
        if self.components.is_full() {
            return Ok(Err(format!("too many components (at most {MAX_COMPONENTS})")));
        }
        let socket = self.components.get(&socket)?;
        let (socket_name, socket_wasm) = (socket.name.clone(), socket.wasm.clone());
        let mut name = socket_name.clone();
        let mut plug_wasm = Vec::new();
        for plug in &plugs {
            let plug = self.components.get(plug)?;
            name.push('+');
            name.push_str(&plug.name);
            plug_wasm.push(plug.wasm.to_vec());
        }
        crate::log!(
            self.platform,
            "wasm: composing {name} on the device (fused links)"
        );
        let wasm: Arc<[u8]> = match self.compiler.compose(&name, &socket_wasm, &plug_wasm).await? {
            Ok(wasm) => wasm.into(),
            Err(e) => return Ok(Err(e)),
        };
        let compiled = match self.compiler.compile(&name, &wasm).await? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        self.components.insert(Loaded {
            name,
            wasm,
            compiled,
            composed: true,
        })
    }

    async fn imports(&mut self, component: Resource<Loaded>) -> Result<Vec<String>> {
        let (component, _) = self.components.get(&component)?.compiled.current();
        Ok(component
            .component_type()
            .imports(component.engine())
            .map(|(name, _)| name.to_string())
            .collect())
    }

    async fn drop(&mut self, component: Resource<Loaded>) -> Result<()> {
        self.components.remove(&component)?;
        Ok(())
    }
}

impl kernel::HostInstance for Init {
    async fn start(
        &mut self,
        name: String,
        component: Resource<Loaded>,
        links: Vec<Link>,
        on_trap: OnTrap,
    ) -> Result<Result<Resource<Running>, String>> {
        let loaded = self.components.get(&component)?;
        let (component_name, wasm, compiled, composed) = (
            loaded.name.clone(),
            loaded.wasm.clone(),
            loaded.compiled.clone(),
            loaded.composed,
        );
        // Let instances that are gone go first, with their memory.
        let deadline = self.scheduler.now_ns().saturating_add(CLEANUP_WAIT_NS);
        while self.cleanups.pending() > 0 && self.scheduler.now_ns() < deadline {
            squire_sched::yield_now().await;
        }
        self.live.retain(|(_, callee)| callee.strong_count() > 0);
        if self.instances.is_full() || self.live.len() >= MAX_INSTANCES {
            return Ok(Err(format!("too many instances (at most {MAX_INSTANCES})")));
        }
        // The console labels an instance's lines with its name, so it has
        // to be plain and its own, while any instance with it is alive.
        if !valid_name(&name) {
            return Ok(Err(format!(
                "an instance name is 1 to {MAX_NAME} letters, digits and - _ + ."
            )));
        }
        if name == "init" || self.live.iter().any(|(live, _)| *live == name) {
            return Ok(Err(format!("the name {name} is taken")));
        }
        let mut providers = Vec::new();
        for link in links {
            let provider = match link.provider {
                Provider::Kernel => Provided::Kernel,
                Provider::Device(device) => {
                    let found = self.platform.devices().iter().find(|d| d.name == device);
                    match found {
                        Some(device) => Provided::Device(device),
                        None => return Ok(Err(format!("the kernel has no device called {device}"))),
                    }
                }
                Provider::Instance(instance) => {
                    let provider = self.instances.get(&instance)?;
                    // Its store is busy for as long as its `run` runs, so
                    // calls to it would wait forever.
                    if provider.spawned {
                        return Ok(Err(format!(
                            "{} runs in a task of its own, so nothing can link to it",
                            provider.name
                        )));
                    }
                    Provided::Instance(provider.callee.clone())
                }
            };
            providers.push((link.name, provider));
        }
        let recipe = Recipe {
            platform: self.platform,
            scheduler: self.scheduler.clone(),
            budget: self.budget.clone(),
            cleanups: self.cleanups.clone(),
            name: name.clone(),
            compiled: compiled.clone(),
            links: providers,
        };
        match start(recipe, on_trap).await {
            Ok(callee) => {
                // In use: worth optimizing, if it is not yet.
                self.compiler.started(&component_name, &wasm, &compiled, composed);
                self.live.push((name.clone(), Arc::downgrade(&callee)));
                self.instances.insert(Running {
                    callee,
                    name,
                    spawned: false,
                })
            }
            Err(e) => Ok(Err(e)),
        }
    }

    async fn run(&mut self, instance: Resource<Running>, args: Vec<String>) -> Result<Result<(), String>> {
        Ok(match self.app(&instance).await? {
            Ok(app) => app.run(args).await,
            Err(e) => Err(e),
        })
    }

    async fn spawn(&mut self, instance: Resource<Running>, args: Vec<String>) -> Result<Result<(), String>> {
        let running = self.instances.get(&instance)?;
        // A spawned `run` holds the store for as long as it runs, so calls
        // from its callers would wait forever.
        if Arc::strong_count(&running.callee) > 1 {
            return Ok(Err(format!(
                "{} has callers linked to it, so it cannot run in a task of its own",
                running.name
            )));
        }
        let callee = running.callee.clone();
        let app = match self.app(&instance).await? {
            Ok(app) => app,
            Err(e) => return Ok(Err(e)),
        };
        self.instances.get_mut(&instance)?.spawned = true;
        let platform = self.platform;
        self.scheduler.spawn(async move {
            let name = app.live.name().to_string();
            match app.run(args).await {
                Ok(()) => crate::log!(platform, "wasm: {name} finished"),
                Err(e) => platform.report(&format!("wasm: {name} failed: "), &e),
            }
            // Alive (and counted) until its `run` is done.
            drop(callee);
        });
        Ok(Ok(()))
    }

    async fn drop(&mut self, instance: Resource<Running>) -> Result<()> {
        self.instances.remove(&instance)?;
        Ok(())
    }
}

impl Init {
    /// The instance `instance` as an app, ready to run, once it is done
    /// with the calls it is serving. An error if it runs in a task of its
    /// own, is stopped, or is not an app.
    async fn app(&self, instance: &Resource<Running>) -> Result<Result<App, String>> {
        let running = self.instances.get(instance)?;
        if running.spawned {
            return Ok(Err(format!("{} runs in a task of its own already", running.name)));
        }
        let mut live = running.callee.lock_owned().await;
        let app = match live.running() {
            None => return Ok(Err(format!("{} is stopped: {}", running.name, live.stopped()))),
            Some((store, instance)) => console::App::new(store, &instance),
        };
        Ok(match app {
            Ok(app) => Ok(App { app, live }),
            Err(e) => Err(format!("{} is not an app: {}", running.name, e.root_cause())),
        })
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

/// Who provides an import of an instance.
#[derive(Clone)]
enum Provided {
    Kernel,
    Device(&'static Device),
    Instance(Arc<Callee<Guest>>),
}

/// All it takes to start an instance, again and again.
#[derive(Clone)]
struct Recipe {
    platform: &'static dyn Platform,
    scheduler: Handle,
    budget: Budget,
    cleanups: Cleanups,
    name: String,
    /// Its code: whatever is the best there is when it starts (see
    /// [`Compiled`]), so that a restart may run faster code.
    compiled: Compiled,
    /// Who provides each of its imports.
    links: Vec<(String, Provided)>,
}

/// Start an instance as `recipe` says, which stops or restarts when it
/// traps as `on_trap` says. An error is a message for init.
async fn start(recipe: Recipe, on_trap: OnTrap) -> Result<Arc<Callee<Guest>>, String> {
    let name = &recipe.name;
    let (component, _) = recipe.compiled.current();
    let imports: Vec<String> = component
        .component_type()
        .imports(component.engine())
        .map(|(name, _)| name.to_string())
        .collect();
    let links = &recipe.links;
    for (i, (interface, _)) in links.iter().enumerate() {
        if !imports.contains(interface) {
            return Err(format!("{name} does not import {interface}"));
        }
        if links[..i].iter().any(|(other, _)| other == interface) {
            return Err(format!("{interface} is linked twice"));
        }
    }
    // A device provides the interfaces of its resources too.
    let device = links.iter().any(|(_, p)| matches!(p, Provided::Device(_)));
    let linked = |import: &String| {
        links.iter().any(|(l, _)| l == import) || (device && DEVICE_TYPES.contains(&import.as_str()))
    };
    if let Some(open) = imports.iter().find(|i| !linked(i)) {
        return Err(format!("nothing is linked to its import {open}"));
    }
    let (store, instance, component) = instantiate(&recipe, component).await?;
    let supervisor = Supervise {
        recipe,
        restart: matches!(on_trap, OnTrap::Restart),
        restarts: Vec::new(),
    };
    Ok(Callee::new(
        &supervisor.recipe.name.clone(),
        store,
        instance,
        &component,
        Some(Box::new(supervisor)),
    ))
}

/// A store with an instance of `component` in it, as `recipe` says, its
/// imports checked already, and the component. An error is a message for
/// init.
async fn instantiate(
    recipe: &Recipe,
    component: Component,
) -> Result<(Store<Guest>, Instance, Component), String> {
    let engine = component.engine().clone();
    let mut guest = Guest::new(recipe.platform, &recipe.scheduler, &recipe.name, &recipe.budget);
    let mut linker = Linker::new(&engine);
    let mut kernel_links = Links::new(recipe.scheduler.clone(), recipe.cleanups.clone());
    for (interface, provider) in &recipe.links {
        let linked = match provider {
            Provided::Kernel => link_to_kernel(&mut linker, interface),
            Provided::Device(device) => {
                guest.device = Some(Claim::new(device)?);
                link_to_device(&mut linker, interface)
            }
            Provided::Instance(callee) => {
                let id = kernel_links.add(callee.clone());
                kernel_links.link(&mut linker, &component, interface, id, |guest: &mut Guest| {
                    &mut guest.links
                })
            }
        };
        linked.map_err(|e| format!("cannot link {interface}: {}", e.root_cause()))?;
    }
    guest.links = kernel_links;
    let mut store = Guest::store(&engine, guest);
    let instance = linker
        .instantiate_async(&mut store, &component)
        .await
        .map_err(|e| format!("{}", e.root_cause()))?;
    Ok((store, instance, component))
}

/// An instance's supervisor: when it traps, report it, and restart it if
/// init said so, up to [`MAX_RESTARTS`] times within
/// [`RESTART_WINDOW_NS`].
struct Supervise {
    recipe: Recipe,
    restart: bool,
    /// When it restarted, within the window.
    restarts: Vec<u64>,
}

impl Supervise {
    async fn restart(&mut self, error: &Error) -> Option<(Store<Guest>, Instance, Component)> {
        let (platform, name) = (self.recipe.platform, &self.recipe.name);
        platform.report(&format!("wasm: {name} trapped: "), &trap_report(error));
        if !self.restart {
            return None;
        }
        let now = self.recipe.scheduler.now_ns();
        self.restarts
            .retain(|&then| now.saturating_sub(then) < RESTART_WINDOW_NS);
        if self.restarts.len() >= MAX_RESTARTS {
            crate::log!(
                platform,
                "wasm: {name} trapped {} times within a minute, so it stays stopped",
                MAX_RESTARTS + 1
            );
            return None;
        }
        self.restarts.push(now);
        let (component, tier) = self.recipe.compiled.current();
        match instantiate(&self.recipe, component).await {
            Ok(fresh) => {
                crate::log!(
                    platform,
                    "wasm: restarted {name} ({} of at most {MAX_RESTARTS} restarts a minute), running {} code",
                    self.restarts.len(),
                    tier.name()
                );
                Some(fresh)
            }
            Err(e) => {
                platform.report(&format!("wasm: cannot restart {name}: "), &e);
                None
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
    fn restart<'a>(&'a mut self, error: &'a Error) -> Restarted<'a, Guest> {
        Box::pin(Supervise::restart(self, error))
    }
}

/// Whether `name` can name an instance.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.'))
}

/// `apps/hello.wasm` is `hello`.
fn short_name(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".wasm").unwrap_or(name)
}

/// What init holds handles to, by their representation.
struct Table<T> {
    slots: Vec<Option<T>>,
    free: Vec<u32>,
    max: usize,
}

impl<T: 'static> Table<T> {
    fn new(max: usize) -> Self {
        Table {
            slots: Vec::new(),
            free: Vec::new(),
            max,
        }
    }

    fn is_full(&self) -> bool {
        self.slots.len() - self.free.len() >= self.max
    }

    /// Insert `value`, for a handle to it (`Ok(Ok(handle))`, as the kernel
    /// interface's functions return it).
    fn insert<E>(&mut self, value: T) -> Result<Result<Resource<T>, E>> {
        let slot = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize] = Some(value);
                slot
            }
            None => {
                self.slots.push(Some(value));
                u32::try_from(self.slots.len() - 1)?
            }
        };
        Ok(Ok(Resource::new_own(slot)))
    }

    fn get(&self, handle: &Resource<T>) -> Result<&T> {
        self.slots
            .get(handle.rep() as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| format_err!("an unknown handle"))
    }

    fn get_mut(&mut self, handle: &Resource<T>) -> Result<&mut T> {
        self.slots
            .get_mut(handle.rep() as usize)
            .and_then(Option::as_mut)
            .ok_or_else(|| format_err!("an unknown handle"))
    }

    fn remove(&mut self, handle: &Resource<T>) -> Result<T> {
        let value = self
            .slots
            .get_mut(handle.rep() as usize)
            .and_then(Option::take)
            .ok_or_else(|| format_err!("an unknown handle"))?;
        self.free.push(handle.rep());
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::{Table, short_name, valid_name};
    use wasmtime::component::Resource;

    #[test]
    fn short_names_drop_the_directory_and_extension() {
        assert_eq!(short_name("apps/hello.wasm"), "hello");
        assert_eq!(short_name("a/b/c.wasm"), "c");
        assert_eq!(short_name("pong.wasm"), "pong");
        assert_eq!(short_name("system/boot.graph"), "boot.graph");
    }

    #[test]
    fn instance_names_are_plain() {
        assert!(valid_name("ping+pong"));
        assert!(valid_name("hello-2.x_y"));
        for name in ["", "a b", "a\u{1b}[2J", "a\nb", "naïve", &"x".repeat(65)] {
            assert!(!valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn tables_reuse_slots_and_refuse_unknown_handles() {
        let mut table = Table::new(2);
        let a: Resource<&str> = table.insert::<()>("a").unwrap().unwrap();
        let b = table.insert::<()>("b").unwrap().unwrap();
        assert!(table.is_full());
        assert_eq!(*table.get(&b).unwrap(), "b");
        assert_eq!(table.remove(&a).unwrap(), "a");
        assert!(table.get(&a).is_err());
        assert!(table.remove(&a).is_err());
        assert!(!table.is_full());
        let c = table.insert::<()>("c").unwrap().unwrap();
        assert_eq!(c.rep(), a.rep());
        assert!(table.get(&Resource::new_own(7)).is_err());
    }
}
