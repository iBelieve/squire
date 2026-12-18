//! Tables of what guests hold handles to, by the handles'
//! representation: init's components and instances, a driver's DMA
//! buffers.

use alloc::vec::Vec;
use wasmtime::Result;
use wasmtime::component::Resource;
use wasmtime::format_err;

/// What a guest holds handles to, by their representation.
pub(crate) struct Table<T> {
    slots: Vec<Option<T>>,
    free: Vec<u32>,
    max: usize,
}

impl<T: 'static> Table<T> {
    pub(crate) fn new(max: usize) -> Self {
        Table {
            slots: Vec::new(),
            free: Vec::new(),
            max,
        }
    }

    pub(crate) fn is_full(&self) -> bool {
        self.slots.len() - self.free.len() >= self.max
    }

    /// Insert `value`, for a handle to it (`Ok(Ok(handle))`, as the kernel
    /// interface's functions return it).
    pub(crate) fn insert<E>(&mut self, value: T) -> Result<Result<Resource<T>, E>> {
        self.push(value).map(Ok)
    }

    /// Insert `value`, for a handle to it.
    pub(crate) fn push(&mut self, value: T) -> Result<Resource<T>> {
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
        Ok(Resource::new_own(slot))
    }

    pub(crate) fn get(&self, handle: &Resource<T>) -> Result<&T> {
        self.slots
            .get(handle.rep() as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| format_err!("an unknown handle"))
    }

    pub(crate) fn get_mut(&mut self, handle: &Resource<T>) -> Result<&mut T> {
        self.slots
            .get_mut(handle.rep() as usize)
            .and_then(Option::as_mut)
            .ok_or_else(|| format_err!("an unknown handle"))
    }

    pub(crate) fn remove(&mut self, handle: &Resource<T>) -> Result<T> {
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
    use super::Table;
    use wasmtime::component::Resource;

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
