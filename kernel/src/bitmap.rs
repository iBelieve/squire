//! A bitmap of physical frames, one bit per frame, set when the frame is in
//! use. This is the core of the kernel's frame allocator (see `frame.rs`),
//! kept free of hardware details so it can be tested on the host.

pub struct FrameBitmap<'a> {
    words: &'a mut [u64],
    frames: usize,
    free: usize,
    /// Where the next search for free frames starts.
    hint: usize,
}

impl<'a> FrameBitmap<'a> {
    /// Number of `u64` words needed to track `frames` frames.
    pub const fn words_needed(frames: usize) -> usize {
        frames.div_ceil(64)
    }

    /// Track `frames` frames in `words`, all of them free.
    ///
    /// # Panics
    ///
    /// If `words` is shorter than [`Self::words_needed`].
    pub fn new(words: &'a mut [u64], frames: usize) -> Self {
        assert!(
            words.len() >= Self::words_needed(frames),
            "bitmap storage too small"
        );
        words.fill(0);
        // Bits past the last frame are never handed out.
        for frame in frames..words.len() * 64 {
            words[frame / 64] |= 1 << (frame % 64);
        }
        Self {
            words,
            frames,
            free: frames,
            hint: 0,
        }
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn free(&self) -> usize {
        self.free
    }

    pub fn is_used(&self, frame: usize) -> bool {
        self.words[frame / 64] & (1 << (frame % 64)) != 0
    }

    fn set(&mut self, frame: usize, used: bool) {
        if self.is_used(frame) != used {
            self.words[frame / 64] ^= 1 << (frame % 64);
            if used {
                self.free -= 1;
            } else {
                self.free += 1;
            }
        }
    }

    /// Mark frames `first..end` used, whether or not they already were.
    /// Frames past the end of the bitmap are ignored.
    pub fn reserve(&mut self, first: usize, end: usize) {
        for frame in first..end.min(self.frames) {
            self.set(frame, true);
        }
    }

    /// Find `count` free frames in a row, mark them used and return the
    /// index of the first.
    pub fn alloc(&mut self, count: usize) -> Option<usize> {
        if count == 0 || count > self.free {
            return None;
        }
        // Search from the hint to the end, then from the start to the hint
        // (plus enough overlap to find a run that crosses the hint).
        let wrap_end = (self.hint + count - 1).min(self.frames);
        for (from, to) in [(self.hint, self.frames), (0, wrap_end)] {
            let mut run = 0;
            for frame in from..to {
                if self.is_used(frame) {
                    run = 0;
                    continue;
                }
                run += 1;
                if run == count {
                    let first = frame + 1 - count;
                    for f in first..=frame {
                        self.set(f, true);
                    }
                    self.hint = frame + 1;
                    return Some(first);
                }
            }
        }
        None
    }

    /// Length of the longest run of free frames.
    pub fn largest_free_run(&self) -> usize {
        let (mut best, mut run) = (0, 0);
        for frame in 0..self.frames {
            if self.is_used(frame) {
                run = 0;
            } else {
                run += 1;
                best = best.max(run);
            }
        }
        best
    }

    /// Free `count` frames starting at `first`.
    ///
    /// # Panics
    ///
    /// If any of them is out of range or already free.
    pub fn dealloc(&mut self, first: usize, count: usize) {
        assert!(
            first + count <= self.frames,
            "frame {} out of range",
            first + count - 1
        );
        for frame in first..first + count {
            assert!(self.is_used(frame), "double free of frame {frame}");
            self.set(frame, false);
        }
        self.hint = self.hint.min(first);
    }
}

#[cfg(test)]
mod tests {
    use super::FrameBitmap;

    /// `bitmap!(b, n)` declares `b`, a bitmap of `n` frames backed by a
    /// local `Vec` (so Miri sees no leaks).
    macro_rules! bitmap {
        ($name:ident, $frames:expr) => {
            let mut words = vec![0; FrameBitmap::words_needed($frames)];
            #[allow(unused_mut)]
            let mut $name = FrameBitmap::new(&mut words, $frames);
        };
    }

    #[test]
    fn finds_the_largest_free_run() {
        bitmap!(b, 100);
        assert_eq!(b.largest_free_run(), 100);
        b.reserve(10, 20);
        b.reserve(60, 61);
        assert_eq!(b.largest_free_run(), 40);
        b.reserve(0, 100);
        assert_eq!(b.largest_free_run(), 0);
    }

    #[test]
    fn starts_all_free() {
        bitmap!(b, 100);
        assert_eq!(b.frames(), 100);
        assert_eq!(b.free(), 100);
        assert!((0..100).all(|f| !b.is_used(f)));
    }

    #[test]
    fn allocates_distinct_frames_until_full() {
        bitmap!(b, 70);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..70 {
            assert!(seen.insert(b.alloc(1).unwrap()));
        }
        assert_eq!(b.free(), 0);
        assert_eq!(b.alloc(1), None);
        assert!(seen.iter().all(|&f| f < 70));
    }

    #[test]
    fn never_hands_out_padding_bits() {
        // 65 frames need two words; bits 65..128 must stay unusable.
        bitmap!(b, 65);
        assert_eq!(b.alloc(65), Some(0));
        assert_eq!(b.alloc(1), None);
    }

    #[test]
    fn reserve_skips_reserved_frames() {
        bitmap!(b, 10);
        b.reserve(0, 4);
        b.reserve(2, 6); // overlapping reservations count once
        assert_eq!(b.free(), 4);
        assert_eq!(b.alloc(1), Some(6));
    }

    #[test]
    fn reserve_clamps_to_the_end() {
        bitmap!(b, 10);
        b.reserve(8, 1000);
        assert_eq!(b.free(), 8);
    }

    #[test]
    fn contiguous_allocation_skips_holes() {
        bitmap!(b, 16);
        b.reserve(3, 4);
        b.reserve(7, 8);
        // Free runs: 0..3, 4..7, 8..16. Searches continue from the last
        // allocation (next fit) and wrap around.
        assert_eq!(b.alloc(4), Some(8));
        assert_eq!(b.alloc(3), Some(12));
        assert_eq!(b.alloc(3), Some(0));
        assert_eq!(b.alloc(3), Some(4));
        assert_eq!(b.alloc(1), Some(15));
        assert_eq!(b.alloc(1), None);
    }

    #[test]
    fn dealloc_makes_frames_reusable() {
        bitmap!(b, 8);
        let first = b.alloc(8).unwrap();
        b.dealloc(first + 2, 3);
        assert_eq!(b.free(), 3);
        assert_eq!(b.alloc(3), Some(2));
        assert_eq!(b.free(), 0);
    }

    #[test]
    fn wraps_around_to_frames_skipped_earlier() {
        bitmap!(b, 8);
        b.reserve(2, 3);
        // Frames 0..2 are too short a run for 3, so the search moves past them.
        assert_eq!(b.alloc(3), Some(3));
        assert_eq!(b.alloc(2), Some(6));
        // Nothing left past the hint, so the search wraps to the start.
        assert_eq!(b.alloc(2), Some(0));
        assert_eq!(b.free(), 0);
    }

    #[test]
    fn zero_or_oversized_requests_fail() {
        bitmap!(b, 4);
        assert_eq!(b.alloc(0), None);
        assert_eq!(b.alloc(5), None);
        assert_eq!(b.free(), 4);
    }

    #[test]
    #[should_panic(expected = "double free")]
    fn double_free_panics() {
        bitmap!(b, 4);
        let f = b.alloc(1).unwrap();
        b.dealloc(f, 1);
        b.dealloc(f, 1);
    }

    #[test]
    #[should_panic(expected = "out of range")]
    fn out_of_range_free_panics() {
        bitmap!(b, 4);
        b.dealloc(3, 2);
    }

    #[test]
    #[should_panic(expected = "too small")]
    fn rejects_short_storage() {
        FrameBitmap::new(&mut [0], 65);
    }
}
