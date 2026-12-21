//! Starting, running and supervising instances: what init's kernel
//! interface and the launcher capability have in common.
//!
//! Every instance alive is in one [`Registry`], whoever started it, so
//! that names stay unique and the number of instances bounded, and so that
//! the launcher can list them all.

use crate::compiler::{Compiled, Compiler, Optimizer};
use crate::devices::{Claim, Device};
use crate::{
    Budget, Guest, MAX_RESTARTS, Platform, RESTART_WINDOW_NS, console, link_to_device, link_to_kernel,
};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use squire_link::{Callee, Cleanups, Links, Live, Restarted, Supervisor};
use squire_sched::{Handle, OwnedMutexGuard};
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Component, Instance, Linker};
use wasmtime::{Error, Store, WasmBacktrace};

/// The interface whose `start` an instance runs as it starts, if its
/// component exports it (`wit/lifecycle.wit`): every compiled Squire
/// file's does, its top-level code being its start.
const LIFECYCLE: &str = "squire:lifecycle/lifecycle@0.1.0";

/// The most instances alive at once, whoever started them, and whether
/// they run in tasks of their own or not. Their memory is bounded by
/// `INSTANCES_MEMORY`, which they share; this bounds the rest (stores,
/// fiber stacks, links, the kernel's tables).
pub const MAX_INSTANCES: usize = 32;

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
    /// Set when its spawned `run` is over.
    done: Arc<AtomicBool>,
    /// Who started it: 0 for init, a launcher's number otherwise.
    owner: usize,
}

impl Registered {
    /// Whether it still counts: someone holds it, and it is not a spawned
    /// instance whose `run` is over.
    fn alive(&self) -> bool {
        self.callee.strong_count() > 0 && !self.done.load(Ordering::Relaxed)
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

    /// The interfaces it imports, by full name, compiling it first if it
    /// was not. An error is the compiler's message.
    pub(crate) async fn imports(
        &mut self,
        context: &Context,
    ) -> wasmtime::Result<Result<Vec<String>, String>> {
        let compiled = match self.compiled(context).await? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        let (component, _) = compiled.current();
        Ok(Ok(linkable_imports(&component)))
    }
}

/// The imports of `component` that something has to be linked to: all
/// but the shared modules it imports, which the kernel gives it
/// (`crate::shared`).
fn linkable_imports(component: &Component) -> Vec<String> {
    component
        .component_type()
        .imports(component.engine())
        .filter(|(_, item)| !matches!(item.ty, ComponentItem::Module(_)))
        .map(|(name, _)| name.into())
        .collect()
}

/// A running instance, which init or a launcher holds a handle to.
pub struct Running {
    pub(crate) callee: Arc<Callee<Guest>>,
    pub(crate) name: String,
    /// Whether its `run` is in a task of its own, which holds its store
    /// for as long as it runs.
    pub(crate) spawned: Arc<AtomicBool>,
    /// Set when its spawned `run` is over: then it is not listed, and its
    /// name is free.
    pub(crate) done: Arc<AtomicBool>,
    /// Set to make it trap at the next timer tick while it runs.
    pub(crate) stop: Arc<AtomicBool>,
}

/// Who provides an import of an instance.
#[derive(Clone)]
pub(crate) enum Provided {
    Kernel,
    Device(&'static Device),
    Instance(Arc<Callee<Guest>>),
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

    /// Start an instance of `loaded` called `name`, with each import in
    /// `links` linked to its provider, which stops or restarts when it
    /// traps as `restart` says, for `owner`. An error is a message for
    /// whoever asked.
    pub(crate) async fn start(
        self: &Arc<Self>,
        name: String,
        loaded: &mut Loaded,
        links: Vec<(String, Provided)>,
        restart: bool,
        owner: usize,
    ) -> wasmtime::Result<Result<Running, String>> {
        let compiled = match loaded.compiled(self).await? {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        Ok(self
            .start_compiled(name, loaded, compiled, links, restart, owner)
            .await)
    }

    /// [`Context::start`], once `loaded` is compiled to `compiled`.
    async fn start_compiled(
        self: &Arc<Self>,
        name: String,
        loaded: &Loaded,
        compiled: Compiled,
        links: Vec<(String, Provided)>,
        restart: bool,
        owner: usize,
    ) -> Result<Running, String> {
        // Let instances that are gone go first, with their memory.
        let deadline = self.scheduler.now_ns().saturating_add(CLEANUP_WAIT_NS);
        while self.cleanups.pending() > 0 && self.scheduler.now_ns() < deadline {
            squire_sched::yield_now().await;
        }
        self.check_name(&name)?;
        let stop = Arc::new(AtomicBool::new(false));
        let recipe = Recipe {
            context: self.clone(),
            name: name.clone(),
            compiled: compiled.clone(),
            links,
            stop: stop.clone(),
        };
        let callee = start(recipe, restart).await?;
        // In use: worth optimizing, if it is not yet.
        self.optimizer.started(&loaded.name, &loaded.wasm, &compiled);
        let spawned = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        {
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
                done: done.clone(),
                owner,
            });
        }
        Ok(Running {
            callee,
            name,
            spawned,
            done,
            stop,
        })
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
        app(running).await?.run(args).await
    }

    /// Call `running`'s `run` with `args` in a task of its own.
    pub(crate) async fn spawn(&self, running: &Running, args: Vec<String>) -> Result<(), String> {
        // A spawned `run` holds the store for as long as it runs, so calls
        // from its callers would wait forever.
        if Arc::strong_count(&running.callee) > 1 {
            return Err(format!(
                "{} has callers linked to it, so it cannot run in a task of its own",
                running.name
            ));
        }
        let app = app(running).await?;
        running.spawned.store(true, Ordering::Relaxed);
        let callee = running.callee.clone();
        let stop = running.stop.clone();
        let done = running.done.clone();
        let platform = self.platform;
        self.scheduler.spawn(async move {
            let name: String = app.live.name().into();
            match app.run(args).await {
                Ok(()) => crate::log!(platform, "wasm: {name} finished"),
                // Its supervisor said it stopped.
                Err(_) if stop.load(Ordering::Relaxed) => {}
                Err(e) => platform.report(&format!("wasm: {name} failed: "), &e),
            }
            // Alive (and counted) until its `run` is done: then only the
            // handle its starter holds keeps it, until dropped.
            done.store(true, Ordering::Relaxed);
            drop(callee);
        });
        Ok(())
    }
}

/// `running` as an app, ready to run, once it is done with the calls it
/// is serving. An error if it runs in a task of its own, is stopped, or is
/// not an app.
async fn app(running: &Running) -> Result<App, String> {
    if running.spawned.load(Ordering::Relaxed) {
        return Err(format!("{} runs in a task of its own already", running.name));
    }
    let mut live = running.callee.lock_owned().await;
    let app = match live.running() {
        None => return Err(format!("{} is stopped: {}", running.name, live.stopped())),
        Some((store, instance)) => console::App::new(store, &instance),
    };
    match app {
        Ok(app) => Ok(App { app, live }),
        Err(e) => Err(format!("{} is not an app: {}", running.name, e.root_cause())),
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
    /// Who provides each of its imports.
    links: Vec<(String, Provided)>,
    /// Set when someone stops it: it is not restarted then.
    stop: Arc<AtomicBool>,
}

/// Start an instance as `recipe` says, which stops or restarts when it
/// traps as `restart` says. An error is a message for whoever asked.
async fn start(recipe: Recipe, restart: bool) -> Result<Arc<Callee<Guest>>, String> {
    let name = &recipe.name;
    let (component, _) = recipe.compiled.current();
    let imports = linkable_imports(&component);
    let links = &recipe.links;
    for (i, (interface, provider)) in links.iter().enumerate() {
        if !imports.contains(interface) {
            return Err(format!("{name} does not import {interface}"));
        }
        if links[..i].iter().any(|(other, _)| other == interface) {
            return Err(format!("{interface} is linked twice"));
        }
        if let Provided::Device(device) = provider
            && *interface != device.interface()
        {
            return Err(format!(
                "{} provides {}, not {interface}",
                device.name,
                device.interface()
            ));
        }
    }
    // A device provides the interfaces of its resources too.
    let device = links.iter().find_map(|(_, p)| match p {
        Provided::Device(device) => Some(*device),
        _ => None,
    });
    let linked = |import: &String| {
        links.iter().any(|(l, _)| l == import)
            || device.is_some_and(|d| d.resource_interfaces().contains(&import.as_str()))
    };
    if let Some(open) = imports.iter().find(|i| !linked(i)) {
        return Err(format!("nothing is linked to its import {open}"));
    }
    let platform = recipe.context.platform;
    let began = platform.now_ns();
    let (store, instance, component) = instantiate(&recipe, component).await?;
    crate::log!(
        platform,
        "wasm: instantiated {name} in {} ms, with {} KiB of memory",
        (platform.now_ns() - began) / 1_000_000,
        store.data().limits.taken >> 10,
    );
    let supervisor = Supervise {
        recipe,
        restart,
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
/// whoever asked.
async fn instantiate(
    recipe: &Recipe,
    component: Component,
) -> Result<(Store<Guest>, Instance, Component), String> {
    let context = &recipe.context;
    let engine = component.engine().clone();
    let mut guest = Guest::new(
        context.platform,
        &context.scheduler,
        &recipe.name,
        &context.budget,
    );
    guest.stop = recipe.stop.clone();
    let mut linker = Linker::new(&engine);
    let mut kernel_links = Links::new(context.scheduler.clone(), context.cleanups.clone());
    for (interface, provider) in &recipe.links {
        let linked = match provider {
            Provided::Kernel => link_to_kernel(&mut linker, interface).map(|()| {
                if interface == crate::LAUNCHER {
                    // It can pass on what it was given, but no device.
                    let grants = recipe
                        .links
                        .iter()
                        .filter(|(_, p)| !matches!(p, Provided::Device(_)))
                        .cloned()
                        .collect();
                    guest.launcher = Some(crate::launch::Launcher::new(context.clone(), grants));
                }
            }),
            Provided::Device(device) => {
                if guest.device.is_some() {
                    return Err("a driver gets one device".into());
                }
                link_to_device(&mut linker, device, interface).and_then(|()| {
                    guest.device = Some(Claim::new(device, context.platform).map_err(Error::msg)?);
                    Ok(())
                })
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
    // The shared modules it imports, compiled with it.
    for (import, module) in recipe.compiled.modules().iter() {
        linker
            .root()
            .module(import, module)
            .map_err(|e| format!("cannot link the shared module {import}: {}", e.root_cause()))?;
    }
    guest.links = kernel_links;
    let mut store = Guest::store(&engine, guest);
    let instance = linker
        .instantiate_async(&mut store, &component)
        .await
        .map_err(|e| format!("{}", e.root_cause()))?;
    // It sets itself up before anyone can call it: if it cannot, it is
    // dropped here, and with it any device it claimed.
    lifecycle_start(&mut store, &instance).await?;
    Ok((store, instance, component))
}

/// Run the [`LIFECYCLE`] `start` of `instance`, if it exports it: what
/// it failed with, or how it trapped.
async fn lifecycle_start<T: Send + 'static>(store: &mut Store<T>, instance: &Instance) -> Result<(), String> {
    let Some(interface) = instance.get_export_index(&mut *store, None, LIFECYCLE) else {
        return Ok(());
    };
    let start = instance
        .get_export_index(&mut *store, Some(&interface), "start")
        .ok_or_else(|| format!("its {LIFECYCLE} has no start"))?;
    let start = instance
        .get_typed_func::<(), (Result<(), String>,)>(&mut *store, start)
        .map_err(|e| format!("its {LIFECYCLE} start has the wrong type: {e}"))?;
    match start.call_async(&mut *store, ()).await {
        Ok((Ok(()),)) => Ok(()),
        Ok((Err(e),)) => Err(format!("it failed to start: {e}")),
        Err(trap) => Err(format!("it trapped as it started: {}", trap_report(&trap))),
    }
}

/// An instance's supervisor: when it traps, report it, and restart it if
/// asked to, up to [`MAX_RESTARTS`] times within [`RESTART_WINDOW_NS`],
/// unless someone stopped it.
struct Supervise {
    recipe: Recipe,
    restart: bool,
    /// When it restarted, within the window.
    restarts: Vec<u64>,
}

impl Supervise {
    async fn restart(&mut self, error: &Error) -> Option<(Store<Guest>, Instance, Component)> {
        let context = &self.recipe.context;
        let (platform, name) = (context.platform, &self.recipe.name);
        if self.recipe.stop.load(Ordering::Relaxed) {
            crate::log!(platform, "wasm: stopped {name}");
            return None;
        }
        platform.report(&format!("wasm: {name} trapped: "), &trap_report(error));
        if !self.restart {
            return None;
        }
        let now = context.scheduler.now_ns();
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
mod tests {
    use super::{LIFECYCLE, Store, String, lifecycle_start, short_name, valid_name};

    /// What [`lifecycle_start`] makes of a component whose lifecycle
    /// start returns `start` (the body of a core function returning a
    /// pointer to its result), or of one without it.
    fn started(start: Option<&str>) -> Result<(), String> {
        use wasmtime::component::{Component, Linker};
        let engine = wasmtime::Engine::new(&squire_engine::config()).unwrap();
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
        let mut run = core::pin::pin!(run);
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        loop {
            if let core::task::Poll::Ready(started) = run.as_mut().poll(&mut cx) {
                return started;
            }
        }
    }

    #[test]
    fn an_instance_that_cannot_start_fails() {
        // The case at 0 is ok, the one at 16 an error.
        assert_eq!(started(Some("i32.const 0")), Ok(()));
        assert_eq!(
            started(Some("i32.const 16")),
            Err("it failed to start: no go".into())
        );
        let trapped = started(Some("unreachable")).unwrap_err();
        assert!(trapped.starts_with("it trapped as it started: "), "{trapped}");
        // A component that does not export it just starts.
        assert_eq!(started(None), Ok(()));
    }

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
}
