//! Kernel links: wiring one component instance's imports to another
//! instance's exports, with each instance in a store of its own.
//!
//! Squire links components in two ways:
//!
//! - A **fused link** composes the caller and the callee into one component
//!   ahead of time (the compiler component's `compose`). Wasmtime then
//!   compiles each call between them into a direct adapter: no kernel code
//!   runs, but the two share one store, so a trap in either ends both.
//! - A **kernel link**, this crate, keeps them apart: each has its own store,
//!   memory limit and instance state, and the kernel forwards every call.
//!   That costs more per call, and buys the planning doc's crash decision:
//!   the two survive each other's traps.
//!
//! A [`Callee`] is an instance that serves calls through kernel links. Many
//! callers can link to the same one (init's composition graph shares one
//! `pong` between its callers). Each caller has its own [`Links`], holding
//! the callees it is linked to and the resources it holds in each.
//!
//! Calls are async: each caller runs in a task of the kernel's scheduler
//! (`squire-sched`). A callee whose functions are not async runs one call at
//! a time. A call to one that is busy, say with another caller's call that
//! was preempted halfway, waits its turn instead of failing; other tasks run
//! meanwhile. A callee that exports an async function serves many calls at
//! once (see `serve.rs`): each starts right away, and goes on as the others
//! wait. The tasks that an instance started in a call that is over go on between
//! calls, and so does its `run`, if it has one that goes on in the background
//! ([`Callee::run_in_background`]). Callers can only link to instances started
//! before them, so calls cannot go round in a cycle and wait for each other
//! forever.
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
//! instance of the same component takes its place, and when; calls after that
//! reach the fresh instance, and those before it fail the same way as the call
//! that trapped. A `run` in the background is called again there. Resources
//! the caller held in the instance that trapped are gone with it: using one
//! fails the call, and dropping one does nothing.
//!
//! A link is to a callee's place, which can be empty from the start
//! ([`Callee::empty`]): the machine lacks the device it drives, say. Calls
//! then fail as they do after a trap. An import that no callee provides at
//! all is linked to nothing ([`Links::link_nothing`]), which fails the same
//! way. A caller that is to run without either asks before it calls.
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
//! A resource can also be of a third instance, which the callee and the caller
//! are both linked to: a call can give the callee one, or the caller, in its
//! results (see `passed.rs`).
//!
//! The kernel's shared buffers (`squire:shared/memory`) are no callee's: each
//! side has a handle of its own to the same memory (see `shared.rs`).
//!
//! Types are checked when linking: every function the caller imports must
//! have the same type in the callee, down to whether each resource is owned
//! or borrowed. Values are checked again when they cross: Wasmtime checks
//! them against the callee's function type, and a stand-in handle only maps
//! back to the callee's resource of the same type. A caller that imports
//! something the callee does not export fails to link.
//!
//! Several callees can serve one import ([`Links::link_shared`]): the caller
//! then has one resource type for the resources of all of them, and a call
//! of a method goes to the callee that its `self` is in. To choose a callee
//! for a function that has no `self`, the caller imports the interface with
//! each callee as a value ([`Links::link_every`]).

#![no_std]

extern crate alloc;

mod background;
mod passed;
mod serve;
mod shared;
mod stream;

pub use serve::{MAX_ARGUMENT_BYTES, MAX_CALLS, MAX_RESULT_BYTES};
pub use shared::{MAX_SHARED_BUFFERS, MEMORY, SharedBuffer, SharedBuffers};
pub use stream::MAX_STREAMS;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use background::{Background, Run};
use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::Waker;
use passed::{Origins, Passed};
use shared::Loan;
use squire_sched::{Handle, MutexGuard, OwnedMutexGuard};
use stream::{Passing, Side, Streams};
use wasmtime::component::types::{ComponentFunc, ComponentItem, Type};
use wasmtime::component::{
    Accessor, Component, ComponentExportIndex, Instance, Linker, LinkerInstance, ResourceAny,
    ResourceDynamic, ResourceType, Val,
};
use wasmtime::{AsContextMut, Error, Result, Store, StoreContextMut, bail, format_err};

/// The most resources a caller may hold through its links at a time. Each
/// takes a slot in the kernel's heap, so a caller that made resources in a
/// loop would otherwise grow it without bound.
pub const MAX_HANDLES: usize = 1 << 16;

/// An instance that serves calls through kernel links, in a store of its
/// own, or the instances that take its place when it traps. Shared (through
/// [`Arc`]) by every caller linked to it, and by whoever started it.
pub struct Callee<U: Send + 'static> {
    live: Arc<squire_sched::Mutex<Live<U>>>,
    stopped: Arc<spin::Mutex<Stopped>>,
    /// What it is asked to do, and what runs its tasks between calls.
    queue: Arc<serve::Queue<U>>,
    /// Whether it exports async functions, or streams can go through its
    /// links: then it serves many calls at once, from `queue`. Otherwise,
    /// each call locks `live`.
    serves: bool,
    /// What it exports, by interface: functions and resources by name.
    /// The same for every instance of the component.
    exports: Vec<(String, Vec<(String, Export)>)>,
    /// Its resource types, by number, as its component's types name them (in
    /// its functions' types).
    resource_types: Vec<ResourceType>,
    /// Which of them it does not make, by number: it imports those, and passes
    /// them on.
    origins: Vec<Option<Origins<U>>>,
    /// What [`SharedBuffer`] is among its component's types, if it uses it.
    shared_buffer: Option<ResourceType>,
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
    /// The kernel's [`SharedBuffer`], which an interface uses.
    SharedBuffer,
}

/// What a [`Supervisor`] restarts a callee with: a fresh store, and an
/// instance in it of the component it was instantiated from; or if that
/// failed, when to try again.
pub type Restarted<'a, U> =
    Pin<Box<dyn Future<Output = Result<(Store<U>, Instance, Component), Next>> + Send + 'a>>;

/// When a fresh instance takes the place of one that trapped.
pub enum Next {
    Now,
    /// This many nanoseconds from now, by this scheduler's clock. Until then,
    /// calls to it fail.
    After(Handle, u64),
    /// It stays stopped.
    Never,
}

/// Decides what happens when a callee traps (see [`Live::trapped`]).
pub trait Supervisor<U>: Send {
    /// The instance trapped with `error`, and is gone: its store is
    /// dropped, with whatever it held. Reporting that is up to the supervisor
    /// too.
    fn trapped(&mut self, error: &Error) -> Next;

    /// The time has come: make a fresh store and instance, with the
    /// [`Component`] it is an instance of. That has to be the same
    /// WebAssembly component, but it may be compiled again (to faster
    /// code, say): exports are found by name.
    fn restart(&mut self) -> Restarted<'_, U>;

    /// Its `run` in the background (see [`Callee::run_in_background`]) is
    /// over for good: it returned `end`, or it trapped and stays stopped.
    fn ran(&mut self, end: Result<(), String>);
}

/// The instance behind a [`Callee`], locked for one call at a time: the
/// running one, or why there is none.
pub struct Live<U: Send + 'static> {
    name: String,
    running: Option<Running<U>>,
    stopped: Arc<spin::Mutex<Stopped>>,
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
    /// What it is asked to do (see [`Callee`]).
    queue: Weak<serve::Queue<U>>,
    /// Its `run` in the background, until that is over for good.
    background: Option<Background<U>>,
    /// When a fresh instance takes the place of the one that trapped, if one
    /// does later: by the scheduler's clock.
    starts_at: Option<u64>,
}

/// Whether nothing runs in a callee, for whoever asks while it is locked: on
/// another core, a call to it may be about to fail.
struct Stopped {
    /// Why nothing runs in it, if nothing does.
    why: Option<String>,
    /// How many [`Restarting`] there are: a fresh instance may run next.
    restarting: usize,
}

/// While it lives, a callee counts as restarting: its supervisor decides about
/// a fresh instance, or one waits for its time.
struct Restarting(Arc<spin::Mutex<Stopped>>);

impl Restarting {
    fn new(stopped: &Arc<spin::Mutex<Stopped>>) -> Self {
        stopped.lock().restarting += 1;
        Restarting(stopped.clone())
    }
}

impl Drop for Restarting {
    fn drop(&mut self) {
        self.0.lock().restarting -= 1;
    }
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
    /// The shared buffers that it has handles to.
    buffers: SharedBuffers,
    /// Its `run` in the background.
    run: Run,
}

impl<U: Send + 'static> Drop for Callee<U> {
    /// It ends, with the calls it is serving: their callers are gone, for
    /// they held it.
    fn drop(&mut self) {
        self.queue.close(self.cleanups.as_ref());
    }
}

impl<U: Send + 'static> Callee<U> {
    /// `instance` of `component`, which lives in `store`, as a callee
    /// called `name`. When it traps, `supervisor` decides what happens;
    /// without one, it stays stopped. If it is linked to callees of its own,
    /// or uses shared buffers, `links` finds its links in its store's data.
    pub fn new(
        name: &str,
        mut store: Store<U>,
        instance: Instance,
        component: &Component,
        supervisor: Option<Box<dyn Supervisor<U>>>,
        links: Option<GetLinks<U>>,
    ) -> Arc<Self> {
        let held = links.map(|links| &*links(store.data_mut()));
        let cleanups = held.map(|links| links.cleanups.clone());
        let origins = |ty| held.and_then(|links| links.origins(ty));
        let stopped = format!("{name} lacks its component's exports");
        let callee = Callee::with(name, component, supervisor, links, cleanups, origins, stopped);
        let mut live = callee.live.try_lock().expect("nobody else has it yet");
        live.start(store, instance);
        drop(live);
        callee
    }

    /// The place of an instance of `component` called `name`, with nothing
    /// in it, for the reason `why`. Callers can link to it as to a running
    /// one, with the same type checks, and every call fails with `why`, like
    /// a call to an instance that trapped.
    pub fn empty(name: &str, component: &Component, why: String) -> Arc<Self> {
        // It is linked to nothing, so nothing says where what it would pass on
        // is from.
        let engine = component.engine();
        let imports = component.component_type();
        let imported: Vec<ResourceType> = imports
            .imports(engine)
            .filter_map(|(_, import)| match import.ty {
                ComponentItem::ComponentInstance(interface) => Some(interface),
                _ => None,
            })
            .flat_map(|interface| {
                let items = interface.exports(engine).map(|(_, item)| item.ty);
                items.collect::<Vec<_>>()
            })
            .filter_map(|item| match item {
                ComponentItem::Resource(ty) => Some(ty),
                _ => None,
            })
            .collect();
        let origins = |ty| imported.contains(&ty).then(Vec::new);
        Callee::with(name, component, None, None, None, origins, why)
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
        origins: impl Fn(ResourceType) -> Option<Origins<U>>,
        stopped: String,
    ) -> Arc<Self> {
        let engine = component.engine();
        let shared_buffer = SharedBuffer::ty_in(component);
        let mut exports: Vec<(String, Vec<(String, Export)>)> = Vec::new();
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
                    ComponentItem::Resource(ty) if Some(ty) == shared_buffer => {
                        items.push((name.into(), Export::SharedBuffer));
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
        let stopped = Arc::new(spin::Mutex::new(Stopped {
            why: Some(stopped),
            restarting: 0,
        }));
        let live = |queue| {
            let live = Live {
                name: name.into(),
                running: None,
                stopped: stopped.clone(),
                generation: 0,
                supervisor,
                funcs,
                resource_exports,
                paths,
                links,
                queue,
                background: None,
                starts_at: None,
            };
            Arc::new(squire_sched::Mutex::new(live))
        };
        let queue = serve::Queue::new(live);
        Arc::new(Callee {
            live: queue.live(),
            queue,
            stopped,
            serves,
            exports,
            origins: resource_types.iter().map(|&ty| origins(ty)).collect(),
            resource_types,
            shared_buffer,
            cleanups,
        })
    }

    /// Why nothing runs in it, if nothing does: it is [`Callee::empty`], or
    /// it trapped and stays stopped. One that its supervisor may restart runs.
    pub fn stopped(&self) -> Option<String> {
        let stopped = self.stopped.lock();
        if stopped.restarting > 0 {
            return None;
        }
        stopped.why.clone()
    }

    /// What it exports as `name` in the interface `interface` (a full name).
    fn export(&self, interface: &str, name: &str) -> Result<&Export> {
        let Some((_, exports)) = self.exports.iter().find(|(name, _)| name == interface) else {
            bail!("the provider does not export {interface}");
        };
        let Some((_, export)) = exports.iter().find(|(n, _)| n == name) else {
            bail!("the provider does not export {name} in {interface}");
        };
        Ok(export)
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
    /// those it is serving may wait for them. (Streams that are open and
    /// tasks that go on between calls do not hold it up.)
    pub async fn lock(&self) -> MutexGuard<'_, Live<U>> {
        let _waiting = self.queue.wait_for_lock();
        self.live.lock().await
    }

    /// Like [`Callee::lock`], with a guard that can move into a task of its
    /// own.
    pub fn lock_owned(&self) -> impl Future<Output = OwnedMutexGuard<Live<U>>> + Send + use<U> {
        let queue = self.queue.clone();
        let lock = self.live.lock_owned();
        async move {
            let _waiting = queue.wait_for_lock();
            lock.await
        }
    }

    /// Call its `run` export with `args`, in the background: it goes on beside
    /// the calls that it serves, and keeps the callee until it is over. If the
    /// instance traps, the one that takes its place has it called again. How it
    /// ends, its supervisor hears, once what this returns is dropped: the
    /// callee, still locked. An error if it is not an app, is stopped, or runs
    /// in the background already.
    pub async fn run_in_background(
        self: &Arc<Self>,
        scheduler: &Handle,
        args: Vec<String>,
    ) -> Result<MutexGuard<'_, Live<U>>, String> {
        let mut live = self.lock().await;
        let name = live.name.clone();
        if live.runs_in_background() {
            return Err(format!("{name} runs in the background already"));
        }
        let Some(running) = &mut live.running else {
            return Err(format!("{name} is stopped: {}", live.stopped()));
        };
        running.run = Run::start(&mut running.store, &running.instance, args.clone())
            .map_err(|e| format!("{name} is not an app: {}", e.root_cause()))?;
        live.background = Some(Background {
            args,
            scheduler: scheduler.clone(),
            _callee: self.clone(),
        });
        self.queue.start_session(scheduler);
        Ok(live)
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
    /// `instance`, in `store`, runs from now on, with its `run` if that goes on
    /// in the background, unless it lacks some export: whether it does.
    fn start(&mut self, mut store: Store<U>, instance: Instance) -> bool {
        let resources = self
            .resource_exports
            .iter()
            .map(|index| instance.get_resource(&mut store, index))
            .collect::<Option<Vec<_>>>();
        let Some(resources) = resources else {
            return false;
        };
        let run = match &self.background {
            Some(background) => match Run::start(&mut store, &instance, background.args.clone()) {
                Ok(run) => run,
                Err(_) => return false,
            },
            None => Run::default(),
        };
        let (streams, buffers) = match self.links {
            Some(links) => {
                let links = links(store.data_mut());
                let (queue, scheduler) = (self.queue.clone(), links.scheduler.clone());
                let start_session = move || {
                    if let Some(queue) = queue.upgrade() {
                        queue.start_session(&scheduler);
                    }
                };
                links.streams.on_open(Arc::new(start_session));
                (links.streams.clone(), links.buffers.clone())
            }
            // Only calls to it open any, which a session serves.
            None => Default::default(),
        };
        self.running = Some(Running {
            store,
            instance,
            resources,
            streams,
            buffers,
            run,
        });
        self.stopped.lock().why = None;
        if let (Some(background), Some(queue)) = (&self.background, self.queue.upgrade()) {
            queue.start_session(&background.scheduler);
        }
        true
    }

    /// Whether its `run` goes on in the background.
    pub fn runs_in_background(&self) -> bool {
        self.background.is_some()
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

    /// When it starts again, by its scheduler's clock, if it is stopped until
    /// then.
    pub fn starts_at(&self) -> Option<u64> {
        self.starts_at
    }

    /// Why it is stopped (empty unless [`Live::running`] is `None`).
    pub fn stopped(&self) -> String {
        self.stopped.lock().why.clone().unwrap_or_default()
    }

    /// How many of its instances trapped so far.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Its instance trapped with `error` (in a call to it, or in a call
    /// made with [`Live::running`]): drop it, and have the supervisor
    /// decide whether a fresh one takes its place, and when. Returns a
    /// message for whoever called it.
    pub async fn trapped(&mut self, error: Error) -> String {
        let message = format!("{} trapped: {}", self.name, error.root_cause());
        let _restarting = Restarting::new(&self.stopped);
        self.stopped.lock().why = Some(message.clone());
        // The store goes first, and with it what it held (such as a
        // device), so that a fresh instance can have it.
        let mut end = None;
        if let Some(running) = self.running.take() {
            running.streams.fail(&message);
            // It may have returned before the trap, with nobody told yet.
            end = running.run.ended(Waker::noop());
        }
        if let Some(end) = end {
            self.background_ended(end);
        }
        self.generation += 1;
        let next = match &mut self.supervisor {
            Some(supervisor) => supervisor.trapped(&error),
            None => Next::Never,
        };
        if !self.restart(next).await {
            self.background_ended(Err(format!("trapped: {}", error.root_cause())));
        }
        message
    }

    /// Have a fresh instance take the place of the one that is gone, when
    /// `next` says: whether one will.
    async fn restart(&mut self, mut next: Next) -> bool {
        loop {
            match next {
                Next::Never => return false,
                Next::After(scheduler, wait_ns) => {
                    self.restart_later(&scheduler, wait_ns);
                    return true;
                }
                Next::Now => {}
            }
            let supervisor = self.supervisor.as_mut().expect("it said when");
            match supervisor.restart().await {
                Ok((store, instance, component)) => return self.take_place(store, instance, &component),
                Err(later) => next = later,
            }
        }
    }

    /// [`Live::restart`] in `wait_ns`, unless nobody holds the callee then.
    fn restart_later(&mut self, scheduler: &Handle, wait_ns: u64) {
        let queue = self.queue.clone();
        let starts_at = scheduler.now_ns().saturating_add(wait_ns);
        let sleep = scheduler.sleep_until(starts_at);
        self.starts_at = Some(starts_at);
        let restarting = Restarting::new(&self.stopped);
        scheduler.spawn(async move {
            let _restarting = restarting;
            sleep.await;
            let Some(queue) = queue.upgrade().filter(|queue| !queue.closed()) else {
                return;
            };
            let live = queue.live();
            let mut live = live.lock().await;
            live.starts_at = None;
            if !live.restart(Next::Now).await {
                let stopped = live.stopped();
                live.background_ended(Err(stopped));
            }
        });
    }

    /// `instance` of `component`, in `store`, takes the place of the one that
    /// is gone: whether it can.
    fn take_place(&mut self, store: Store<U>, instance: Instance, component: &Component) -> bool {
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
            let why = format!("{}, and its fresh instance lacks its exports", self.stopped());
            self.stopped.lock().why = Some(why);
        }
        started
    }

    /// Its `run` in the background, if it has one, is over for good.
    fn background_ended(&mut self, end: background::End) {
        // (This may let go of the callee.)
        if self.background.take().is_some()
            && let Some(supervisor) = &mut self.supervisor
        {
            supervisor.ran(end);
        }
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
            None => self.stopped(),
        }
    }

    /// Give what is `passing` and `passed` to its instance, for the call with
    /// `params`.
    fn pass(
        &mut self,
        params: &mut [Val],
        passing: Vec<Passing>,
        passed: Vec<Passed<U>>,
    ) -> Result<Vec<Loan>> {
        let Some(running) = &mut self.running else {
            return Ok(Vec::new());
        };
        let store = running.store.as_context_mut();
        passed::give_callee(store, self.links, &running.resources, params, passed)?;
        let store = running.store.as_context_mut();
        let (streams, buffers) = (&running.streams, &running.buffers);
        stream::give(store, params, passing, streams, buffers, Side::Callee)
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
            return fail(error, results, self.stopped());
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
    /// What the caller holds handles to. A stand-in handle's representation
    /// is its index here.
    handles: Handles,
    /// The next host resource type number to stand in for a callee's
    /// resource type in the caller.
    next_type: u32,
    /// The caller's resource types so far.
    stand_ins: Vec<StandIn>,
    /// What its calls of async functions take. (There is one other at most.)
    counts: Arc<serve::Counts>,
    /// The streams that they hold an end of in the caller's store, and those
    /// that calls to the caller itself opened there, if it is a callee too.
    streams: Streams,
    /// The shared buffers that the caller has handles to.
    buffers: SharedBuffers,
    /// What [`SharedBuffer`] is among the caller's types, if it uses it.
    shared_buffer: Option<ResourceType>,
    /// Where dropping the caller's leftover resources runs (see `Drop`).
    scheduler: Handle,
    cleanups: Cleanups,
}

/// What stands in for a resource type that a caller imports.
struct StandIn {
    /// The caller's type.
    ty: ResourceType,
    /// The number of the host resource type standing in for it.
    number: u32,
    /// The callees whose resources can be of the type.
    providers: Vec<ProviderId>,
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

/// Which callee a call of an imported function goes to, and the function's
/// number there.
#[derive(Clone)]
enum Route {
    /// Always this one.
    One(ProviderId, usize),
    /// The one of these that `self`, the first parameter, is in.
    OfSelf(Arc<[(ProviderId, usize)]>),
    /// The one of these that `self` is a value for (see
    /// [`Links::link_every`]). The callee's function has no such parameter.
    OfValue(Arc<[(ProviderId, usize)]>),
}

/// A callee, as one caller sees it.
struct Provider<U: Send + 'static> {
    callee: Arc<Callee<U>>,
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
        let left = self.handles.drain().collect();
        self.drop_all(left);
    }
}

/// Drop a resource that a caller `held` in `callee`. Nothing to do if its
/// instance is gone.
async fn drop_resource<U: Send + 'static>(callee: &Arc<Callee<U>>, scheduler: &Handle, held: Held) {
    // (There is nothing in the callee for a value that stands for it.)
    if let Some((resource, generation)) = held.resource {
        discard(callee, scheduler, resource, generation).await;
    }
}

/// Drop `resource`, of the instance `generation` of `callee`.
async fn discard<U: Send + 'static>(
    callee: &Arc<Callee<U>>,
    scheduler: &Handle,
    resource: ResourceAny,
    generation: u64,
) {
    if callee.serves {
        callee.queue.drop_resource(scheduler, resource, generation).await;
    } else {
        callee.lock().await.drop_resource(resource, generation).await;
    }
}

/// Drop `resources`, each of an instance of `callee` with its generation, in a
/// task of its own, counted in `cleanups`.
fn discard_later<U: Send + 'static>(
    callee: &Arc<Callee<U>>,
    scheduler: &Handle,
    cleanups: &Cleanups,
    resources: Vec<(ResourceAny, u64)>,
) {
    let (callee, cleanup) = (callee.clone(), Cleanup::new(cleanups));
    let on = scheduler.clone();
    scheduler.spawn(async move {
        for (resource, generation) in resources {
            discard(&callee, &on, resource, generation).await;
        }
        drop(callee);
        drop(cleanup);
    });
}

impl<U: Send + 'static> Links<U> {
    /// No links yet. Dropping resources left over when the caller goes runs
    /// on `scheduler`, counted in `cleanups`.
    pub fn new(scheduler: Handle, cleanups: Cleanups) -> Self {
        Links {
            providers: Vec::new(),
            handles: Handles::default(),
            next_type: 0,
            stand_ins: Vec::new(),
            counts: Arc::default(),
            streams: Streams::default(),
            buffers: SharedBuffers::default(),
            shared_buffer: None,
            scheduler,
            cleanups,
        }
    }

    /// The shared buffers that the store has handles to, for the kernel's
    /// [`MEMORY`].
    pub fn shared_buffers(&self) -> &SharedBuffers {
        &self.buffers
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
        self.handles.iter().filter(|held| held.provider == id).count()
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
        self.link_shared(linker, component, name, &[provider], get)
    }

    /// [`Links::link`], to all of `providers` at once: the caller's resources
    /// in the interface can be in any of them, and a call of a method goes
    /// to the one that its `self` is in. If there are several, the interface
    /// can have no other functions, as nothing says whose to call.
    ///
    /// Something else has to hand the caller its first resource: an
    /// interface that uses these resources, linked to one of `providers`, or
    /// to all with [`Links::link_every`].
    pub fn link_shared<T: Send + 'static>(
        &mut self,
        linker: &mut Linker<T>,
        component: &Component,
        name: &str,
        providers: &[ProviderId],
        get: fn(&mut T) -> &mut Links<U>,
    ) -> Result<()> {
        self.shared_buffer = SharedBuffer::ty_in(component);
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
        let items: Vec<(&str, ComponentItem)> = import
            .exports(&engine)
            .map(|(name, item)| (name, item.ty))
            .collect();
        let mut linker = linker.instance(name)?;
        self.define_resources(&mut linker, interface, &items, providers, None, get)?;
        for (name, item) in items {
            match item {
                // Named types (records, enums and so on) need no definition.
                ComponentItem::Type(_) | ComponentItem::Resource(_) => {}
                ComponentItem::ComponentFunc(ty) => {
                    let found = self.find_function(interface, name, name, &ty, 0, providers)?;
                    let route = match found[..] {
                        [(provider, index)] => Route::One(provider, index),
                        _ if name.starts_with("[method]") => Route::OfSelf(found.into()),
                        _ => bail!(
                            "{name} in {interface} is not a method, so with several providers, nothing says \
                             whose to call"
                        ),
                    };
                    self.define_function(&mut linker, name, &ty, route, get)?;
                }
                _ => bail!("{name} in {interface}: only functions and resources can be linked"),
            }
        }
        Ok(())
    }

    /// Define `component`'s import `name` in `linker` as `interface` with
    /// each of `providers` as a value. The import is a WIT interface made
    /// from `interface`, with a resource for its providers, say `disk`:
    ///
    /// - `disk.providers`, static, gives a `disk` for each that runs now;
    /// - `disk.provider-name` is the name that `providers` gives it;
    /// - each function of `interface` is a method of `disk`, which calls it
    ///   in that provider.
    ///
    /// Resources that `interface` has are those of all its providers, as
    /// with [`Links::link_shared`]. A `disk` stands for the callee's place:
    /// after a trap, its calls reach the fresh instance, if there is one.
    pub fn link_every<T: Send + 'static>(
        &mut self,
        linker: &mut Linker<T>,
        component: &Component,
        name: &str,
        interface: &str,
        providers: &[(String, ProviderId)],
        get: fn(&mut T) -> &mut Links<U>,
    ) -> Result<()> {
        self.shared_buffer = SharedBuffer::ty_in(component);
        let engine = linker.engine().clone();
        let component_ty = component.component_type();
        let Some(ComponentItem::ComponentInstance(import)) =
            component_ty.get_import(&engine, name).map(|import| import.ty)
        else {
            bail!("the component does not import an interface {name}");
        };
        let items: Vec<(&str, ComponentItem)> = import
            .exports(&engine)
            .map(|(name, item)| (name, item.ty))
            .collect();
        let Some(value) = items
            .iter()
            .find_map(|(name, _)| name.strip_prefix("[static]")?.strip_suffix(".providers"))
        else {
            bail!("{name} has no resource for each provider of {interface}, with a static providers");
        };
        let method = format!("[method]{value}.");
        let ids: Vec<ProviderId> = providers.iter().map(|&(_, id)| id).collect();
        let stand_in = self.next_type;
        self.next_type += 1;
        let mut linker = linker.instance(name)?;
        self.define_resources(&mut linker, interface, &items, &ids, Some((value, stand_in)), get)?;
        for (name, item) in items {
            let ty = match item {
                ComponentItem::Type(_) | ComponentItem::Resource(_) => continue,
                ComponentItem::ComponentFunc(ty) => ty,
                _ => bail!("{name} in {interface}: only functions and resources can be linked"),
            };
            if name.starts_with("[static]") {
                let ids = ids.clone();
                linker.func_new(name, move |mut store, _, _, results| {
                    let links = get(store.data_mut());
                    let mut handles = Vec::new();
                    for &provider in &ids {
                        if links.providers[provider.0].callee.stopped().is_none() {
                            handles.push(links.handles.insert(Held {
                                provider,
                                resource: None,
                                stand_in,
                            })?);
                        }
                    }
                    let values = handles.into_iter().map(|handle| {
                        let value = ResourceDynamic::new_own(handle, stand_in);
                        Ok(Val::Resource(value.try_into_resource_any(&mut store)?))
                    });
                    results[0] = Val::List(values.collect::<Result<_>>()?);
                    Ok(())
                })?;
                continue;
            }
            let Some(function) = name.strip_prefix(&method) else {
                bail!("{name} is no function of a provider of {interface}");
            };
            if function == "provider-name" {
                let providers = providers.to_vec();
                linker.func_new(name, move |mut store, _, params, results| {
                    let provider = take_value(&mut store, &params[0], get)?;
                    let (name, _) = providers
                        .iter()
                        .find(|&&(_, id)| id == provider)
                        .expect("it is one of these");
                    results[0] = Val::String(name.clone());
                    Ok(())
                })?;
                continue;
            }
            let found = self.find_function(interface, name, function, &ty, 1, &ids)?;
            self.define_function(&mut linker, name, &ty, Route::OfValue(found.into()), get)?;
        }
        Ok(())
    }

    /// Define the resources in `items`, the caller's import of `interface`,
    /// in `linker`: `providers` export each, under the same names. But if one
    /// stands for a provider itself, `value` is its name, and the number of
    /// its stand-in.
    fn define_resources<T: Send + 'static>(
        &mut self,
        linker: &mut LinkerInstance<'_, T>,
        interface: &str,
        items: &[(&str, ComponentItem)],
        providers: &[ProviderId],
        value: Option<(&str, u32)>,
        get: fn(&mut T) -> &mut Links<U>,
    ) -> Result<()> {
        for &(name, ref item) in items {
            let ComponentItem::Resource(ty) = *item else {
                continue;
            };
            if Some(ty) == self.shared_buffer {
                define_shared_buffer(linker, name, get)?;
                continue;
            }
            let number = match value {
                Some((value, stand_in)) if value == name => stand_in,
                _ => self.stand_in(interface, name, ty, providers)?,
            };
            define_resource(linker, name, number, get)?;
        }
        Ok(())
    }

    /// The number of the host resource type that stands in for `ty`, the
    /// caller's type of the resource `name` in `interface`, which can be in
    /// any of `providers`.
    fn stand_in(
        &mut self,
        interface: &str,
        name: &str,
        ty: ResourceType,
        providers: &[ProviderId],
    ) -> Result<u32> {
        let mut exported = Vec::with_capacity(providers.len());
        // Those that only pass it on: it is in the providers they have it from.
        let mut passed = Vec::new();
        for &id in providers {
            let callee = self.providers[id.0].callee.clone();
            let Export::Resource(number) = *callee.export(interface, name)? else {
                bail!("{name} in {interface} is not a resource of the provider's");
            };
            let Some(origins) = &callee.origins[number] else {
                exported.push((id, number));
                continue;
            };
            passed.push((id, number));
            for (origin, number) in origins {
                exported.push((self.add(origin.clone()), *number));
            }
        }
        let providers: Vec<ProviderId> = exported.iter().map(|&(id, _)| id).collect();
        exported.extend(passed);
        // Another interface can `use` it (the same type), or the caller can
        // import the interface twice from one provider (the same resource).
        let known = self.stand_ins.iter().position(|known| known.ty == ty);
        let of_provider = |&(id, number): &(ProviderId, usize)| {
            let types = &self.providers[id.0].types;
            types
                .iter()
                .find(|&&(n, _)| n == number)
                .map(|&(_, stand_in)| stand_in)
        };
        let stand_in = match known {
            Some(known) => self.stand_ins[known].number,
            None => exported.iter().find_map(of_provider).unwrap_or_else(|| {
                self.next_type += 1;
                self.next_type - 1
            }),
        };
        let mixed = exported
            .iter()
            .filter_map(of_provider)
            .any(|other| other != stand_in);
        // One interface's providers are among the other's: else, each would
        // get resources that it never made.
        let apart = known.is_some_and(|known| {
            let others = &self.stand_ins[known].providers;
            !others.iter().all(|id| providers.contains(id)) && !providers.iter().all(|id| others.contains(id))
        });
        if mixed || apart {
            bail!("{name} in {interface} comes from other providers in another import");
        }
        for (id, number) in exported {
            let types = &mut self.providers[id.0].types;
            if !types.contains(&(number, stand_in)) {
                types.push((number, stand_in));
            }
        }
        let known = known.unwrap_or_else(|| {
            self.stand_ins.push(StandIn {
                ty,
                number: stand_in,
                providers: Vec::new(),
            });
            self.stand_ins.len() - 1
        });
        let known = &mut self.stand_ins[known].providers;
        known.extend(
            providers
                .iter()
                .filter(|id| !known.contains(id))
                .copied()
                .collect::<Vec<_>>(),
        );
        Ok(stand_in)
    }

    /// The number of the function `function` of `interface` in each of
    /// `providers`, which has to have the type `ty` of the caller's `name`
    /// without its first `skip` parameters. Its resources are defined.
    fn find_function(
        &self,
        interface: &str,
        name: &str,
        function: &str,
        ty: &ComponentFunc,
        skip: usize,
        providers: &[ProviderId],
    ) -> Result<Vec<(ProviderId, usize)>> {
        if ty.params().any(|(_, ty)| holds_bare_stream(&ty)) {
            bail!(
                "{name} in {interface} takes a stream that cannot say how it ended: \
                 links pass those in a tuple<stream<u8>, future<result<_, string>>>"
            );
        }
        let find = |&id: &ProviderId| {
            let Provider { callee, types } = &self.providers[id.0];
            let Export::Func(index, func_ty) = callee.export(interface, function)? else {
                bail!("{name} in {interface} is not a function in the provider");
            };
            let lends = Cell::new(false);
            let same_resource = |a: &ResourceType, b: &ResourceType, lent: bool| {
                if Some(*a) == self.shared_buffer {
                    return Some(*b) == callee.shared_buffer;
                }
                let a = self
                    .stand_ins
                    .iter()
                    .find(|known| known.ty == *a)
                    .map(|known| known.number);
                let b = callee.resource_types.iter().position(|ty| ty == b);
                if lent && b.is_some_and(|b| callee.origins[b].is_some()) {
                    lends.set(true);
                }
                a.zip(b).is_some_and(|(a, b)| types.contains(&(b, a)))
            };
            if !same_func_type(ty, func_ty, skip, &same_resource) {
                bail!("{name} in {interface} has a different type in the provider");
            }
            if lends.get() {
                bail!(
                    "{name} in {interface} borrows a resource that the provider has from another one: \
                     links can only give it for good"
                );
            }
            Ok((id, *index))
        };
        providers.iter().map(find).collect()
    }

    /// Define the function `name`, of the type `ty`, in `linker`: calls of it
    /// go where `route` says.
    fn define_function<T: Send + 'static>(
        &self,
        linker: &mut LinkerInstance<'_, T>,
        name: &str,
        ty: &ComponentFunc,
        route: Route,
        get: fn(&mut T) -> &mut Links<U>,
    ) -> Result<()> {
        let error = ErrorResult::of(ty);
        if ty.async_() {
            return linker.func_new_concurrent(name, move |caller, _, params, results| {
                Box::pin(call_with_resources(
                    caller,
                    get,
                    route.clone(),
                    error,
                    params,
                    results,
                ))
            });
        }
        let resources =
            ty.params().any(|(_, ty)| has_resources(&ty)) || ty.results().any(|ty| has_resources(&ty));
        if let Route::One(provider, index) = route
            && !resources
            && !self.providers[provider.0].callee.serves
        {
            // Nothing in these values belongs to a store, so they go
            // straight through (without the copy of them that a queue
            // takes).
            return linker.func_new_async(name, move |mut store, _, params, results| {
                Box::new(async move {
                    let callee = get(store.data_mut()).providers[provider.0].callee.clone();
                    let mut live = callee.lock().await;
                    live.call(index, params, results, error).await
                })
            });
        }
        linker.func_new_async(name, move |store, _, params, results| {
            Box::new(call_with_resources(
                store,
                get,
                route.clone(),
                error,
                params,
                results,
            ))
        })
    }

    /// Define every function and resource of `component`'s import `name` in
    /// `linker`, for an import that nothing provides: each call fails with
    /// `why`, as one to a callee that is stopped does.
    ///
    /// A resource type that it shares with an import that is provided is that
    /// provider's, so [`link`](Self::link) those first.
    pub fn link_nothing<T: Send + 'static>(
        &mut self,
        linker: &mut Linker<T>,
        component: &Component,
        name: &str,
        why: &str,
        get: fn(&mut T) -> &mut Links<U>,
    ) -> Result<()> {
        self.shared_buffer = SharedBuffer::ty_in(component);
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
                ComponentItem::Resource(ty) if Some(ty) == self.shared_buffer => {
                    define_shared_buffer(&mut linker, name, get)?;
                }
                ComponentItem::Resource(ty) => {
                    let stand_in = self.stand_in(name, name, ty, &[])?;
                    define_resource(&mut linker, name, stand_in, get)?;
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

/// Define the resource `name` of a caller's import, for which the host
/// resource type `stand_in` stands in: dropping one drops it in its callee.
fn define_resource<T: Send + 'static, U: Send + 'static>(
    linker: &mut LinkerInstance<'_, T>,
    name: &str,
    stand_in: u32,
    get: fn(&mut T) -> &mut Links<U>,
) -> Result<()> {
    linker.resource_async(
        name,
        ResourceType::host_dynamic(stand_in),
        move |mut store, rep| {
            Box::new(async move {
                let links = get(store.data_mut());
                let scheduler = links.scheduler.clone();
                let Some(held) = links.handles.take(rep) else {
                    bail!("dropped an unknown handle");
                };
                let callee = links.providers[held.provider.0].callee.clone();
                drop_resource(&callee, &scheduler, held).await;
                Ok(())
            })
        },
    )
}

/// Define `name` in an interface of a caller's import as [`SharedBuffer`],
/// which the interface uses.
fn define_shared_buffer<T: Send + 'static, U: Send + 'static>(
    linker: &mut LinkerInstance<'_, T>,
    name: &str,
    get: fn(&mut T) -> &mut Links<U>,
) -> Result<()> {
    linker.resource(name, SharedBuffer::ty(), move |mut store, number| {
        get(store.data_mut()).buffers.take(number).map(drop)
    })
}

/// The callee that `value` stands for (see [`Links::link_every`]), a handle
/// in the caller's `store`.
fn take_value<T: 'static, U: Send + 'static>(
    mut store: impl AsContextMut<Data = T>,
    value: &Val,
    get: fn(&mut T) -> &mut Links<U>,
) -> Result<ProviderId> {
    let Val::Resource(value) = value else {
        bail!("no handle for a provider");
    };
    let value = ResourceDynamic::try_from_resource_any(*value, &mut store)?;
    let mut store = store.as_context_mut();
    Ok(get(store.data_mut()).held(&value)?.provider)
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

/// Call the function that `route` leads to for `caller`, swapping the
/// caller's stand-in handles for the provider's resources on the way in and
/// the other way round on the way out.
async fn call_with_resources<T: 'static, U: Send + 'static, C: Caller<T>>(
    mut caller: C,
    get: fn(&mut T) -> &mut Links<U>,
    route: Route,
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
        Err(message) => {
            // The caller gave up what the call passes.
            caller.with(|mut store| {
                let links = get(store.data_mut());
                let (streams, buffers) = (links.streams.clone(), links.buffers.clone());
                stream::take_out(store, &mut params.to_vec(), &streams, &buffers, Side::Caller).map(drop)
            })?;
            return fail(error, results, message);
        }
    };
    let mut params = params.to_vec();
    let mut stand_ins = Vec::new();
    let (provider_id, index, callee, scheduler, streams, buffers, passing) = caller.with(|mut store| {
        let of_value = match route {
            Route::OfValue(_) => Some(take_value(&mut store, &params.remove(0), get)?),
            _ => None,
        };
        for_each_resource(&mut params, &mut |resource| {
            stand_ins.push(ResourceDynamic::try_from_resource_any(*resource, &mut store)?);
            Ok(())
        })?;
        let links = get(store.data_mut());
        let (provider_id, index) = match &route {
            Route::One(provider, index) => (*provider, *index),
            Route::OfSelf(each) | Route::OfValue(each) => {
                let id = match (of_value, stand_ins.first()) {
                    (Some(id), _) => id,
                    (None, Some(of_self)) => links.held(of_self)?.provider,
                    (None, None) => bail!("a method without its self"),
                };
                let found = each.iter().find(|&&(provider, _)| provider == id);
                *found.ok_or_else(|| format_err!("a handle from another link"))?
            }
        };
        let callee = links.providers[provider_id.0].callee.clone();
        let (scheduler, streams) = (links.scheduler.clone(), links.streams.clone());
        let buffers = links.buffers.clone();
        // (Dropped if the call fails: their writers find the reader gone.)
        let passing = stream::take_out(store, &mut params, &streams, &buffers, Side::Caller);
        Result::<_>::Ok((provider_id, index, callee, scheduler, streams, buffers, passing))
    })?;
    // A resource of another callee has the same type, if both serve it, but
    // this one never made it.
    if caller.with(|mut store| get(store.data_mut()).strangers(provider_id, &stand_ins))? {
        return fail(
            error,
            results,
            "it was given a resource of another provider".into(),
        );
    }
    let passing = match passing {
        Ok(passing) => passing,
        Err(e) => {
            // The caller gave these up.
            let (given, _) =
                caller.with(|mut store| get(store.data_mut()).give(provider_id, &stand_ins, &mut params))?;
            for given in given.iter().filter(|given| given.owned) {
                discard(&callee, &scheduler, given.resource, given.generation).await;
            }
            return fail(error, results, format!("{}", e.root_cause()));
        }
    };

    // Swap the stand-ins for the provider's resources, and call it.
    let returned = if callee.serves {
        let (given, passed) =
            caller.with(|mut store| get(store.data_mut()).give(provider_id, &stand_ins, &mut params))?;
        let arguments = serve::Arguments {
            values: params,
            given,
            passing,
            passed,
        };
        let call = callee
            .queue
            .call(&scheduler, index, arguments, results.len(), counted);
        match call.await {
            Ok(returned) => returned,
            Err(message) => return fail(error, results, message),
        }
    } else {
        // Wait for the provider first: a caller that goes while it waits
        // must not have taken resources out of its handles yet (they would
        // leak).
        let mut live = callee.lock().await;
        let (given, passed) =
            caller.with(|mut store| get(store.data_mut()).give(provider_id, &stand_ins, &mut params))?;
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
        // (Of these, it can only be shared buffers here: with a function that
        // passes streams, it would have a queue.)
        let loans = live.pass(&mut params, passing, passed);
        let loans = match loans {
            Ok(loans) => loans,
            Err(e) => {
                for given in given.iter().filter(|given| given.owned) {
                    live.drop_resource(given.resource, given.generation).await;
                }
                return fail(error, results, format!("{}", e.root_cause()));
            }
        };
        live.call(index, &params, &mut values, error).await?;
        drop(loans);
        let same = live.generation == generation;
        let links = live.links;
        let (types, passing, passed) = match &mut live.running {
            Some(running) if same => {
                let store = running.store.as_context_mut();
                let passed = passed::take_out(store, links, &running.resources, &mut values)?;
                let store = running.store.as_context_mut();
                let (streams, buffers) = (&running.streams, &running.buffers);
                let passing = stream::take_out(store, &mut values, streams, buffers, Side::Callee)?;
                (running.resources.clone(), passing, passed)
            }
            // It failed, and so returned no resources.
            _ => Default::default(),
        };
        Returned {
            values,
            generation,
            types,
            passing,
            passed,
        }
    };

    // Keep the resources the provider returned, and hand the caller
    // stand-ins.
    let Returned {
        mut values,
        generation,
        types,
        passing,
        passed,
    } = returned;
    if let Err(e) =
        caller.with(|store| stream::give(store, &mut values, passing, &streams, &buffers, Side::Caller))
    {
        let mut resources = Vec::new();
        passed::for_each_own(&mut values, &passed, &mut |resource| {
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
        let links = get(store.data_mut());
        let provider = &links.providers[provider_id.0];
        passed::for_each_own(&mut values, &passed, &mut |resource| {
            let number = types.iter().position(|&ty| ty == resource.ty());
            let Some(&(_, ty)) = provider.types.iter().find(|&&(n, _)| Some(n) == number) else {
                bail!("the provider returned a resource of a type the caller does not import");
            };
            let slot = links.handles.insert(Held {
                provider: provider_id,
                resource: Some((*resource, generation)),
                stand_in: ty,
            })?;
            stand_ins.push(ResourceDynamic::new_own(slot, ty));
            Ok(())
        })?;
        let mut stand_ins = stand_ins.into_iter();
        passed::for_each_own(&mut values, &passed, &mut |resource| {
            let stand_in = stand_ins.next().expect("one handle per resource");
            *resource = stand_in.try_into_resource_any(&mut store)?;
            Ok(())
        })?;
        passed::give(store, get, &mut values, passed, |links, number| {
            let mut types = links.providers[provider_id.0].types.iter();
            types.find(|&&(n, _)| n == number).map(|&(_, stand_in)| stand_in)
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
struct Returned<U: Send + 'static> {
    values: Vec<Val>,
    /// The instance that ran it, and its resource types, by number.
    generation: u64,
    types: Vec<ResourceType>,
    /// The streams and shared buffers in `values`.
    passing: Vec<Passing>,
    /// The resources in `values` that it has from others.
    passed: Vec<Passed<U>>,
}

impl<U: Send + 'static> Links<U> {
    /// Drop `resources`, taken from the caller's handles, in their callees: a
    /// task for each callee, so that it is done even if the caller is stopped
    /// while a callee is busy.
    fn drop_all(&self, resources: Vec<Held>) {
        let mut by_provider: Vec<Vec<Held>> = self.providers.iter().map(|_| Vec::new()).collect();
        for held in resources {
            by_provider[held.provider.0].push(held);
        }
        for (provider, resources) in self.providers.iter().zip(by_provider) {
            if resources.is_empty() {
                continue;
            }
            // (There is nothing in the callee for a value that stands for it.)
            let resources = resources.iter().filter_map(|held| held.resource).collect();
            discard_later(&provider.callee, &self.scheduler, &self.cleanups, resources);
        }
    }

    /// What the caller's handle `stand_in` stands in for.
    fn held(&self, stand_in: &ResourceDynamic) -> Result<Held> {
        let held = self.handles.get(stand_in.rep());
        held.filter(|held| held.stand_in == stand_in.ty())
            .ok_or_else(|| format_err!("an unknown handle"))
    }

    /// Whether any of `stand_ins` is for a resource of another callee than
    /// `provider`, which that does not pass on: then, all that the caller gave up is dropped.
    fn strangers(&mut self, provider: ProviderId, stand_ins: &[ResourceDynamic]) -> Result<bool> {
        let mut all = Vec::with_capacity(stand_ins.len());
        for stand_in in stand_ins {
            all.push(self.held(stand_in)?);
        }
        let is_known = |held: &Held| held.provider == provider || self.passed_on(provider, held).is_some();
        if all.iter().all(is_known) {
            return Ok(false);
        }
        let given_up = stand_ins.iter().filter(|stand_in| stand_in.owned());
        let given_up = given_up.filter_map(|stand_in| self.handles.take(stand_in.rep()));
        let given_up = given_up.collect();
        self.drop_all(given_up);
        Ok(true)
    }

    /// Put the resources of the callee `provider` in `params` for the
    /// `stand_ins` there, in order; those that it passes on are given apart
    /// (see [`Links::strangers`] for others). The caller gives up the owned
    /// ones, whatever happens next.
    fn give(
        &mut self,
        provider: ProviderId,
        stand_ins: &[ResourceDynamic],
        params: &mut [Val],
    ) -> Result<(Vec<Given>, Vec<Passed<U>>)> {
        // Check every handle before taking any, so that a call that fails
        // here leaves them as they were.
        let mut given = Vec::with_capacity(stand_ins.len());
        let mut passing_on = Vec::new();
        for (index, stand_in) in stand_ins.iter().enumerate() {
            let held = self.held(stand_in)?;
            let Some((resource, generation)) = held.resource else {
                bail!("a handle for a provider, where one of its resources belongs");
            };
            if let Some(number) = self.passed_on(provider, &held) {
                passing_on.push((held, index, number));
                continue;
            }
            given.push(Given {
                resource,
                generation,
                owned: stand_in.owned(),
            });
        }
        for stand_in in stand_ins.iter().filter(|stand_in| stand_in.owned()) {
            self.handles.take(stand_in.rep());
        }
        let passed: Vec<_> = passing_on
            .into_iter()
            .map(|(held, index, number)| self.pass(held, index, number))
            .collect();
        let mut resources = given.iter();
        passed::for_each_own(params, &passed, &mut |resource| {
            *resource = resources.next().expect("one resource per handle").resource;
            Ok(())
        })?;
        Ok((given, passed))
    }
}

/// Whether the caller's function type `a` is the provider's `b`: the same
/// shape of parameters and results, and the same resources, owned or
/// borrowed in the same places, but for the first `skip` parameters of `a`.
/// `same_resource` says whether a resource in the caller's type is one in the
/// provider's. (A handle is checked again per value, against the resource it
/// stands in for.)
fn same_func_type(a: &ComponentFunc, b: &ComponentFunc, skip: usize, same_resource: &Same<'_>) -> bool {
    a.async_() == b.async_()
        && a.params().len() == b.params().len() + skip
        && a.results().len() == b.results().len()
        && a.params()
            .skip(skip)
            .zip(b.params())
            .all(|((_, a), (_, b))| same_type(&a, &b, same_resource))
        && a.results()
            .zip(b.results())
            .all(|(a, b)| same_type(&a, &b, same_resource))
}

/// Whether a resource type of the caller's is one of the provider's, which is
/// lent there or given for good.
type Same<'a> = dyn Fn(&ResourceType, &ResourceType, bool) -> bool + 'a;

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
        (Type::Own(a), Type::Own(b)) => same_resource(a, b, false),
        (Type::Borrow(a), Type::Borrow(b)) => same_resource(a, b, true),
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

/// Call `f` on every resource in `values`, depth first, in order, but for
/// shared buffers, which cross as streams do.
fn for_each_resource(values: &mut [Val], f: &mut dyn FnMut(&mut ResourceAny) -> Result<()>) -> Result<()> {
    for_each_handle(values, &mut |value, _| match value {
        Val::Resource(resource) if !SharedBuffer::is(resource) => f(resource),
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

/// What a caller holds, numbered by slot.
#[derive(Default)]
struct Handles {
    slots: Vec<Option<Held>>,
    free: Vec<u32>,
}

#[derive(Clone, Copy)]
struct Held {
    /// The callee it is in.
    provider: ProviderId,
    /// The resource, and the generation of the instance it is in (see
    /// [`Live::generation`]). None if it stands for the callee itself (see
    /// [`Links::link_every`]).
    resource: Option<(ResourceAny, u64)>,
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

    fn iter(&self) -> impl Iterator<Item = &Held> {
        self.slots.iter().flatten()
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
