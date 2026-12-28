//! Buffers that instances share: `squire:shared/memory`.
//!
//! A buffer is the kernel's, not of any store. An instance that holds one
//! has a handle, whose number leads to it in the table of its store
//! ([`SharedBuffers`]). When a call passes one over a link, no byte moves:
//! the other store gets a handle of its own to the same buffer, for good, or
//! until the call is over if it was only lent. So a buffer outlives the
//! instance that made it, for as long as another one has it, and an instance
//! that traps takes nothing from those it shares a buffer with.
//!
//! The kernel's own `squire:shared/memory`, which the store's owner links,
//! finds a handle's buffer with [`Links::shared_buffers`](crate::Links::shared_buffers).

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Component, Resource, ResourceAny, ResourceType};
use wasmtime::{AsContextMut, Result, bail, format_err};

/// The interface that has the resource [`SharedBuffer`].
pub const MEMORY: &str = "squire:shared/memory@0.1.0";

/// The resource's name there, and in interfaces that `use` it.
const RESOURCE: &str = "shared-buffer";

/// The most buffers an instance may have handles to at a time.
pub const MAX_SHARED_BUFFERS: usize = 1 << 16;

/// Memory of the kernel's that instances have handles to.
pub struct SharedBuffer {
    bytes: spin::Mutex<Vec<u8>>,
    /// What it counts in, until the last handle is gone.
    _claim: Box<dyn Any + Send + Sync>,
}

impl SharedBuffer {
    /// A buffer of `size` bytes, all zero, or none if the kernel has no
    /// memory for it. `claim` is dropped with it.
    pub fn new(size: usize, claim: impl Send + Sync + 'static) -> Option<Self> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).ok()?;
        bytes.resize(size, 0);
        Some(SharedBuffer {
            bytes: spin::Mutex::new(bytes),
            _claim: Box::new(claim),
        })
    }

    /// How many bytes it has.
    pub fn size(&self) -> usize {
        self.bytes.lock().len()
    }

    /// Do `f` with the `len` bytes at `offset`. An error if it has fewer.
    pub fn with<R>(&self, offset: usize, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> Result<R> {
        let mut bytes = self.bytes.lock();
        let size = bytes.len();
        let part = offset.checked_add(len).and_then(|end| bytes.get_mut(offset..end));
        match part {
            Some(part) => Ok(f(part)),
            None => bail!("{len} bytes at {offset} are not all in a shared buffer of {size} bytes"),
        }
    }

    /// Whether `resource` is a handle to one.
    pub(crate) fn is(resource: &ResourceAny) -> bool {
        resource.ty() == Self::ty()
    }

    pub(crate) fn ty() -> ResourceType {
        ResourceType::host::<SharedBuffer>()
    }

    /// What the resource is among the types of `component`, if it imports
    /// it. An interface that `use`s it has the same type.
    pub(crate) fn ty_in(component: &Component) -> Option<ResourceType> {
        let engine = component.engine();
        let ty = component.component_type();
        let ComponentItem::ComponentInstance(memory) = ty.get_import(engine, MEMORY)?.ty else {
            return None;
        };
        let item = memory.get_export(engine, RESOURCE)?;
        match item.ty {
            ComponentItem::Resource(ty) => Some(ty),
            _ => None,
        }
    }
}

/// The buffers that one store has handles to, by the handles' numbers.
#[derive(Clone, Default)]
pub struct SharedBuffers(Arc<spin::Mutex<Table>>);

#[derive(Default)]
struct Table {
    slots: Vec<Option<Arc<SharedBuffer>>>,
    free: Vec<u32>,
}

impl SharedBuffers {
    /// A handle's number for `buffer`. An error if there are too many.
    pub fn insert(&self, buffer: Arc<SharedBuffer>) -> Result<u32> {
        let mut table = self.0.lock();
        if let Some(number) = table.free.pop() {
            table.slots[number as usize] = Some(buffer);
            return Ok(number);
        }
        if table.slots.len() >= MAX_SHARED_BUFFERS {
            bail!("too many shared buffers (at most {MAX_SHARED_BUFFERS})");
        }
        table.slots.push(Some(buffer));
        Ok(u32::try_from(table.slots.len() - 1)?)
    }

    /// The buffer with the number `number`.
    pub fn get(&self, number: u32) -> Result<Arc<SharedBuffer>> {
        let table = self.0.lock();
        let buffer = table.slots.get(number as usize).cloned().flatten();
        buffer.ok_or_else(|| format_err!("an unknown shared buffer"))
    }

    /// The buffer with the number `number`, which has no handle any more.
    pub fn take(&self, number: u32) -> Result<Arc<SharedBuffer>> {
        let mut table = self.0.lock();
        let buffer = table.slots.get_mut(number as usize).and_then(Option::take);
        let buffer = buffer.ok_or_else(|| format_err!("an unknown shared buffer"))?;
        table.free.push(number);
        Ok(buffer)
    }

    /// Take what `resource`, a handle in `store`, passes out of it.
    pub(crate) fn take_out(&self, store: impl AsContextMut, resource: ResourceAny) -> Result<Shared> {
        let handle = Resource::<SharedBuffer>::try_from_resource_any(resource, store)?;
        let owned = handle.owned();
        let buffer = match owned {
            true => self.take(handle.rep())?,
            false => self.get(handle.rep())?,
        };
        Ok(Shared { buffer, owned })
    }

    /// A handle in `store` for what `shared` passes; with what ends the loan
    /// when dropped, if it is lent.
    pub(crate) fn give(
        &self,
        store: impl AsContextMut,
        shared: Shared,
    ) -> Result<(ResourceAny, Option<Loan>)> {
        let number = self.insert(shared.buffer)?;
        if shared.owned {
            let handle = Resource::<SharedBuffer>::new_own(number);
            return Ok((handle.try_into_resource_any(store)?, None));
        }
        let loan = Loan {
            buffers: self.clone(),
            number,
        };
        let handle = Resource::<SharedBuffer>::new_borrow(number);
        Ok((handle.try_into_resource_any(store)?, Some(loan)))
    }
}

/// A buffer on its way over a link.
pub(crate) struct Shared {
    buffer: Arc<SharedBuffer>,
    /// Whether it is given for good, or lent for the call.
    owned: bool,
}

/// A buffer that a call lent to a store, until dropped.
pub(crate) struct Loan {
    buffers: SharedBuffers,
    number: u32,
}

impl Drop for Loan {
    fn drop(&mut self) {
        // (Its handle in the store is gone: a call cannot return before.)
        let _ = self.buffers.take(self.number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffer_goes_with_its_last_handle() {
        let claim = Arc::new(());
        let buffer = Arc::new(SharedBuffer::new(4, claim.clone()).unwrap());
        let (one, two) = (SharedBuffers::default(), SharedBuffers::default());
        let (a, b) = (one.insert(buffer.clone()).unwrap(), two.insert(buffer).unwrap());
        one.get(a).unwrap().with(1, 2, |part| part.fill(7)).unwrap();
        drop(one.take(a).unwrap());
        assert!(one.get(a).is_err() && one.take(a).is_err());
        let left = two.take(b).unwrap();
        assert_eq!(left.with(0, 4, |all| all.to_vec()).unwrap(), [0, 7, 7, 0]);
        assert_eq!(Arc::strong_count(&claim), 2);
        drop(left);
        assert_eq!(Arc::strong_count(&claim), 1);
    }

    #[test]
    fn a_part_has_to_be_in_the_buffer() {
        let buffer = SharedBuffer::new(4, ()).unwrap();
        assert!(buffer.with(4, 0, |_| ()).is_ok());
        assert!(buffer.with(3, 2, |_| ()).is_err());
        assert!(buffer.with(usize::MAX, 2, |_| ()).is_err());
        assert_eq!(buffer.size(), 4);
    }

    #[test]
    fn numbers_are_used_again_up_to_a_limit() {
        let buffer = Arc::new(SharedBuffer::new(0, ()).unwrap());
        let buffers = SharedBuffers::default();
        for number in 0..MAX_SHARED_BUFFERS {
            assert_eq!(buffers.insert(buffer.clone()).unwrap() as usize, number);
        }
        assert!(buffers.insert(buffer.clone()).is_err());
        buffers.take(7).unwrap();
        assert_eq!(buffers.insert(buffer).unwrap(), 7);
    }
}
