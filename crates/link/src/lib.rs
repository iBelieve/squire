//! Kernel links: wiring one component instance's imports to another
//! instance's exports, with each instance in a store of its own.
//!
//! Squire links components in two ways (milestone 4):
//!
//! - A **fused link** composes the caller and the callee into one component
//!   ahead of time (the compiler component's `compose`). Wasmtime then
//!   compiles each call between them into a direct adapter: no kernel code
//!   runs, but the two share one store, so a trap in either ends both.
//! - A **kernel link**, this crate, keeps them apart: each has its own store,
//!   memory limit and instance state, and the kernel forwards every call.
//!   That costs more per call, and buys the planning doc's crash decision
//!   (milestone 8): the two survive each other's traps.
//!
//! A [`Callee`] is an instance that serves calls through kernel links. Many
//! callers can link to the same one (milestone 5: init's composition graph
//! shares one `pong` between its callers). Each caller has its own
//! [`Links`], holding the callees it is linked to and the resources it holds
//! in each.
//!
//! Calls are async (milestone 6): each caller runs in a task of the kernel's
//! scheduler (`squire-sched`). A callee whose functions are not async runs
//! one call at a time. A call to one that is busy, say with another caller's
//! call that was preempted halfway, waits its turn instead of failing; other
//! tasks run meanwhile. A callee that exports an async function serves many
//! calls at once (see `serve.rs`): each starts right away, and goes on as the
//! others wait. Callers can only link to instances started before them, so
//! calls cannot go round in a cycle and wait for each other forever.
//!
//! While a call of a function that is not async runs, its caller waits as a
//! whole. An async function (`async func` in WIT) is called as the
//! component model means it: the caller's other tasks run meanwhile, and
//! may call other callees, so calls to two of them overlap.
//!
//! When a callee traps, it is gone: its store is dropped, and the call that
//! trapped fails, with all others it was serving. A failed call's caller gets an error result if the function returns
//! a `result` whose error is a `string` or nothing (like the functions of
//! `squire:serial/port`), and traps too otherwise, since there is no value
//! to give it. The callee's [`Supervisor`] then decides whether a fresh
//! instance of the same component takes its place; calls after that reach
//! the fresh instance, and those before it fail the same way as the call
//! that trapped. Resources the caller held in the instance that trapped
//! are gone with it: using one fails the call, and dropping one does
//! nothing.
//!
//! A link is to a callee's place, which can be empty from the start
//! ([`Callee::empty`]): the machine lacks the device it drives, say. Calls
//! then fail as they do after a trap, so a caller that uses functions with
//! such results can run without it ([`cannot_fail`] finds the others). An
//! import that no callee provides at all is linked to nothing
//! ([`Links::link_nothing`]), which fails the same way.
//!
//! The caller imports an interface; [`Links::link`] defines each function in
//! it, in the caller's [`Linker`], as a call to the function of the same
//! name that the callee exports. Values are passed through as they are (the
//! canonical ABI copies them out of the caller and into the callee; a list
//! of numbers is copied as one block of memory each time, as strings are),
//! except resources: a resource handle belongs to one store, so the callee's
//! resources are held here, and the caller gets a handle of a host resource
//! type standing in for each.
//!
//! A `stream<u8>`, and the future that says how it ended, belong to one store
//! too: the kernel passes the bytes on, a part at a time, as the reader asks
//! for them (see `stream.rs`). A function can only take a stream together
//! with such a future.
//!
//! Types are checked when linking: every function the caller imports must
//! have the same type in the callee, down to whether each resource is owned
//! or borrowed. Values are checked again when they cross: Wasmtime checks
//! them against the callee's function type, and a stand-in handle only maps
//! back to the callee's resource of the same type. A caller that imports
//! something the callee does not export fails to link.

#![no_std]

extern crate alloc;

mod serve;
mod stream;

pub use serve::{MAX_ARGUMENT_BYTES, MAX_CALLS, MAX_RESULT_BYTES};
pub use stream::MAX_STREAMS;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use squire_sched::{Handle, MutexGuard, OwnedMutexGuard};
use stream::{Passing, Side, Streams};
use wasmtime::component::types::{ComponentFunc, ComponentItem, Type};
use wasmtime::component::{
    Accessor, Component, ComponentExportIndex, Instance, Linker, ResourceAny, ResourceDynamic, ResourceType,
    Val,
};
use wasmtime::{AsContextMut, Error, Result, Store, StoreContextMut, bail, format_err};

/// The most resources a caller may hold through one link at a time. Each
/// takes a slot in the kernel's heap, so a caller that made resources in a
/// loop would otherwise grow it without bound.
pub const MAX_HANDLES: usize = 1 << 16;

/// An instance that serves calls through kernel links, in a store of its
/// own, or the instances that take its place when it traps. Shared (through
/// [`Arc`]) by every caller linked to it, and by whoever started it.
pub struct Callee<U: Send + 'static> {
    live: Arc<squire_sched::Mutex<Live<U>>>,
    /// What it is asked to do, if it exports async functions, or if streams
    /// can go through its links: then it serves many calls at once.
    /// Otherwise, each call locks `live`.
    queue: Option<Arc<serve::Queue<U>>>,
    /// What it exports, by interface: functions and resources by name.
    /// The same for every instance of the component.
    exports: Vec<(String, Vec<(String, Export)>)>,
    /// Its resource types, by number, as its component's types name them (in
    /// its functions' types).
    resource_types: Vec<ResourceType>,
    /// Where its instance counts while it ends, if it has links.
    cleanups: Option<Cleanups>,
}

/// A function or resource that a callee exports.
#[derive(Clone)]
enum Export {
    /// A function, by its number among the callee's (see [`Live::funcs`]),
    /// and its type.
    Func(usize, ComponentFunc),
    /// A resource type, by its number among the callee's (see
    /// [`Running::resources`]).
    Resource(usize),
}

/// What a [`Supervisor`] restarts a callee with: a fresh store, and an
/// instance in it of the component it was instantiated from, or nothing.
pub type Restarted<'a, U> =
    Pin<Box<dyn Future<Output = Option<(Store<U>, Instance, Component)>> + Send + 'a>>;

/// Decides what happens when a callee traps (see [`Live::trapped`]).
pub trait Supervisor<U>: Send {
    /// The instance trapped with `error`, and is gone: its store is
    /// dropped, with whatever it held. Return a fresh store and instance
    /// to take its place, with the [`Component`] it is an instance of, or
    /// `None` to leave it stopped. The component has to be the same
    /// WebAssembly component, but it may be compiled again (to faster
    /// code, say): exports are found by name. Reporting the trap is up to
    /// the supervisor too.
    fn restart<'a>(&'a mut self, error: &'a Error) -> Restarted<'a, U>;
}

/// The instance behind a [`Callee`], locked for one call at a time: the
/// running one, or why there is none.
pub struct Live<U: Send + 'static> {
    name: String,
    running: Option<Running<U>>,
    /// Why it is stopped, when it is.
    stopped: String,
    /// How many instances trapped so far. Resources belong to the instance
    /// of their generation.
    generation: u64,
    supervisor: Option<Box<dyn Supervisor<U>>>,
    /// Its exported functions, by number (see [`Export::Func`]): where the
    /// running instance's component exports them.
    funcs: Vec<ComponentExportIndex>,
    /// Where each of its resource types is exported, by number, to find
    /// them in a fresh instance.
    resource_exports: Vec<ComponentExportIndex>,
    /// The interface and name of each of [`Live::funcs`], then of each of
    /// [`Live::resource_exports`], to find them in a component compiled
    /// again.
    paths: Vec<(String, String)>,
    /// Finds its own links, in which it is the caller (see [`Callee::new`]).
    links: Option<GetLinks<U>>,
    /// What it is asked to do (see [`Callee`]), if anything.
    queue: Weak<serve::Queue<U>>,
}

/// Finds an instance's links in its store's data.
pub type GetLinks<U> = fn(&mut U) -> &mut Links<U>;

/// A running instance, in its store.
struct Running<U: 'static> {
    store: Store<U>,
    instance: Instance,
    /// Its resource types, by number.
    resources: Vec<ResourceType>,
    /// The streams that its links hold an end of in the store.
    streams: Streams,
}

impl<U: Send + 'static> Drop for Callee<U> {
    /// It ends, with the calls it is serving: their callers are gone, for
    /// they held it.
    fn drop(&mut self) {
        if let Some(queue) = &self.queue {
            queue.close(self.cleanups.as_ref());
        }
    }
}

impl<U: Send + 'static> Callee<U> {
    /// `instance` of `component`, which lives in `store`, as a callee
    /// called `name`. When it traps, `supervisor` decides what happens;
    /// without one, it stays stopped. If it is linked to callees of its own,
    /// `links` finds those links in its store's data.
    pub fn new(
        name: &str,
        mut store: Store<U>,
        instance: Instance,
        component: &Component,
        supervisor: Option<Box<dyn Supervisor<U>>>,
        links: Option<GetLinks<U>>,
    ) -> Arc<Self> {
        let cleanups = links.map(|links| links(store.data_mut()).cleanups.clone());
        let stopped = format!("{name} lacks its component's exports");
        let callee = Callee::with(name, component, supervisor, links, cleanups, stopped);
        // (Not before there is a queue: streams that are open already need a
        // session.)
        callee
            .live
            .try_lock()
            .expect("nobody else has it yet")
            .start(store, instance);
        callee
    }

    /// The place of an instance of `component` called `name`, with nothing
    /// in it, for the reason `why`. Callers can link to it as to a running
    /// one, with the same type checks, and every call fails with `why`, like
    /// a call to an instance that trapped.
    pub fn empty(name: &str, component: &Component, why: String) -> Arc<Self> {
        Callee::with(name, component, None, None, None, why)
    }

    /// A callee that exports what `component` does, in which nothing runs
    /// yet, for the reason `stopped`. Its exports are looked up now, so that
    /// linking to it never has to wait for a call it is busy with.
    fn with(
        name: &str,
        component: &Component,
        supervisor: Option<Box<dyn Supervisor<U>>>,
        links: Option<GetLinks<U>>,
        cleanups: Option<Cleanups>,
        stopped: String,
    ) -> Arc<Self> {
        let engine = component.engine();
        let mut exports = Vec::new();
        let mut resource_exports = Vec::new();
        let mut resource_paths = Vec::new();
        let mut resource_types: Vec<ResourceType> = Vec::new();
        let mut funcs = Vec::new();
        let mut paths = Vec::new();
        for (interface, item) in component.component_type().exports(engine) {
            let ComponentItem::ComponentInstance(ty) = item.ty else {
                continue;
            };
            let Some(export) = component.get_export_index(None, interface) else {
                continue;
            };
            let mut items = Vec::new();
            for (name, item) in ty.exports(engine) {
                let Some(index) = component.get_export_index(Some(&export), name) else {
                    continue;
                };
                match item.ty {
                    ComponentItem::ComponentFunc(ty) => {
                        items.push((name.into(), Export::Func(funcs.len(), ty)));
                        funcs.push(index);
                        paths.push((interface.into(), name.into()));
                    }
                    ComponentItem::Resource(ty) => {
                        // One interface can `use` another's resource: it
                        // is the same resource, with the same number.
                        let number = match resource_types.iter().position(|&t| t == ty) {
                            Some(number) => number,
                            None => {
                                resource_types.push(ty);
                                resource_exports.push(index);
                                resource_paths.push((interface.into(), name.into()));
                                resource_types.len() - 1
                            }
                        };
                        items.push((name.into(), Export::Resource(number)));
                    }
                    _ => {}
                }
            }
            exports.push((interface.into(), items));
        }
        paths.extend(resource_paths);
        let has_async = exports
            .iter()
            .flat_map(|(_, items)| items)
            .any(|(_, export)| matches!(export, Export::Func(_, ty) if ty.async_()));
        let serves = has_async || passes_streams(component);
        let live = |queue| {
            let live = Live {
                name: name.into(),
                running: None,
                stopped,
                generation: 0,
                supervisor,
                funcs,
                resource_exports,
                paths,
                links,
                queue,
            };
            Arc::new(squire_sched::Mutex::new(live))
        };
        let (live, queue) = if serves {
            let queue = serve::Queue::new(live);
            (queue.live(), Some(queue))
        } else {
            (live(Weak::new()), None)
        };
        Arc::new(Callee {
            queue,
            live,
            exports,
            resource_types,
            cleanups,
        })
    }

    /// Why nothing runs in it, if nothing does: it is [`Callee::empty`], or
    /// it trapped and stays stopped. One that is busy with a call runs.
    pub fn stopped(&self) -> Option<String> {
        let live = self.live.try_lock()?;
        live.running.is_none().then(|| live.stopped.clone())
    }

    /// Whether it exports the function `name` in the interface
    /// `interface` (a full name).
    pub fn exports(&self, interface: &str, name: &str) -> bool {
        self.exports.iter().any(|(i, items)| {
            i == interface
                && items
                    .iter()
                    .any(|(n, export)| n == name && matches!(export, Export::Func(..)))
        })
    }

    /// The callee, to call it directly, once its current call (and any
    /// others waiting before this one) is done. If it serves many calls at
    /// once, that is once none is left: it takes new ones meanwhile, as
    /// those it is serving may wait for them. (Streams that are open do not
    /// hold it up.)
    pub async fn lock(&self) -> MutexGuard<'_, Live<U>> {
        let _waiting = self.queue.as_ref().map(serve::Queue::wait_for_lock);
        self.live.lock().await
    }

    /// Like [`Callee::lock`], with a guard that can move into a task of its
    /// own.
    pub fn lock_owned(&self) -> impl Future<Output = OwnedMutexGuard<Live<U>>> + Send + use<U> {
        let queue = self.queue.clone();
        let lock = self.live.lock_owned();
        async move {
            let _waiting = queue.as_ref().map(serve::Queue::wait_for_lock);
            lock.await
        }
    }

    /// The callee, or an error if it is busy with a call.
    pub fn try_lock(&self) -> Result<MutexGuard<'_, Live<U>>> {
        self.live
            .try_lock()
            .ok_or_else(|| format_err!("it is busy with another call"))
    }
}

impl<U: Send + 'static> Drop for Live<U> {
    /// It is stopped, in the middle of the streams it was writing.
    fn drop(&mut self) {
        if let Some(running) = &self.running {
            running.streams.fail(&format!("{} was stopped", self.name));
        }
    }
}

impl<U: Send + 'static> Live<U> {
    /// `instance`, in `store`, runs from now on, unless it lacks one of the
    /// resource types: whether it does.
    fn start(&mut self, mut store: Store<U>, instance: Instance) -> bool {
        let resources = self
            .resource_exports
            .iter()
            .map(|index| instance.get_resource(&mut store, index))
            .collect::<Option<Vec<_>>>();
        let Some(resources) = resources else {
            return false;
        };
        let streams = match self.links {
            Some(links) => {
                let links = links(store.data_mut());
                let (queue, scheduler) = (self.queue.clone(), links.scheduler.clone());
                links.streams.on_open(Arc::new(move || {
                    if let Some(queue) = queue.upgrade() {
                        queue.start_session(&scheduler);
                    }
                }));
                links.streams.clone()
            }
            // Only calls to it open any, which a session serves.
            None => Streams::default(),
        };
        self.running = Some(Running {
            store,
            instance,
            resources,
            streams,
        });
        true
    }

    /// Its name, for messages.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Its store and instance, unless it is stopped.
    pub fn running(&mut self) -> Option<(&mut Store<U>, Instance)> {
        let running = self.running.as_mut()?;
        Some((&mut running.store, running.instance))
    }

    /// Why it is stopped (meaningful only when [`Live::running`] is
    /// `None`).
    pub fn stopped(&self) -> &str {
        &self.stopped
    }

    /// How many of its instances trapped so far.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Its instance trapped with `error` (in a call to it, or in a call
    /// made with [`Live::running`]): drop it, and have the supervisor
    /// decide whether a fresh one takes its place. Returns a message for
    /// whoever called it.
    pub async fn trapped(&mut self, error: Error) -> String {
        let message = format!("{} trapped: {}", self.name, error.root_cause());
        // The store goes first, and with it what it held (such as a
        // device), so that a fresh instance can have it.
        if let Some(running) = self.running.take() {
            running.streams.fail(&message);
        }
        self.generation += 1;
        self.stopped = message.clone();
        let Some(supervisor) = &mut self.supervisor else {
            return message;
        };
        if let Some((store, instance, component)) = supervisor.restart(&error).await {
            // The same WebAssembly, so the same exports, but maybe compiled
            // again: find them in this component.
            let found = self
                .paths
                .iter()
                .map(|(interface, name)| {
                    let interface = component.get_export_index(None, interface)?;
                    component.get_export_index(Some(&interface), name)
                })
                .collect::<Option<Vec<_>>>();
            let started = found.is_some_and(|mut funcs| {
                self.resource_exports = funcs.split_off(self.funcs.len());
                self.funcs = funcs;
                self.start(store, instance)
            });
            if !started {
                self.stopped = format!("{message}, and its fresh instance lacks its exports");
            }
        }
        message
    }

    /// Drop `resource`, of the instance `generation`, if that is the one
    /// running.
    async fn drop_resource(&mut self, resource: ResourceAny, generation: u64) {
        if self.generation != generation {
            return;
        }
        let Some(running) = &mut self.running else {
            return;
        };
        if let Err(trap) = resource.resource_drop_async(&mut running.store).await {
            self.trapped(trap).await;
        }
    }

    /// Why a call fails that uses a resource of an instance that is gone.
    fn gone(&self) -> String {
        match self.running {
            Some(_) => format!("the resource was in {} before it trapped", self.name),
            None => self.stopped.clone(),
        }
    }

    /// Call the function with the number `func` (see [`Export::Func`])
    /// with `params`, for `results`. If it traps, or the callee is stopped,
    /// the call fails as `error` says.
    async fn call(
        &mut self,
        func: usize,
        params: &[Val],
        results: &mut [Val],
        error: Option<ErrorResult>,
    ) -> Result<()> {
        let Some(running) = &mut self.running else {
            return fail(error, results, self.stopped.clone());
        };
        let Some(func) = running.instance.get_func(&mut running.store, self.funcs[func]) else {
            // The supervisor broke its promise of the same component.
            let message = format!("{} has no such function", self.name);
            return fail(error, results, message);
        };
        match func.call_async(&mut running.store, params, results).await {
            Ok(()) => Ok(()),
            Err(trap) => {
                let message = self.trapped(trap).await;
                fail(error, results, message)
            }
        }
    }
}

/// How a function tells its caller that a call failed, if it can: it
/// returns a `result` with an error of this shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorResult {
    /// `result<_, string>`: a message.
    Message,
    /// `result` with no error type.
    Empty,
}

impl ErrorResult {
    /// How `ty` can fail, if it can.
    fn of(ty: &ComponentFunc) -> Option<ErrorResult> {
        let mut results = ty.results();
        let (Some(Type::Result(result)), None) = (results.next(), results.next()) else {
            return None;
        };
        match result.err() {
            None => Some(ErrorResult::Empty),
            Some(Type::String) => Some(ErrorResult::Message),
            Some(_) => None,
        }
    }
}

/// The first function of `component`'s import `name` that cannot tell its
/// caller that a call failed, if there is one: it does not return a `result`
/// whose error is a `string` or nothing. Linked to nothing, or to a callee
/// with nothing in it ([`Callee::empty`]), calling it traps. A resource's
/// methods do not count: no one has a resource of what is not there.
pub fn cannot_fail(component: &Component, name: &str) -> Option<String> {
    let engine = component.engine();
    let component = component.component_type();
    let ComponentItem::ComponentInstance(import) = component.get_import(engine, name)?.ty else {
        return None;
    };
    import.exports(engine).find_map(|(name, item)| match item.ty {
        ComponentItem::ComponentFunc(ty)
            if !name.starts_with("[method]") && ErrorResult::of(&ty).is_none() =>
        {
            Some(name.into())
        }
        _ => None,
    })
}

/// Fail a call with `message`: as an error result if the function has one
/// (`error`), else as an error, which traps the caller.
fn fail(error: Option<ErrorResult>, results: &mut [Val], message: String) -> Result<()> {
    let value = match error {
        Some(ErrorResult::Message) => Some(Box::new(Val::String(message))),
        Some(ErrorResult::Empty) => None,
        None => bail!("{message}"),
    };
    results[0] = Val::Result(Err(value));
    Ok(())
}

/// The callees one caller is linked to, and the resources the caller holds
/// in them. Lives in the caller's store data, where the functions
/// [`Links::link`] defines find it. Dropping it drops the resources the
/// caller still holds, in their callees.
pub struct Links<U: Send + 'static> {
    providers: Vec<Provider<U>>,
    /// The next host resource type number to stand in for a callee's
    /// resource type in the caller.
    next_type: u32,
    /// The caller's resource types that nothing provides, each with the
    /// number of the host resource type standing in for it.
    nothing: Vec<(ResourceType, u32)>,
    /// What its calls of async functions take. (There is one other at most.)
    counts: Arc<serve::Counts>,
    /// The streams that they hold an end of in the caller's store, and those
    /// that calls to the caller itself opened there, if it is a callee too.
    streams: Streams,
    /// Where dropping the caller's leftover resources runs (see `Drop`).
    scheduler: Handle,
    cleanups: Cleanups,
}

/// Counts the tasks that drop callers' leftover resources (see [`Links`])
/// and have not finished. A callee stays alive, memory and all, until its
/// task is done, so whoever hands out memory can wait for them.
#[derive(Clone, Default)]
pub struct Cleanups(Arc<AtomicUsize>);

impl Cleanups {
    /// How many are still running.
    pub fn pending(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

/// One pending cleanup, counted until it is dropped.
struct Cleanup(Cleanups);

impl Cleanup {
    fn new(cleanups: &Cleanups) -> Self {
        cleanups.0.fetch_add(1, Ordering::AcqRel);
        Cleanup(cleanups.clone())
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Names a callee added with [`Links::add`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderId(usize);

/// A callee, as one caller sees it.
struct Provider<U: Send + 'static> {
    callee: Arc<Callee<U>>,
    /// The callee's resources that the caller holds handles to. A stand-in
    /// handle's representation is its index here.
    handles: Handles,
    /// The callee's resource types (by number) that the caller imports,
    /// each with the number of the host resource type standing in for it
    /// in the caller.
    types: Vec<(usize, u32)>,
}

impl<U: Send + 'static> Drop for Links<U> {
    /// Drop the resources the caller still holds, in their callees. That
    /// runs their destructors, which is guest code: it waits for each callee
    /// to be free, and then runs and can be preempted like any call, so it
    /// is a task of its own. Errors are ignored: a callee that traps there
    /// is handled as any trap, and the caller is gone.
    fn drop(&mut self) {
        // The store goes, maybe in the middle of what it writes. (The data
        // goes first, and if it is a callee's, that said more already.)
        self.streams.fail("its writer was stopped");
        for provider in &mut self.providers {
            let resources: Vec<Held> = provider.handles.drain().collect();
            if resources.is_empty() {
                continue;
            }
            let callee = provider.callee.clone();
            let cleanup = Cleanup::new(&self.cleanups);
            let scheduler = self.scheduler.clone();
            self.scheduler.spawn(async move {
                for held in resources {
                    drop_resource(&callee, &scheduler, held).await;
                }
                drop(callee);
                drop(cleanup);
            });
        }
    }
}

/// Drop a resource that a caller `held` in `callee`. Nothing to do if its
/// instance is gone.
async fn drop_resource<U: Send + 'static>(callee: &Arc<Callee<U>>, scheduler: &Handle, held: Held) {
    let Held {
        resource, generation, ..
    } = held;
    discard(callee, scheduler, resource, generation).await;
}

/// Drop `resource`, of the instance `generation` of `callee`.
async fn discard<U: Send + 'static>(
    callee: &Arc<Callee<U>>,
    scheduler: &Handle,
    resource: ResourceAny,
    generation: u64,
) {
    match &callee.queue {
        Some(queue) => queue.drop_resource(scheduler, resource, generation).await,
        None => callee.lock().await.drop_resource(resource, generation).await,
    }
}

impl<U: Send + 'static> Links<U> {
    /// No links yet. Dropping resources left over when the caller goes runs
    /// on `scheduler`, counted in `cleanups`.
    pub fn new(scheduler: Handle, cleanups: Cleanups) -> Self {
        Links {
            providers: Vec::new(),
            next_type: 0,
            nothing: Vec::new(),
            counts: Arc::default(),
            streams: Streams::default(),
            scheduler,
            cleanups,
        }
    }

    /// Add `callee`, which the caller can then be linked to. Adding the same
    /// callee again gives the same id, so that resources shared between its
    /// interfaces stay the same resources.
    pub fn add(&mut self, callee: Arc<Callee<U>>) -> ProviderId {
        if let Some(i) = self
            .providers
            .iter()
            .position(|p| Arc::ptr_eq(&p.callee, &callee))
        {
            return ProviderId(i);
        }
        self.providers.push(Provider {
            callee,
            handles: Handles::default(),
            types: Vec::new(),
        });
        ProviderId(self.providers.len() - 1)
    }

    /// The callee `id`.
    pub fn callee(&self, id: ProviderId) -> &Arc<Callee<U>> {
        &self.providers[id.0].callee
    }

    /// How many of `id`'s resources the caller holds.
    pub fn handles(&self, id: ProviderId) -> usize {
        self.providers[id.0].handles.len()
    }

    /// Define every function and resource of `component`'s import `name` in
    /// `linker`: an interface by its own name (`squire:ping/pong@0.1.0`), or
    /// under a name the component gave it (`left`, which `implements` the
    /// interface). They are
    /// calls to what the callee `provider` exports under the same names. `get` finds
    /// these links in the data of the store the caller is instantiated in;
    /// they must be in it by then.
    pub fn link<T: Send + 'static>(
        &mut self,
        linker: &mut Linker<T>,
        component: &Component,
        name: &str,
        provider: ProviderId,
        get: fn(&mut T) -> &mut Links<U>,
    ) -> Result<()> {
        let engine = linker.engine().clone();
        let component_ty = component.component_type();
        let Some(import) = component_ty.get_import(&engine, name) else {
            bail!("the component does not import {name}");
        };
        // The provider exports the interface by its own name.
        let interface = import.implements.unwrap_or(name);
        let ComponentItem::ComponentInstance(import) = import.ty else {
            bail!("{interface} is not an interface");
        };
        let Provider { callee, types, .. } = &mut self.providers[provider.0];
        let Some((_, exports)) = callee.exports.iter().find(|(name, _)| name == interface) else {
            bail!("the provider does not export {interface}");
        };
        // The caller's resource types in this interface, by the provider's
        // number for the resource of the same name.
        let mut caller_resources = Vec::new();
        for (name, item) in import.exports(&engine) {
            if let ComponentItem::Resource(ty) = item.ty
                && let Some((_, Export::Resource(number))) = exports.iter().find(|(n, _)| n == name)
            {
                caller_resources.push((ty, *number));
            }
        }
        let resource_types = &callee.resource_types;
        let same_resource = |a: &ResourceType, b: &ResourceType| {
            let a = caller_resources.iter().find(|(ty, _)| ty == a).map(|&(_, n)| n);
            let b = resource_types.iter().position(|ty| ty == b);
            a.is_some() && a == b
        };
        let mut linker = linker.instance(name)?;
        for (name, item) in import.exports(&engine) {
            // Named types (records, enums and so on) need no definition.
            if let ComponentItem::Type(_) = item.ty {
                continue;
            }
            let Some((_, export)) = exports.iter().find(|(n, _)| n == name) else {
                bail!("the provider does not export {name} in {interface}");
            };
            match item.ty {
                ComponentItem::Resource(_) => {
                    let Export::Resource(number) = *export else {
                        bail!("{name} in {interface} is not a resource in the provider");
                    };
                    let stand_in = match types.iter().find(|&&(n, _)| n == number) {
                        Some(&(_, stand_in)) => stand_in,
                        None => {
                            let stand_in = self.next_type;
                            self.next_type += 1;
                            types.push((number, stand_in));
                            stand_in
                        }
                    };
                    linker.resource_async(
                        name,
                        ResourceType::host_dynamic(stand_in),
                        move |mut store, rep| {
                            Box::new(async move {
                                let links = get(store.data_mut());
                                let scheduler = links.scheduler.clone();
                                let provider = &mut links.providers[provider.0];
                                let Some(held) = provider.handles.take(rep) else {
                                    bail!("dropped an unknown handle");
                                };
                                let callee = provider.callee.clone();
                                drop_resource(&callee, &scheduler, held).await;
                                Ok(())
                            })
                        },
                    )?;
                }
                ComponentItem::ComponentFunc(ty) => {
                    let Export::Func(index, ref func_ty) = *export else {
                        bail!("{name} in {interface} is not a function in the provider");
                    };
                    if !same_func_type(&ty, func_ty, &same_resource) {
                        bail!("{name} in {interface} has a different type in the provider");
                    }
                    if ty.params().any(|(_, ty)| holds_bare_stream(&ty)) {
                        bail!(
                            "{name} in {interface} takes a stream that cannot say how it ended: \
                             links pass those in a tuple<stream<u8>, future<result<_, string>>>"
                        );
                    }
                    let error = ErrorResult::of(&ty);
                    if ty.async_() {
                        linker.func_new_concurrent(name, move |caller, _, params, results| {
                            Box::pin(call_with_resources(
                                caller, get, provider, index, error, params, results,
                            ))
                        })?;
                        continue;
                    }
                    let resources = ty.params().any(|(_, ty)| has_resources(&ty))
                        || ty.results().any(|ty| has_resources(&ty));
                    if resources || callee.queue.is_some() {
                        linker.func_new_async(name, move |store, _, params, results| {
                            Box::new(call_with_resources(
                                store, get, provider, index, error, params, results,
                            ))
                        })?;
                    } else {
                        // Nothing in these values belongs to a store, so they
                        // go straight through (without the copy of them that
                        // a queue takes).
                        linker.func_new_async(name, move |mut store, _, params, results| {
                            Box::new(async move {
                                let callee = get(store.data_mut()).providers[provider.0].callee.clone();
                                let mut live = callee.lock().await;
                                live.call(index, params, results, error).await
                            })
                        })?;
                    }
                }
                _ => bail!("{name} in {interface}: only functions and resources can be linked"),
            }
        }
        Ok(())
    }

    /// Define every function and resource of `component`'s import `name` in
    /// `linker`, for an import that nothing provides: each call fails with
    /// `why`, as one to a callee that is stopped does.
    pub fn link_nothing<T: Send + 'static>(
        &mut self,
        linker: &mut Linker<T>,
        component: &Component,
        name: &str,
        why: &str,
    ) -> Result<()> {
        let engine = linker.engine().clone();
        let component = component.component_type();
        let Some(ComponentItem::ComponentInstance(import)) =
            component.get_import(&engine, name).map(|import| import.ty)
        else {
            bail!("the component does not import an interface {name}");
        };
        let mut linker = linker.instance(name)?;
        for (name, item) in import.exports(&engine) {
            match item.ty {
                ComponentItem::Type(_) => {}
                ComponentItem::Resource(ty) => {
                    // Another interface can `use` it: the same type.
                    let stand_in = match self.nothing.iter().find(|(t, _)| *t == ty) {
                        Some(&(_, stand_in)) => stand_in,
                        None => {
                            let stand_in = self.next_type;
                            self.next_type += 1;
                            self.nothing.push((ty, stand_in));
                            stand_in
                        }
                    };
                    linker.resource(name, ResourceType::host_dynamic(stand_in), |_, _| {
                        bail!("dropped an unknown handle")
                    })?;
                }
                ComponentItem::ComponentFunc(ty) => {
                    let error = ErrorResult::of(&ty);
                    let why = String::from(why);
                    if ty.async_() {
                        linker.func_new_concurrent(name, move |_, _, _, results| {
                            let failed = fail(error, results, why.clone());
                            Box::pin(async move { failed })
                        })?;
                    } else {
                        linker.func_new(name, move |_, _, _, results| fail(error, results, why.clone()))?;
                    }
                }
                _ => bail!("{name}: only functions and resources can be linked"),
            }
        }
        Ok(())
    }
}

/// How a call reaches its caller's store.
trait Caller<T: 'static> {
    /// Whether it can make more calls while this one is under way.
    const CONCURRENT: bool;

    /// Do `f` with the store.
    fn with<R>(&mut self, f: impl FnOnce(StoreContextMut<'_, T>) -> R) -> R;
}

/// A call that has the store to itself until it returns.
impl<T: 'static> Caller<T> for StoreContextMut<'_, T> {
    const CONCURRENT: bool = false;

    fn with<R>(&mut self, f: impl FnOnce(StoreContextMut<'_, T>) -> R) -> R {
        f(self.as_context_mut())
    }
}

/// An async function's call: the caller's other tasks use the store too,
/// between these.
impl<T: 'static> Caller<T> for &Accessor<T> {
    const CONCURRENT: bool = true;

    fn with<R>(&mut self, f: impl FnOnce(StoreContextMut<'_, T>) -> R) -> R {
        Accessor::with(self, |mut access| f(access.as_context_mut()))
    }
}

/// Call the function at `index` in `provider` for `caller`, swapping the
/// caller's stand-in handles for the provider's resources on the way in and
/// the other way round on the way out.
async fn call_with_resources<T: 'static, U: Send + 'static, C: Caller<T>>(
    mut caller: C,
    get: fn(&mut T) -> &mut Links<U>,
    provider_id: ProviderId,
    index: usize,
    error: Option<ErrorResult>,
    params: &[Val],
    results: &mut [Val],
) -> Result<()> {
    // The caller's handles, as stand-ins (this needs the caller's store).
    let counts = caller.with(|mut store| get(store.data_mut()).counts.clone());
    let counted = match C::CONCURRENT
        .then(|| serve::Counted::new(&counts, params))
        .transpose()
    {
        Ok(counted) => counted,
        Err(message) => return fail(error, results, message),
    };
    let mut params = params.to_vec();
    let mut stand_ins = Vec::new();
    let (callee, scheduler, streams, passing) = caller.with(|mut store| {
        for_each_resource(&mut params, &mut |resource| {
            stand_ins.push(ResourceDynamic::try_from_resource_any(*resource, &mut store)?);
            Ok(())
        })?;
        let links = get(store.data_mut());
        let callee = links.providers[provider_id.0].callee.clone();
        let (scheduler, streams) = (links.scheduler.clone(), links.streams.clone());
        // (Dropped if the call fails: their writers find the reader gone.)
        let passing = stream::take_out(store, &mut params, &streams, Side::Caller);
        Result::<_>::Ok((callee, scheduler, streams, passing))
    })?;
    let passing = match passing {
        Ok(passing) => passing,
        Err(e) => {
            // The caller gave these up.
            let given = caller.with(|mut store| {
                get(store.data_mut()).providers[provider_id.0].give(&stand_ins, &mut params)
            })?;
            for given in given.iter().filter(|given| given.owned) {
                discard(&callee, &scheduler, given.resource, given.generation).await;
            }
            return fail(error, results, format!("{}", e.root_cause()));
        }
    };

    // Swap the stand-ins for the provider's resources, and call it.
    let returned = if let Some(queue) = &callee.queue {
        let given = caller
            .with(|mut store| get(store.data_mut()).providers[provider_id.0].give(&stand_ins, &mut params))?;
        let arguments = serve::Arguments {
            values: params,
            given,
            passing,
        };
        let call = queue.call(&scheduler, index, arguments, results.len(), counted);
        match call.await {
            Ok(returned) => returned,
            Err(message) => return fail(error, results, message),
        }
    } else {
        // Wait for the provider first: a caller that goes while it waits
        // must not have taken resources out of its handles yet (they would
        // leak).
        let mut live = callee.lock().await;
        let given = caller
            .with(|mut store| get(store.data_mut()).providers[provider_id.0].give(&stand_ins, &mut params))?;
        if given.iter().any(|given| given.generation != live.generation) || live.running.is_none() {
            // Those that are still in the provider go now, as the caller
            // gave them up.
            for given in given.iter().filter(|given| given.owned) {
                live.drop_resource(given.resource, given.generation).await;
            }
            return fail(error, results, live.gone());
        }
        let mut values = vec![Val::Bool(false); results.len()];
        let generation = live.generation;
        live.call(index, &params, &mut values, error).await?;
        let types = match &live.running {
            Some(running) if live.generation == generation => running.resources.clone(),
            // It failed, and so returned no resources.
            _ => Vec::new(),
        };
        Returned {
            values,
            generation,
            types,
            // (It has no function that passes any.)
            passing: Vec::new(),
        }
    };

    // Keep the resources the provider returned, and hand the caller
    // stand-ins.
    let Returned {
        mut values,
        generation,
        types,
        passing,
    } = returned;
    if let Err(e) = caller.with(|store| stream::give(store, &mut values, passing, &streams, Side::Caller)) {
        let mut resources = Vec::new();
        for_each_resource(&mut values, &mut |resource| {
            resources.push(*resource);
            Ok(())
        })?;
        for resource in resources {
            discard(&callee, &scheduler, resource, generation).await;
        }
        return fail(error, results, format!("{}", e.root_cause()));
    }
    caller.with(|mut store| {
        let mut stand_ins = Vec::new();
        let provider = &mut get(store.data_mut()).providers[provider_id.0];
        for_each_resource(&mut values, &mut |resource| {
            let number = types.iter().position(|&ty| ty == resource.ty());
            let Some(&(_, ty)) = provider.types.iter().find(|&&(n, _)| Some(n) == number) else {
                bail!("the provider returned a resource of a type the caller does not import");
            };
            let slot = provider.handles.insert(Held {
                resource: *resource,
                generation,
                stand_in: ty,
            })?;
            stand_ins.push(ResourceDynamic::new_own(slot, ty));
            Ok(())
        })?;
        let mut stand_ins = stand_ins.into_iter();
        for_each_resource(&mut values, &mut |resource| {
            let stand_in = stand_ins.next().expect("one handle per resource");
            *resource = stand_in.try_into_resource_any(&mut store)?;
            Ok(())
        })
    })?;
    for (result, value) in results.iter_mut().zip(values) {
        *result = value;
    }
    Ok(())
}

/// A resource of a callee's that a caller passes to it.
struct Given {
    resource: ResourceAny,
    /// Of the instance that made it.
    generation: u64,
    /// Whether it is given for good, or lent for the call.
    owned: bool,
}

/// What a call gave back.
struct Returned {
    values: Vec<Val>,
    /// The instance that ran it, and its resource types, by number.
    generation: u64,
    types: Vec<ResourceType>,
    /// The streams in `values`.
    passing: Vec<Passing>,
}

impl<U: Send> Provider<U> {
    /// Put the callee's resources in `params` for the `stand_ins` there, in
    /// order. The caller gives up the owned ones, whatever happens next.
    fn give(&mut self, stand_ins: &[ResourceDynamic], params: &mut [Val]) -> Result<Vec<Given>> {
        // Check every handle before taking any, so that a call that fails
        // here leaves them as they were.
        let mut given = Vec::with_capacity(stand_ins.len());
        for stand_in in stand_ins {
            if !self.types.iter().any(|&(_, n)| n == stand_in.ty()) {
                bail!("a handle from another link");
            }
            let held = self.handles.get(stand_in.rep());
            let Some(held) = held.filter(|held| held.stand_in == stand_in.ty()) else {
                bail!("an unknown handle");
            };
            given.push(Given {
                resource: held.resource,
                generation: held.generation,
                owned: stand_in.owned(),
            });
        }
        for stand_in in stand_ins.iter().filter(|stand_in| stand_in.owned()) {
            self.handles.take(stand_in.rep());
        }
        let mut resources = given.iter();
        for_each_resource(params, &mut |resource| {
            *resource = resources.next().expect("one resource per handle").resource;
            Ok(())
        })?;
        Ok(given)
    }
}

/// Whether the caller's function type `a` is the provider's `b`: the same
/// shape of parameters and results, and the same resources, owned or
/// borrowed in the same places. `same_resource` says whether a resource in
/// the caller's type is one in the provider's. (A handle is checked again
/// per value, against the resource it stands in for.)
fn same_func_type(a: &ComponentFunc, b: &ComponentFunc, same_resource: &Same<'_>) -> bool {
    a.async_() == b.async_()
        && a.params().len() == b.params().len()
        && a.results().len() == b.results().len()
        && a.params()
            .zip(b.params())
            .all(|((_, a), (_, b))| same_type(&a, &b, same_resource))
        && a.results()
            .zip(b.results())
            .all(|(a, b)| same_type(&a, &b, same_resource))
}

/// Whether a resource type of the caller's is one of the provider's.
type Same<'a> = dyn Fn(&ResourceType, &ResourceType) -> bool + 'a;

/// Whether `a` and `b` are the same type (see [`same_func_type`]).
fn same_type(a: &Type, b: &Type, same_resource: &Same<'_>) -> bool {
    let same = |a: Option<Type>, b: Option<Type>| match (a, b) {
        (Some(a), Some(b)) => same_type(&a, &b, same_resource),
        (None, None) => true,
        _ => false,
    };
    match (a, b) {
        (Type::List(a), Type::List(b)) => same_type(&a.ty(), &b.ty(), same_resource),
        (Type::FixedLengthList(a), Type::FixedLengthList(b)) => {
            a.len() == b.len() && same_type(&a.ty(), &b.ty(), same_resource)
        }
        (Type::Map(a), Type::Map(b)) => {
            same_type(&a.key(), &b.key(), same_resource) && same_type(&a.value(), &b.value(), same_resource)
        }
        (Type::Record(a), Type::Record(b)) => {
            a.fields().len() == b.fields().len()
                && a.fields()
                    .zip(b.fields())
                    .all(|(a, b)| a.name == b.name && same_type(&a.ty, &b.ty, same_resource))
        }
        (Type::Tuple(a), Type::Tuple(b)) => {
            a.types().len() == b.types().len()
                && a.types()
                    .zip(b.types())
                    .all(|(a, b)| same_type(&a, &b, same_resource))
        }
        (Type::Variant(a), Type::Variant(b)) => {
            a.cases().len() == b.cases().len()
                && a.cases()
                    .zip(b.cases())
                    .all(|(a, b)| a.name == b.name && same(a.ty, b.ty))
        }
        (Type::Enum(a), Type::Enum(b)) => a.names().eq(b.names()),
        (Type::Flags(a), Type::Flags(b)) => a.names().eq(b.names()),
        (Type::Option(a), Type::Option(b)) => same_type(&a.ty(), &b.ty(), same_resource),
        (Type::Result(a), Type::Result(b)) => same(a.ok(), b.ok()) && same(a.err(), b.err()),
        (Type::Own(a), Type::Own(b)) | (Type::Borrow(a), Type::Borrow(b)) => same_resource(a, b),
        // (Those that links cannot pass are refused when called, and so are
        // error contexts.)
        (Type::Future(a), Type::Future(b)) => same(a.ty(), b.ty()),
        (Type::Stream(a), Type::Stream(b)) => same(a.ty(), b.ty()),
        (Type::ErrorContext, Type::ErrorContext) => true,
        (Type::Bool, Type::Bool)
        | (Type::S8, Type::S8)
        | (Type::U8, Type::U8)
        | (Type::S16, Type::S16)
        | (Type::U16, Type::U16)
        | (Type::S32, Type::S32)
        | (Type::U32, Type::U32)
        | (Type::S64, Type::S64)
        | (Type::U64, Type::U64)
        | (Type::Float32, Type::Float32)
        | (Type::Float64, Type::Float64)
        | (Type::Char, Type::Char)
        | (Type::String, Type::String) => true,
        _ => false,
    }
}

/// Whether values of type `ty` can hold resources, or other values tied to a
/// store.
fn has_resources(ty: &Type) -> bool {
    holds(ty, false)
}

/// Whether a function that `component` imports or exports, in an interface,
/// passes streams or futures.
fn passes_streams(component: &Component) -> bool {
    let engine = component.engine();
    let ty = component.component_type();
    ty.imports(engine).chain(ty.exports(engine)).any(|(_, item)| {
        let ComponentItem::ComponentInstance(interface) = item.ty else {
            return false;
        };
        interface.exports(engine).any(|(_, item)| match item.ty {
            ComponentItem::ComponentFunc(ty) => {
                ty.params().any(|(_, ty)| holds(&ty, true)) || ty.results().any(|ty| holds(&ty, true))
            }
            _ => false,
        })
    })
}

/// Whether values of type `ty` can hold a stream that is not in a tuple with
/// a future only (see [`for_each_handle`]).
fn holds_bare_stream(ty: &Type) -> bool {
    match ty {
        Type::Stream(_) => true,
        Type::Tuple(tuple) => {
            let mut types = tuple.types();
            let pair = matches!(
                (types.next(), types.next(), types.next()),
                (Some(Type::Stream(_)), Some(Type::Future(_)), None)
            );
            !pair && tuple.types().any(|ty| holds_bare_stream(&ty))
        }
        Type::List(list) => holds_bare_stream(&list.ty()),
        Type::FixedLengthList(list) => holds_bare_stream(&list.ty()),
        Type::Map(map) => holds_bare_stream(&map.key()) || holds_bare_stream(&map.value()),
        Type::Record(record) => record.fields().any(|field| holds_bare_stream(&field.ty)),
        Type::Variant(variant) => variant
            .cases()
            .any(|case| case.ty.is_some_and(|ty| holds_bare_stream(&ty))),
        Type::Option(option) => holds_bare_stream(&option.ty()),
        Type::Result(result) => [result.ok(), result.err()]
            .iter()
            .flatten()
            .any(holds_bare_stream),
        _ => false,
    }
}

/// Whether values of type `ty` can hold values tied to a store, or if
/// `streams`, streams or futures.
fn holds(ty: &Type, streams: bool) -> bool {
    match ty {
        Type::Own(_) | Type::Borrow(_) | Type::ErrorContext => !streams,
        Type::Future(_) | Type::Stream(_) => true,
        Type::List(list) => holds(&list.ty(), streams),
        Type::FixedLengthList(list) => holds(&list.ty(), streams),
        Type::Map(map) => holds(&map.key(), streams) || holds(&map.value(), streams),
        Type::Record(record) => record.fields().any(|field| holds(&field.ty, streams)),
        Type::Tuple(tuple) => tuple.types().any(|ty| holds(&ty, streams)),
        Type::Variant(variant) => variant
            .cases()
            .any(|case| case.ty.is_some_and(|ty| holds(&ty, streams))),
        Type::Option(option) => holds(&option.ty(), streams),
        Type::Result(result) => {
            result.ok().is_some_and(|ty| holds(&ty, streams))
                || result.err().is_some_and(|ty| holds(&ty, streams))
        }
        Type::Bool
        | Type::S8
        | Type::U8
        | Type::S16
        | Type::U16
        | Type::S32
        | Type::U32
        | Type::S64
        | Type::U64
        | Type::Float32
        | Type::Float64
        | Type::Char
        | Type::String
        | Type::Enum(_)
        | Type::Flags(_) => false,
    }
}

/// About how many bytes `values` take.
fn size(values: &[Val]) -> usize {
    let one = |value: &Val| size(core::slice::from_ref(value));
    let held = values.iter().map(|value| match value {
        Val::String(text) => text.len(),
        Val::PackedList(list) => {
            let item = match list.iter().next() {
                Some(Val::U8(_) | Val::S8(_)) => 1,
                Some(Val::U16(_) | Val::S16(_)) => 2,
                Some(Val::U32(_) | Val::S32(_) | Val::Float32(_)) => 4,
                _ => 8,
            };
            item * list.len()
        }
        Val::List(values) | Val::Tuple(values) | Val::FixedLengthList(values) => size(values),
        Val::Map(entries) => entries.iter().map(|(key, value)| one(key) + one(value)).sum(),
        Val::Record(fields) => fields.iter().map(|(name, value)| name.len() + one(value)).sum(),
        Val::Variant(name, value) => name.len() + value.as_deref().map_or(0, one),
        Val::Option(value) | Val::Result(Ok(value) | Err(value)) => value.as_deref().map_or(0, one),
        Val::Enum(name) => name.len(),
        Val::Flags(names) => names.iter().map(|name| size_of::<String>() + name.len()).sum(),
        _ => 0,
    });
    size_of_val(values) + held.sum::<usize>()
}

/// Call `f` on every resource in `values`, depth first, in order.
fn for_each_resource(values: &mut [Val], f: &mut dyn FnMut(&mut ResourceAny) -> Result<()>) -> Result<()> {
    for_each_handle(values, &mut |value, _| match value {
        Val::Resource(resource) => f(resource),
        Val::ErrorContext(_) => bail!("kernel links cannot pass error contexts yet"),
        // (See `stream.rs`.)
        _ => Ok(()),
    })
}

/// Call `f` on every value in `values` that is tied to a store, depth first,
/// in order, saying whether it is a stream in a tuple with a future only.
fn for_each_handle(values: &mut [Val], f: &mut dyn FnMut(&mut Val, bool) -> Result<()>) -> Result<()> {
    for value in values {
        match value {
            Val::Resource(_) | Val::Future(_) | Val::Stream(_) | Val::ErrorContext(_) => f(value, false)?,
            Val::Tuple(pair) if matches!(pair[..], [Val::Stream(_), Val::Future(_)]) => {
                f(&mut pair[0], true)?;
                f(&mut pair[1], false)?;
            }
            Val::List(values) | Val::Tuple(values) | Val::FixedLengthList(values) => {
                for_each_handle(values, f)?;
            }
            Val::Map(entries) => {
                for (key, value) in entries {
                    for_each_handle(core::slice::from_mut(key), f)?;
                    for_each_handle(core::slice::from_mut(value), f)?;
                }
            }
            Val::Record(fields) => {
                for (_, value) in fields {
                    for_each_handle(core::slice::from_mut(value), f)?;
                }
            }
            Val::Variant(_, Some(value))
            | Val::Option(Some(value))
            | Val::Result(Ok(Some(value)) | Err(Some(value))) => {
                for_each_handle(core::slice::from_mut(&mut **value), f)?;
            }
            Val::Bool(_)
            | Val::S8(_)
            | Val::U8(_)
            | Val::S16(_)
            | Val::U16(_)
            | Val::S32(_)
            | Val::U32(_)
            | Val::S64(_)
            | Val::U64(_)
            | Val::Float32(_)
            | Val::Float64(_)
            | Val::Char(_)
            | Val::String(_)
            | Val::PackedList(_)
            | Val::Variant(_, None)
            | Val::Enum(_)
            | Val::Option(None)
            | Val::Result(Ok(None) | Err(None))
            | Val::Flags(_) => {}
        }
    }
    Ok(())
}

/// A provider's resources held for a caller, numbered by slot.
#[derive(Default)]
struct Handles {
    slots: Vec<Option<Held>>,
    free: Vec<u32>,
}

#[derive(Clone, Copy)]
struct Held {
    resource: ResourceAny,
    /// Of the instance it is in (see [`Live::generation`]).
    generation: u64,
    /// The number of the host resource type of its stand-in.
    stand_in: u32,
}

impl Handles {
    fn insert(&mut self, held: Held) -> Result<u32> {
        if let Some(slot) = self.free.pop() {
            self.slots[slot as usize] = Some(held);
            return Ok(slot);
        }
        if self.slots.len() >= MAX_HANDLES {
            return Err(format_err!("too many handles (at most {MAX_HANDLES})"));
        }
        self.slots.push(Some(held));
        Ok(u32::try_from(self.slots.len() - 1)?)
    }

    fn get(&self, slot: u32) -> Option<Held> {
        *self.slots.get(slot as usize)?
    }

    fn take(&mut self, slot: u32) -> Option<Held> {
        let held = self.slots.get_mut(slot as usize)?.take()?;
        self.free.push(slot);
        Some(held)
    }

    fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    /// Take every resource out.
    fn drain(&mut self) -> impl Iterator<Item = Held> + '_ {
        self.free.clear();
        self.slots.drain(..).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_take_what_they_hold() {
        let text = Val::String("a".repeat(1000));
        let value = size_of::<Val>();
        assert_eq!(size(core::slice::from_ref(&text)), value + 1000);
        let nested = Val::Record(vec![(
            "field".into(),
            Val::List(vec![text, Val::Option(Some(Box::new(Val::U8(1))))]),
        )]);
        assert_eq!(size(&[nested]), 5 * value + 5 + 1000);
    }
}
