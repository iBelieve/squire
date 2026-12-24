//! Which slots of the upper half of the address space are taken, and by what.
//! Each holds one of WebAssembly's memories (see `memories.rs`).

/// `N` slots of `SIZE` bytes each, one after another from offset 0. A taken
/// slot has a `K`: what is in it.
pub struct Slots<K, const SIZE: usize, const N: usize>([Option<K>; N]);

impl<K: Copy, const SIZE: usize, const N: usize> Slots<K, SIZE, N> {
    /// All of them free.
    pub const fn new() -> Self {
        Slots([None; N])
    }

    /// Take a free slot for `what`, if there is one, and return its number.
    /// The lowest goes first, so that translation tables made for slots that
    /// were used before are used again.
    pub fn take(&mut self, what: K) -> Option<usize> {
        let slot = self.0.iter().position(Option::is_none)?;
        self.0[slot] = Some(what);
        Some(slot)
    }

    /// Give `slot` back.
    ///
    /// # Panics
    ///
    /// If it is not taken.
    pub fn give_back(&mut self, slot: usize) {
        assert!(self.0[slot].take().is_some(), "slot {slot} is not taken");
    }

    /// What has the slot that `offset` is in, if it is taken.
    pub fn at(&self, offset: usize) -> Option<K> {
        *self.0.get(offset / SIZE)?
    }
}

impl<K: Copy, const SIZE: usize, const N: usize> Default for Slots<K, SIZE, N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::Slots;

    #[test]
    fn takes_the_lowest_free_slot() {
        let mut slots = Slots::<char, 10, 3>::new();
        assert_eq!(slots.take('a'), Some(0));
        assert_eq!(slots.take('b'), Some(1));
        assert_eq!(slots.take('c'), Some(2));
        assert_eq!(slots.take('d'), None);
        slots.give_back(2);
        slots.give_back(0);
        assert_eq!(slots.take('e'), Some(0));
        assert_eq!(slots.take('f'), Some(2));
        assert_eq!(slots.take('g'), None);
    }

    #[test]
    fn knows_what_is_at_an_offset() {
        let mut slots = Slots::<char, 10, 3>::new();
        slots.take('a');
        slots.take('b');
        assert_eq!(slots.at(0), Some('a'));
        assert_eq!(slots.at(9), Some('a'));
        assert_eq!(slots.at(10), Some('b'));
        assert_eq!(slots.at(20), None);
        // Past the last slot.
        assert_eq!(slots.at(30), None);
        assert_eq!(slots.at(usize::MAX), None);
        slots.give_back(0);
        assert_eq!(slots.at(9), None);
    }

    #[test]
    #[should_panic(expected = "not taken")]
    fn a_slot_is_given_back_once() {
        let mut slots = Slots::<char, 10, 3>::new();
        slots.take('a');
        slots.give_back(0);
        slots.give_back(0);
    }
}
