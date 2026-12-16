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
//!   That costs more per call. It is also where the planning doc's crash
//!   decision will go: today a trap in the callee fails the caller's call
//!   (and so traps the caller too); later the kernel can turn it into an
//!   error result and have a supervisor restart the callee.
//!
//! A [`Callee`] is an instance that serves calls through kernel links. Many
//! callers can link to the same one (milestone 5: init's composition graph
//! shares one `pong` between its callers). Each caller has its own
//! [`Links`], holding the callees it is linked to and the resources it holds
//! in each.
//!
//! Calls are async (milestone 6): each caller runs in a task of the kernel's
//! scheduler (`squire-sched`), and a callee runs one call at a time. A call
//! to a callee that is busy, say with another caller's call that was
//! preempted halfway, waits its turn instead of failing; other tasks run
//! meanwhile. Callers can only link to instances started before them, so
//! calls cannot go round in a cycle and wait for each other forever.
//!
//! The caller imports an interface; [`Links::link`] defines each function in
//! it, in the caller's [`Linker`], as a call to the function of the same
//! name that the callee exports. Values are passed through as they are (the
//! canonical ABI copies them out of the caller and into the callee), except
//! resources: a resource handle belongs to one store, so the callee's
//! resources are held here, and the caller gets a handle of a host resource
//! type standing in for each.
//!
//! Types are checked when linking: every function the caller imports must
//! have the same type in the callee, down to whether each resource is owned
//! or borrowed. Values are checked again when they cross: Wasmtime checks
//! them against the callee's function type, and a stand-in handle only maps
//! back to the callee's resource of the same type. A caller that imports
//! something the callee does not export fails to link.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::sync::atomic::{AtomicUsize, Ordering};
use squire_sched::{Handle, MutexGuard, OwnedMutexGuard};
use wasmtime::component::types::{ComponentFunc, ComponentItem, Type};
use wasmtime::component::{
    Component, Func, Instance, Linker, ResourceAny, ResourceDynamic, ResourceType, Val,
};
use wasmtime::{Result, Store, StoreContextMut, bail, format_err};

/// The most resources a caller may hold through one link at a time. Each
/// takes a slot in the kernel's heap, so a caller that made resources in a
/// loop would otherwise grow it without bound.
pub const MAX_HANDLES: usize = 1 << 16;

/// An instance that serves calls through kernel links, in a store of its
/// own. Shared (through [`Arc`]) by every caller linked to it, and by
/// whoever started it.
pub struct Callee<U: 'static> {
    store: Arc<squire_sched::Mutex<Store<U>>>,
    instance: Instance,
    /// What it exports, by interface: functions and resources by name.
    exports: Vec<(String, Vec<(String, Export)>)>,
}

/// A function or resource that a callee exports.
#[derive(Clone)]
enum Export {
    Func(Func, ComponentFunc),
    Resource(ResourceType),
}

impl<U: Send + 'static> Callee<U> {
    /// `instance` of `component`, which lives in `store`, as a callee. Its
    /// exports are looked up now, so that linking to it never has to wait
    /// for a call it is busy with.
    pub fn new(mut store: Store<U>, instance: Instance, component: &Component) -> Arc<Self> {
        let engine = store.engine().clone();
        let mut exports = Vec::new();
        for (interface, item) in component.component_type().exports(&engine) {
            let ComponentItem::ComponentInstance(ty) = item.ty else {
                continue;
            };
            let Some(export) = instance.get_export_index(&mut store, None, interface) else {
                continue;
            };
            let mut items = Vec::new();
            for (name, _) in ty.exports(&engine) {
                let Some(index) = instance.get_export_index(&mut store, Some(&export), name) else {
                    continue;
                };
                if let Some(func) = instance.get_func(&mut store, index) {
                    items.push((name.into(), Export::Func(func, func.ty(&store))));
                } else if let Some(ty) = instance.get_resource(&mut store, index) {
                    items.push((name.into(), Export::Resource(ty)));
                }
            }
            exports.push((interface.into(), items));
        }
        Arc::new(Callee {
            store: Arc::new(squire_sched::Mutex::new(store)),
            instance,
            exports,
        })
    }

    /// The instance.
    pub fn instance(&self) -> Instance {
        self.instance
    }

    /// The callee's store, to call it directly, once its current call (and
    /// any others waiting before this one) is done.
    pub async fn store(&self) -> MutexGuard<'_, Store<U>> {
        self.store.lock().await
    }

    /// Like [`Callee::store`], with a guard that can move into a task of
    /// its own.
    pub fn store_owned(&self) -> impl Future<Output = OwnedMutexGuard<Store<U>>> + Send + use<U> {
        self.store.lock_owned()
    }

    /// The callee's store, or an error if it is busy with a call.
    pub fn try_store(&self) -> Result<MutexGuard<'_, Store<U>>> {
        self.store
            .try_lock()
            .ok_or_else(|| format_err!("it is busy with another call"))
    }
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
struct Provider<U: 'static> {
    callee: Arc<Callee<U>>,
    /// The callee's resources that the caller holds handles to. A stand-in
    /// handle's representation is its index here.
    handles: Handles,
    /// The callee's resource types, each with the number of the host
    /// resource type standing in for it in the caller.
    types: Vec<(ResourceType, u32)>,
}

impl<U: Send + 'static> Drop for Links<U> {
    /// Drop the resources the caller still holds, in their callees. That
    /// runs their destructors, which is guest code: it waits for each callee
    /// to be free, and then runs and can be preempted like any call, so it
    /// is a task of its own. Errors are ignored: a callee that trapped
    /// cannot run destructors, and its resources go when it does.
    fn drop(&mut self) {
        for provider in &mut self.providers {
            let resources: Vec<ResourceAny> = provider.handles.drain().collect();
            if resources.is_empty() {
                continue;
            }
            let callee = provider.callee.clone();
            let cleanup = Cleanup::new(&self.cleanups);
            self.scheduler.spawn(async move {
                let mut store = callee.store().await;
                for resource in resources {
                    let _ = resource.resource_drop_async(&mut *store).await;
                }
                drop(store);
                drop(callee);
                drop(cleanup);
            });
        }
    }
}

impl<U: Send + 'static> Links<U> {
    /// No links yet. Dropping resources left over when the caller goes runs
    /// on `scheduler`, counted in `cleanups`.
    pub fn new(scheduler: Handle, cleanups: Cleanups) -> Self {
        Links {
            providers: Vec::new(),
            next_type: 0,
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

    /// Define every function and resource that `component` imports from
    /// `interface` (a name like `squire:ping/pong@0.1.0`) in `linker`, as
    /// calls to what the callee `provider` exports under the same names. `get` finds
    /// these links in the data of the store the caller is instantiated in;
    /// they must be in it by then.
    pub fn link<T: Send + 'static>(
        &mut self,
        linker: &mut Linker<T>,
        component: &Component,
        interface: &str,
        provider: ProviderId,
        get: fn(&mut T) -> &mut Links<U>,
    ) -> Result<()> {
        let engine = linker.engine().clone();
        let component_ty = component.component_type();
        let Some(import) = component_ty.get_import(&engine, interface) else {
            bail!("the component does not import {interface}");
        };
        let ComponentItem::ComponentInstance(import) = import.ty else {
            bail!("{interface} is not an interface");
        };
        let Provider { callee, types, .. } = &mut self.providers[provider.0];
        let Some((_, exports)) = callee.exports.iter().find(|(name, _)| name == interface) else {
            bail!("the provider does not export {interface}");
        };
        let mut linker = linker.instance(interface)?;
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
                    let Export::Resource(ty) = *export else {
                        bail!("{name} in {interface} is not a resource in the provider");
                    };
                    // One interface can `use` another's resource: it is the
                    // same resource, so it gets the same stand-in.
                    let stand_in = match types.iter().find(|&&(t, _)| t == ty) {
                        Some(&(_, stand_in)) => stand_in,
                        None => {
                            let stand_in = self.next_type;
                            self.next_type += 1;
                            types.push((ty, stand_in));
                            stand_in
                        }
                    };
                    linker.resource_async(
                        name,
                        ResourceType::host_dynamic(stand_in),
                        move |mut store, rep| {
                            Box::new(async move {
                                let provider = &mut get(store.data_mut()).providers[provider.0];
                                let Some(resource) = provider.handles.take(rep) else {
                                    bail!("dropped an unknown handle");
                                };
                                let callee = provider.callee.clone();
                                resource.resource_drop_async(&mut *callee.store().await).await
                            })
                        },
                    )?;
                }
                ComponentItem::ComponentFunc(ty) => {
                    let Export::Func(func, ref func_ty) = *export else {
                        bail!("{name} in {interface} is not a function in the provider");
                    };
                    if !same_func_type(&ty, func_ty) {
                        bail!("{name} in {interface} has a different type in the provider");
                    }
                    let resources = ty.params().any(|(_, ty)| has_resources(&ty))
                        || ty.results().any(|ty| has_resources(&ty));
                    if resources {
                        linker.func_new_async(name, move |store, _, params, results| {
                            Box::new(call_with_resources(store, get, provider, func, params, results))
                        })?;
                    } else {
                        // Nothing in these values belongs to a store, so they
                        // go straight through.
                        linker.func_new_async(name, move |mut store, _, params, results| {
                            Box::new(async move {
                                let callee = get(store.data_mut()).providers[provider.0].callee.clone();
                                func.call_async(&mut *callee.store().await, params, results).await
                            })
                        })?;
                    }
                }
                _ => bail!("{name} in {interface}: only functions and resources can be linked"),
            }
        }
        Ok(())
    }
}

/// Call `func` in `provider` for the caller whose store is `store`, swapping
/// the caller's stand-in handles for the provider's resources on the way in
/// and the other way round on the way out.
async fn call_with_resources<T: 'static, U: Send + 'static>(
    mut store: StoreContextMut<'_, T>,
    get: fn(&mut T) -> &mut Links<U>,
    provider_id: ProviderId,
    func: Func,
    params: &[Val],
    results: &mut [Val],
) -> Result<()> {
    // The caller's handles, as stand-ins (this needs the caller's store).
    let mut params = params.to_vec();
    let mut stand_ins = Vec::new();
    for_each_resource(&mut params, &mut |resource| {
        stand_ins.push(ResourceDynamic::try_from_resource_any(*resource, &mut store)?);
        Ok(())
    })?;

    // Wait for the provider first: a caller that goes while it waits must
    // not have taken resources out of its handles yet (they would leak).
    let callee = get(store.data_mut()).providers[provider_id.0].callee.clone();
    let mut callee_store = callee.store().await;

    // Swap the stand-ins for the provider's resources, and call it.
    let provider = &mut get(store.data_mut()).providers[provider_id.0];
    let mut resources = Vec::with_capacity(stand_ins.len());
    for stand_in in stand_ins {
        let Some(&(ty, _)) = provider.types.iter().find(|&&(_, n)| n == stand_in.ty()) else {
            bail!("a handle from another link");
        };
        let resource = match stand_in.owned() {
            // Ownership moves to the provider.
            true => provider.handles.take(stand_in.rep()),
            false => provider.handles.get(stand_in.rep()),
        };
        match resource {
            Some(resource) if resource.ty() == ty => resources.push(resource),
            _ => bail!("an unknown handle"),
        }
    }
    let mut resources = resources.into_iter();
    for_each_resource(&mut params, &mut |resource| {
        *resource = resources.next().expect("one resource per handle");
        Ok(())
    })?;
    let mut returned = vec![Val::Bool(false); results.len()];
    func.call_async(&mut *callee_store, &params, &mut returned)
        .await?;
    drop(callee_store);

    // Keep the resources the provider returned, and hand the caller stand-ins.
    let provider = &mut get(store.data_mut()).providers[provider_id.0];
    let mut stand_ins = Vec::new();
    for_each_resource(&mut returned, &mut |resource| {
        let Some(&(_, ty)) = provider.types.iter().find(|&&(ty, _)| ty == resource.ty()) else {
            bail!("the provider returned a resource of a type the caller does not import");
        };
        stand_ins.push(ResourceDynamic::new_own(provider.handles.insert(*resource)?, ty));
        Ok(())
    })?;
    let mut stand_ins = stand_ins.into_iter();
    for_each_resource(&mut returned, &mut |resource| {
        let stand_in = stand_ins.next().expect("one handle per resource");
        *resource = stand_in.try_into_resource_any(&mut store)?;
        Ok(())
    })?;
    results.clone_from_slice(&returned);
    Ok(())
}

/// Whether the caller's function type `a` is the provider's `b`: the same
/// shape of parameters and results, and resources owned or borrowed in the
/// same places. Which resource each handle is gets checked per value.
fn same_func_type(a: &ComponentFunc, b: &ComponentFunc) -> bool {
    a.params().len() == b.params().len()
        && a.results().len() == b.results().len()
        && a.params()
            .zip(b.params())
            .all(|((_, a), (_, b))| same_type(&a, &b))
        && a.results().zip(b.results()).all(|(a, b)| same_type(&a, &b))
}

/// Whether `a` and `b` have the same structure (see [`same_func_type`]).
fn same_type(a: &Type, b: &Type) -> bool {
    let same = |a: Option<Type>, b: Option<Type>| match (a, b) {
        (Some(a), Some(b)) => same_type(&a, &b),
        (None, None) => true,
        _ => false,
    };
    match (a, b) {
        (Type::List(a), Type::List(b)) => same_type(&a.ty(), &b.ty()),
        (Type::FixedLengthList(a), Type::FixedLengthList(b)) => {
            a.len() == b.len() && same_type(&a.ty(), &b.ty())
        }
        (Type::Map(a), Type::Map(b)) => same_type(&a.key(), &b.key()) && same_type(&a.value(), &b.value()),
        (Type::Record(a), Type::Record(b)) => {
            a.fields().len() == b.fields().len()
                && a.fields()
                    .zip(b.fields())
                    .all(|(a, b)| a.name == b.name && same_type(&a.ty, &b.ty))
        }
        (Type::Tuple(a), Type::Tuple(b)) => {
            a.types().len() == b.types().len() && a.types().zip(b.types()).all(|(a, b)| same_type(&a, &b))
        }
        (Type::Variant(a), Type::Variant(b)) => {
            a.cases().len() == b.cases().len()
                && a.cases()
                    .zip(b.cases())
                    .all(|(a, b)| a.name == b.name && same(a.ty, b.ty))
        }
        (Type::Enum(a), Type::Enum(b)) => a.names().eq(b.names()),
        (Type::Flags(a), Type::Flags(b)) => a.names().eq(b.names()),
        (Type::Option(a), Type::Option(b)) => same_type(&a.ty(), &b.ty()),
        (Type::Result(a), Type::Result(b)) => same(a.ok(), b.ok()) && same(a.err(), b.err()),
        (Type::Own(_), Type::Own(_)) | (Type::Borrow(_), Type::Borrow(_)) => true,
        // Futures, streams and error contexts are refused when called.
        (Type::Future(_), Type::Future(_)) | (Type::Stream(_), Type::Stream(_)) => true,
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

/// Whether values of type `ty` can hold resources (or other values tied to a
/// store, which kernel links do not pass yet).
fn has_resources(ty: &Type) -> bool {
    match ty {
        Type::Own(_) | Type::Borrow(_) | Type::Future(_) | Type::Stream(_) | Type::ErrorContext => true,
        Type::List(list) => has_resources(&list.ty()),
        Type::FixedLengthList(list) => has_resources(&list.ty()),
        Type::Map(map) => has_resources(&map.key()) || has_resources(&map.value()),
        Type::Record(record) => record.fields().any(|field| has_resources(&field.ty)),
        Type::Tuple(tuple) => tuple.types().any(|ty| has_resources(&ty)),
        Type::Variant(variant) => variant
            .cases()
            .any(|case| case.ty.is_some_and(|ty| has_resources(&ty))),
        Type::Option(option) => has_resources(&option.ty()),
        Type::Result(result) => {
            result.ok().is_some_and(|ty| has_resources(&ty))
                || result.err().is_some_and(|ty| has_resources(&ty))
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

/// Call `f` on every resource in `values`, depth first, in order.
fn for_each_resource(values: &mut [Val], f: &mut dyn FnMut(&mut ResourceAny) -> Result<()>) -> Result<()> {
    for value in values {
        match value {
            Val::Resource(resource) => f(resource)?,
            Val::List(values) | Val::Tuple(values) | Val::FixedLengthList(values) => {
                for_each_resource(values, f)?;
            }
            Val::Map(entries) => {
                for (key, value) in entries {
                    for_each_resource(core::slice::from_mut(key), f)?;
                    for_each_resource(core::slice::from_mut(value), f)?;
                }
            }
            Val::Record(fields) => {
                for (_, value) in fields {
                    for_each_resource(core::slice::from_mut(value), f)?;
                }
            }
            Val::Variant(_, Some(value))
            | Val::Option(Some(value))
            | Val::Result(Ok(Some(value)) | Err(Some(value))) => {
                for_each_resource(core::slice::from_mut(&mut **value), f)?;
            }
            Val::Future(_) | Val::Stream(_) | Val::ErrorContext(_) => {
                bail!("kernel links cannot pass futures, streams or error contexts yet")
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
    slots: Vec<Option<ResourceAny>>,
    free: Vec<u32>,
}

impl Handles {
    fn insert(&mut self, resource: ResourceAny) -> Result<u32> {
        if let Some(slot) = self.free.pop() {
            self.slots[slot as usize] = Some(resource);
            return Ok(slot);
        }
        if self.slots.len() >= MAX_HANDLES {
            return Err(format_err!("too many handles (at most {MAX_HANDLES})"));
        }
        self.slots.push(Some(resource));
        Ok(u32::try_from(self.slots.len() - 1)?)
    }

    fn get(&self, slot: u32) -> Option<ResourceAny> {
        *self.slots.get(slot as usize)?
    }

    fn take(&mut self, slot: u32) -> Option<ResourceAny> {
        let resource = self.slots.get_mut(slot as usize)?.take()?;
        self.free.push(slot);
        Some(resource)
    }

    fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    /// Take every resource out.
    fn drain(&mut self) -> impl Iterator<Item = ResourceAny> + '_ {
        self.free.clear();
        self.slots.drain(..).flatten()
    }
}
