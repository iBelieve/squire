//! `squire:shared/memory`: buffers that components pass each other by handle.
//! How one crosses a link is in `squire-link`.

use crate::capabilities::squire::shared::memory;
use crate::{Budget, Guest};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use squire_link::SharedBuffer;
use wasmtime::component::Resource;
use wasmtime::{Result, format_err};

/// What a buffer takes of the budgets besides its bytes, so that empty ones
/// are not free.
const OVERHEAD: usize = 128;

/// What a buffer took of the budgets, given back when it is gone.
struct Claim {
    bytes: usize,
    /// Its maker's, and the one that all instances share.
    budgets: [Budget; 2],
}

impl Claim {
    fn new(bytes: usize, budgets: [Budget; 2]) -> Option<Claim> {
        let [own, shared] = &budgets;
        if !own.take(bytes) {
            return None;
        }
        if !shared.take(bytes) {
            own.give_back(bytes);
            return None;
        }
        Some(Claim { bytes, budgets })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.budgets
            .iter()
            .for_each(|budget| budget.give_back(self.bytes));
    }
}

impl memory::Host for Guest {
    fn allocate(&mut self, size: u32) -> Result<Result<Resource<SharedBuffer>, String>> {
        let bytes = size as usize;
        let budgets = [self.shared.clone(), self.limits.budget.clone()];
        let buffer = Claim::new(bytes + OVERHEAD, budgets).and_then(|claim| SharedBuffer::new(bytes, claim));
        let Some(buffer) = buffer else {
            return Ok(Err(format!("no memory for a shared buffer of {size} bytes")));
        };
        let number = self.links.shared_buffers().insert(Arc::new(buffer))?;
        Ok(Ok(Resource::new_own(number)))
    }
}

impl memory::HostSharedBuffer for Guest {
    fn size(&mut self, buffer: Resource<SharedBuffer>) -> Result<u32> {
        let buffer = self.links.shared_buffers().get(buffer.rep())?;
        Ok(u32::try_from(buffer.size())?)
    }

    fn read(&mut self, buffer: Resource<SharedBuffer>, offset: u32, len: u32) -> Result<Vec<u8>> {
        let buffer = self.links.shared_buffers().get(buffer.rep())?;
        // (No budget has this copy, so there may be no memory for it.)
        buffer.with(offset as usize, len as usize, |bytes| {
            let mut copy = Vec::new();
            copy.try_reserve_exact(bytes.len())
                .map_err(|_| format_err!("no memory to read {len} bytes of a shared buffer"))?;
            copy.extend_from_slice(bytes);
            Ok(copy)
        })?
    }

    fn write(&mut self, buffer: Resource<SharedBuffer>, offset: u32, bytes: Vec<u8>) -> Result<()> {
        let buffer = self.links.shared_buffers().get(buffer.rep())?;
        buffer.with(offset as usize, bytes.len(), |part| part.copy_from_slice(&bytes))
    }

    fn drop(&mut self, buffer: Resource<SharedBuffer>) -> Result<()> {
        self.links.shared_buffers().take(buffer.rep()).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::memory::{Host, HostSharedBuffer};
    use super::*;
    use crate::APP_MEMORY;
    use crate::instances::tests::Nothing;
    use core::sync::atomic::Ordering;
    use squire_sched::Scheduler;

    fn left(budget: &Budget) -> usize {
        budget.0.load(Ordering::Relaxed)
    }

    fn again(buffer: &Resource<SharedBuffer>) -> Resource<SharedBuffer> {
        Resource::new_borrow(buffer.rep())
    }

    #[test]
    fn buffers_count_for_their_maker_until_they_are_gone() {
        let scheduler = Scheduler::new(&Nothing);
        let budget = Budget::new(3 * APP_MEMORY);
        let new = |name| Guest::new(&Nothing, &scheduler.handle(), name, &budget);
        let (mut maker, mut other) = (new("maker"), new("other"));
        let size = 40 << 20;
        let buffer = maker.allocate(size).unwrap().unwrap();
        // Within the shared budget, but not the maker's own.
        assert!(maker.allocate(size).unwrap().is_err());
        assert_eq!(left(&budget), 3 * APP_MEMORY - size as usize - OVERHEAD);
        assert!(other.allocate(size).unwrap().is_ok());
        // The other holds it as the maker goes.
        let shared = maker.links.shared_buffers().get(buffer.rep()).unwrap();
        let held = other.links.shared_buffers().insert(shared).unwrap();
        let taken = 2 * (size as usize + OVERHEAD);
        drop(maker);
        assert_eq!(left(&budget), 3 * APP_MEMORY - taken);
        HostSharedBuffer::drop(&mut other, Resource::new_own(held)).unwrap();
        assert_eq!(left(&budget), 3 * APP_MEMORY - taken / 2);
        drop(other);
        assert_eq!(left(&budget), 3 * APP_MEMORY);
    }

    #[test]
    fn the_shared_budget_bounds_them_too() {
        let scheduler = Scheduler::new(&Nothing);
        let budget = Budget::new(1000);
        let mut guest = Guest::new(&Nothing, &scheduler.handle(), "guest", &budget);
        assert!(guest.allocate(1000).unwrap().is_err());
        assert_eq!((left(&budget), left(&guest.shared)), (1000, APP_MEMORY));
        assert!(guest.allocate(100).unwrap().is_ok());
    }

    #[test]
    fn bytes_outside_a_buffer_trap() {
        let scheduler = Scheduler::new(&Nothing);
        let mut guest = Guest::new(&Nothing, &scheduler.handle(), "guest", &Budget::new(1000));
        let buffer = guest.allocate(4).unwrap().unwrap();
        guest.write(again(&buffer), 1, [7, 8].into()).unwrap();
        assert_eq!(guest.read(again(&buffer), 0, 4).unwrap(), [0, 7, 8, 0]);
        assert_eq!(guest.size(again(&buffer)).unwrap(), 4);
        assert!(guest.write(again(&buffer), 3, [7, 8].into()).is_err());
        assert!(guest.read(again(&buffer), 0, 5).is_err());
        HostSharedBuffer::drop(&mut guest, again(&buffer)).unwrap();
        assert!(guest.size(buffer).is_err());
    }
}
