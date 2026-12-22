//! Physical frame allocator.
//!
//! A [`FrameBitmap`] from the start of RAM to its end, one bit per 4 KiB
//! frame. Frames holding the kernel image, the device tree, the boot image,
//! what the firmware reserved and the bitmap itself start out used, and so
//! do the gaps between regions of RAM.

use core::ops::Range;
use spin::Mutex;
use squire_kernel::{bitmap::FrameBitmap, machine::Machine};

pub const FRAME_SIZE: usize = 4096;

unsafe extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

struct Frames {
    /// Physical address of frame 0.
    base: usize,
    /// Where the bitmap's own storage lives.
    storage: Range<usize>,
    bitmap: FrameBitmap<'static>,
    /// How many frames of RAM there are, gaps left out.
    total: usize,
}

impl Frames {
    fn reserve(&mut self, range: Range<usize>) {
        let first = range.start.saturating_sub(self.base) / FRAME_SIZE;
        let end = range.end.next_multiple_of(FRAME_SIZE).saturating_sub(self.base) / FRAME_SIZE;
        self.bitmap.reserve(first, end.min(self.bitmap.frames()));
    }
}

static FRAMES: Mutex<Option<Frames>> = Mutex::new(None);

pub fn init(machine: &Machine) {
    let ram = machine.ram.as_slice();
    let (base, end) = (ram[0].start, ram[ram.len() - 1].end);
    let frames = (end - base) / FRAME_SIZE;

    let mut taken = machine.reserved.clone();
    taken.insert((&raw const __kernel_start as usize)..(&raw const __kernel_end as usize));
    if base == 0 {
        // Address 0 is never handed out: it would make a null pointer.
        taken.insert(0..FRAME_SIZE);
    }
    let word_count = FrameBitmap::words_needed(frames);
    let storage = machine
        .ram
        .find_free(&taken, word_count * size_of::<u64>(), FRAME_SIZE)
        .expect("no room for the frame bitmap");
    // SAFETY: this memory is RAM that nothing the boot loader loaded or
    // reserved is in, and is reserved below so nothing else is ever handed it.
    let words = unsafe { core::slice::from_raw_parts_mut(storage.start as *mut u64, word_count) };

    let mut state = Frames {
        base,
        storage: storage.clone(),
        bitmap: FrameBitmap::new(words, frames),
        total: ram.iter().map(|r| r.len() / FRAME_SIZE).sum(),
    };
    // What lies between two regions of RAM is not memory.
    for gap in ram.windows(2) {
        state.reserve(gap[0].end..gap[1].start);
    }
    for range in taken.as_slice() {
        state.reserve(range.clone());
    }
    state.reserve(storage);
    *FRAMES.lock() = Some(state);
}

fn with_frames<T>(f: impl FnOnce(&mut Frames) -> T) -> T {
    f(FRAMES.lock().as_mut().expect("frame allocator not initialized"))
}

/// Allocate one frame, returning its physical address.
pub fn alloc() -> Option<usize> {
    alloc_contiguous(1)
}

/// Allocate `count` physically contiguous frames, returning the address of
/// the first.
pub fn alloc_contiguous(count: usize) -> Option<usize> {
    with_frames(|f| f.bitmap.alloc(count).map(|i| f.base + i * FRAME_SIZE))
}

/// Return `count` frames starting at `addr` to the allocator.
pub fn free(addr: usize, count: usize) {
    with_frames(|f| {
        assert!(
            addr.is_multiple_of(FRAME_SIZE) && addr >= f.base,
            "bad frame address {addr:#x}"
        );
        f.bitmap.dealloc((addr - f.base) / FRAME_SIZE, count);
    });
}

/// Allocate the largest physically contiguous run of frames that is at most
/// `max` frames long, returning its address and length in frames.
pub fn alloc_largest(max: usize) -> Option<(usize, usize)> {
    with_frames(|f| {
        let count = f.bitmap.largest_free_run().min(max);
        f.bitmap.alloc(count).map(|i| (f.base + i * FRAME_SIZE, count))
    })
}

/// The memory holding the frame bitmap itself.
pub fn bitmap_range() -> Range<usize> {
    with_frames(|f| f.storage.clone())
}

/// (free frames, total frames)
pub fn stats() -> (usize, usize) {
    with_frames(|f| (f.bitmap.free(), f.total))
}

/// A quick allocate/free round trip on the real allocator.
pub fn self_test() {
    let (before, _) = stats();
    let a = alloc().expect("out of frames");
    let b = alloc().expect("out of frames");
    assert_ne!(a, b);
    assert!(a.is_multiple_of(FRAME_SIZE));
    free(a, 1);
    free(b, 1);
    assert_eq!(stats().0, before);
}
