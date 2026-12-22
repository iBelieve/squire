//! Sorted sets of address ranges in fixed storage, for what the kernel
//! learns from the device tree before there is a heap: RAM, the memory in
//! it that is taken, and the registers of devices.

use core::ops::Range;

/// A set of addresses, as at most `N` ranges: sorted, and apart from each
/// other (ranges that touch are merged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranges<const N: usize> {
    items: [Range<usize>; N],
    len: usize,
}

impl<const N: usize> Default for Ranges<N> {
    fn default() -> Self {
        Ranges {
            items: [const { 0..0 }; N],
            len: 0,
        }
    }
}

impl<const N: usize> Ranges<N> {
    pub fn as_slice(&self) -> &[Range<usize>] {
        &self.items[..self.len]
    }

    /// Add `range`, merging it with those it overlaps or touches. Empty
    /// ranges add nothing.
    ///
    /// # Panics
    ///
    /// If the set would need more than `N` ranges.
    pub fn insert(&mut self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let first = self.as_slice().partition_point(|r| r.end < range.start);
        let last = self.as_slice().partition_point(|r| r.start <= range.end);
        if first == last {
            assert!(self.len < N, "more than {N} separate memory ranges");
            self.items[first..=self.len].rotate_right(1);
            self.items[first] = range;
            self.len += 1;
        } else {
            let merged = range.start.min(self.items[first].start)..range.end.max(self.items[last - 1].end);
            self.items[first] = merged;
            self.items[first + 1..self.len].rotate_left(last - first - 1);
            self.len -= last - first - 1;
        }
    }

    /// Take the addresses in `range` out.
    ///
    /// # Panics
    ///
    /// If that splits a range in two and the set would need more than `N`.
    pub fn remove(&mut self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let mut rest = Self::default();
        for r in self.as_slice() {
            rest.insert(r.start..r.end.min(range.start));
            rest.insert(r.start.max(range.end)..r.end);
        }
        *self = rest;
    }

    /// The lowest `len` bytes in the set, aligned to `align` (a power of
    /// two), that no range of `taken` overlaps.
    pub fn find_free<const M: usize>(
        &self,
        taken: &Ranges<M>,
        len: usize,
        align: usize,
    ) -> Option<Range<usize>> {
        self.as_slice().iter().find_map(|r| {
            let mut start = r.start.checked_next_multiple_of(align)?;
            for t in taken.as_slice() {
                if t.start < start.checked_add(len)? && t.end > start {
                    start = t.end.checked_next_multiple_of(align)?;
                }
            }
            let end = start.checked_add(len)?;
            (end <= r.end).then_some(start..end)
        })
    }
}

#[cfg(test)]
// Sets of one range are what these tests compare with.
#[expect(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    fn ranges(items: &[Range<usize>]) -> Ranges<4> {
        let mut set = Ranges::default();
        for r in items {
            set.insert(r.clone());
        }
        set
    }

    #[test]
    fn sorts_and_merges() {
        assert_eq!(
            ranges(&[40..50, 0..10, 20..30]).as_slice(),
            [0..10, 20..30, 40..50]
        );
        // Overlapping, touching, inside, around, and between two.
        assert_eq!(ranges(&[10..20, 15..30]).as_slice(), [10..30]);
        assert_eq!(ranges(&[10..20, 0..10]).as_slice(), [0..20]);
        assert_eq!(ranges(&[10..20, 12..13]).as_slice(), [10..20]);
        assert_eq!(ranges(&[10..20, 30..40, 0..50]).as_slice(), [0..50]);
        assert_eq!(
            ranges(&[0..5, 10..20, 30..40, 60..70, 20..30]).as_slice(),
            [0..5, 10..40, 60..70]
        );
        assert_eq!(ranges(&[7..7]).as_slice(), []);
    }

    #[test]
    #[should_panic(expected = "more than 4")]
    fn has_a_limit() {
        ranges(&[0..1, 2..3, 4..5, 6..7, 8..9]);
    }

    #[test]
    fn removes() {
        let mut set = ranges(&[0..10, 20..30]);
        set.remove(5..25);
        assert_eq!(set.as_slice(), [0..5, 25..30]);
        set.remove(26..27);
        assert_eq!(set.as_slice(), [0..5, 25..26, 27..30]);
        set.remove(0..5);
        assert_eq!(set.as_slice(), [25..26, 27..30]);
        set.remove(10..10);
        set.remove(40..50);
        assert_eq!(set.as_slice(), [25..26, 27..30]);
    }

    #[test]
    fn finds_free_memory() {
        let ram = ranges(&[0..100, 200..400]);
        let taken = ranges(&[0..8, 20..96, 210..250]);
        assert_eq!(ram.find_free(&taken, 8, 8), Some(8..16));
        assert_eq!(ram.find_free(&taken, 16, 1), Some(250..266));
        assert_eq!(ram.find_free(&taken, 10, 100), Some(200..210));
        assert_eq!(ram.find_free(&taken, 150, 1), Some(250..400));
        assert_eq!(ram.find_free(&taken, 151, 1), None);
        assert_eq!(ram.find_free(&taken, usize::MAX, 1), None);
    }
}
