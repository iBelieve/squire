//! Resources that a call passes on: they are in neither the caller nor the
//! callee, but in a third instance that both are linked to.
//!
//! An interface can `use` a resource of another one, which the callee does
//! not make but imports itself: a service may be given a folder of the store,
//! say. Such a resource stays where it is. The caller's handle to it goes, and
//! the callee gets one of its own among its [`Links`]; in results, it goes the
//! other way. Both have to be linked to the same provider of it, which
//! [`Links::link`] checks.
//!
//! They can only be given for good, not lent: linking a function that borrows
//! one is an error.

use crate::{Callee, Cleanups, GetLinks, Held, Links, ProviderId, discard_later, for_each_resource};
use alloc::sync::Arc;
use alloc::vec::Vec;
use squire_sched::Handle;
use wasmtime::component::{ResourceAny, ResourceDynamic, ResourceType, Val};
use wasmtime::{AsContextMut, Result, StoreContextMut, bail, format_err};

/// The callees that a resource which a callee passes on can be in, each with
/// the resource's number there.
pub(crate) type Origins<U> = Vec<(Arc<Callee<U>>, usize)>;

/// A resource on its way from one store's links to another's. If it does not
/// get there, it drops.
pub(crate) struct Passed<U: Send + 'static> {
    /// Which of the resources in the call's values it is.
    index: usize,
    /// Its type's number in the callee that passes it, or that it is passed to.
    number: usize,
    /// The callee it is in.
    provider: Arc<Callee<U>>,
    /// With the generation of the instance that made it. None once it is there.
    resource: Option<(ResourceAny, u64)>,
    scheduler: Handle,
    cleanups: Cleanups,
}

impl<U: Send + 'static> Drop for Passed<U> {
    fn drop(&mut self) {
        if let Some(resource) = self.resource.take() {
            discard_later(&self.provider, &self.scheduler, &self.cleanups, [resource].into());
        }
    }
}

/// Call `f` on every resource in `values` that is the callee's own, and not
/// one of `passed`.
pub(crate) fn for_each_own<U: Send + 'static>(
    values: &mut [Val],
    passed: &[Passed<U>],
    f: &mut dyn FnMut(&mut ResourceAny) -> Result<()>,
) -> Result<()> {
    let mut index = 0;
    for_each_resource(values, &mut |resource| {
        index += 1;
        match passed.iter().any(|passed| passed.index == index - 1) {
            true => Ok(()),
            false => f(resource),
        }
    })
}

impl<U: Send + 'static> Links<U> {
    /// The callees that the instance's resources of the type `ty` can be in,
    /// if it imports that through its links.
    pub(crate) fn origins(&self, ty: ResourceType) -> Option<Origins<U>> {
        let known = self.stand_ins.iter().find(|known| known.ty == ty)?;
        let origin = |id: &ProviderId| {
            let provider = &self.providers[id.0];
            let mut types = provider.types.iter();
            let &(number, _) = types.find(|&&(_, stand_in)| stand_in == known.number)?;
            Some((provider.callee.clone(), number))
        };
        Some(known.providers.iter().filter_map(origin).collect())
    }

    /// The number that the callee `provider` has for the type of what is
    /// `held`, if that is a resource it passes on.
    pub(crate) fn passed_on(&self, provider: ProviderId, held: &Held) -> Option<usize> {
        if held.provider == provider {
            return None;
        }
        let provider = &self.providers[provider.0];
        let mut types = provider.types.iter();
        let found = types.find(|&&(number, stand_in)| {
            stand_in == held.stand_in && provider.callee.origins[number].is_some()
        });
        found.map(|&(number, _)| number)
    }

    /// What is `held`, no more, on its way as the resource `index` in a call's
    /// values, of the type with the callee's number `number`.
    pub(crate) fn pass(&self, held: Held, index: usize, number: usize) -> Passed<U> {
        Passed {
            index,
            number,
            provider: self.providers[held.provider.0].callee.clone(),
            resource: held.resource,
            scheduler: self.scheduler.clone(),
            cleanups: self.cleanups.clone(),
        }
    }

    /// Hold what is `passed`, as a resource that `stand_in` stands in for.
    fn receive(&mut self, passed: &mut Passed<U>, stand_in: u32) -> Result<ResourceDynamic> {
        let provider = self
            .providers
            .iter()
            .position(|provider| Arc::ptr_eq(&provider.callee, &passed.provider))
            .map(ProviderId);
        let mut known = self.stand_ins.iter();
        let known = known.find(|known| known.number == stand_in);
        let Some(provider) = provider.filter(|id| known.is_some_and(|known| known.providers.contains(id)))
        else {
            bail!("it was given a resource of another provider");
        };
        let slot = self.handles.insert(Held {
            provider,
            resource: passed.resource,
            stand_in,
        })?;
        passed.resource = None;
        Ok(ResourceDynamic::new_own(slot, stand_in))
    }
}

/// Take the resources in `values`, which a callee returned, that it holds
/// through its links out of them. `types` are its resource types, by number.
pub(crate) fn take_out<U: Send + 'static>(
    mut store: StoreContextMut<'_, U>,
    links: Option<GetLinks<U>>,
    types: &[ResourceType],
    values: &mut [Val],
) -> Result<Vec<Passed<U>>> {
    let mut all = Vec::new();
    let Some(links) = links else {
        return Ok(all);
    };
    let mut index = 0;
    for_each_resource(values, &mut |resource| {
        index += 1;
        let of_type = |stand_in: u32| resource.ty() == ResourceType::host_dynamic(stand_in);
        let known = &links(store.data_mut()).stand_ins;
        if !known.iter().any(|known| of_type(known.number)) {
            return Ok(());
        }
        let number = types.iter().position(|&ty| ty == resource.ty());
        let handle = ResourceDynamic::try_from_resource_any(*resource, &mut store)?;
        let links = links(store.data_mut());
        let held = links.handles.take(handle.rep());
        let (Some(held), Some(number)) = (held, number) else {
            bail!("it returned an unknown handle");
        };
        all.push(links.pass(held, index - 1, number));
        Ok(())
    })?;
    Ok(all)
}

/// Put handles in the `store` that `links` are for in the place of what is
/// `passed` in `values`. `stand_in` finds the number of the host resource type
/// that stands in there for the one with a callee's number.
pub(crate) fn give<T: 'static, U: Send + 'static>(
    mut store: StoreContextMut<'_, T>,
    links: impl Fn(&mut T) -> &mut Links<U>,
    values: &mut [Val],
    mut passed: Vec<Passed<U>>,
    stand_in: impl Fn(&Links<U>, usize) -> Option<u32>,
) -> Result<()> {
    if passed.is_empty() {
        return Ok(());
    }
    let mut handles = Vec::with_capacity(passed.len());
    let received = passed.iter_mut().try_for_each(|passed| {
        let links = links(store.data_mut());
        let stand_in = stand_in(links, passed.number).ok_or_else(|| format_err!("an unknown resource"))?;
        handles.push((passed.index, links.receive(passed, stand_in)?));
        Ok(())
    });
    if let Err(e) = received {
        let links = links(store.data_mut());
        let held = handles
            .iter()
            .filter_map(|(_, handle)| links.handles.take(handle.rep()))
            .collect();
        links.drop_all(held);
        return Err(e);
    }
    let mut handles = handles.into_iter().peekable();
    let mut index = 0;
    for_each_resource(values, &mut |resource| {
        if let Some((_, handle)) = handles.next_if(|&(at, _)| at == index) {
            *resource = handle.try_into_resource_any(store.as_context_mut())?;
        }
        index += 1;
        Ok(())
    })
}

/// [`give`], to the callee whose store it is: `types` are its resource types,
/// by number.
pub(crate) fn give_callee<U: Send + 'static>(
    store: StoreContextMut<'_, U>,
    links: Option<GetLinks<U>>,
    types: &[ResourceType],
    values: &mut [Val],
    passed: Vec<Passed<U>>,
) -> Result<()> {
    let Some(links) = links else {
        // (What it cannot hold, it does not pass on.)
        return Ok(());
    };
    give(store, links, values, passed, |links, number| {
        let mut known = links.stand_ins.iter().map(|known| known.number);
        known.find(|&stand_in| ResourceType::host_dynamic(stand_in) == types[number])
    })
}
