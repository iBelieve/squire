//! Physical frame allocator.
//!
//! A [`FrameBitmap`] over all of RAM, one bit per 4 KiB frame. Frames
//! holding the kernel image, the device tree, the boot image and the bitmap
//! itself start out used.

use crate::dtb::Machine;
use core::ops::Range;
use spin::Mutex;
use squire_kernel::bitmap::FrameBitmap;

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
}

impl Frames {
    fn reserve(&mut self, range: Range<usize>) {
        let first = range.start.saturating_sub(self.base) / FRAME_SIZE;
        let end = align_up(range.end, FRAME_SIZE).saturating_sub(self.base) / FRAME_SIZE;
        self.bitmap.reserve(first, end);
    }
}

static FRAMES: Mutex<Option<Frames>> = Mutex::new(None);

pub fn init(machine: &Machine) {
    let base = align_up(machine.ram.start, FRAME_SIZE);
    let frames = (machine.ram.end - base) / FRAME_SIZE;
    let kernel = (&raw const __kernel_start as usize)..(&raw const __kernel_end as usize);

    // Put the bitmap in the first frame past the kernel, the DTB and the
    // boot image.
    let initrd_end = machine.initrd.as_ref().map_or(0, |r| r.end);
    let bitmap_start = align_up(kernel.end.max(machine.dtb.end).max(initrd_end), FRAME_SIZE);
    let word_count = FrameBitmap::words_needed(frames);
    let bitmap_end = bitmap_start + word_count * size_of::<u64>();
    assert!(bitmap_end <= machine.ram.end, "no room for the frame bitmap");
    // SAFETY: this memory is RAM past everything the boot loader loaded, and is
    // reserved below so nothing else is ever handed it.
    let words = unsafe { core::slice::from_raw_parts_mut(bitmap_start as *mut u64, word_count) };

    let mut state = Frames {
        base,
        storage: bitmap_start..bitmap_end,
        bitmap: FrameBitmap::new(words, frames),
    };
    state.reserve(machine.dtb.clone());
    state.reserve(kernel);
    if let Some(initrd) = &machine.initrd {
        state.reserve(initrd.clone());
    }
    state.reserve(bitmap_start..bitmap_end);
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
    with_frames(|f| (f.bitmap.free(), f.bitmap.frames()))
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

const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}
