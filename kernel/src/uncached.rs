//! Memory for the devices that do not see what is in the CPU's caches: those
//! behind the Raspberry Pi 4's PCI Express bridge. It is mapped without
//! caching ([`Machine::uncached`](squire_kernel::machine::Machine::uncached)),
//! so that what the CPU writes is there for the device, and the other way
//! round.

use crate::frame::FRAME_SIZE;
use core::cell::UnsafeCell;
use core::ops::Range;
use core::ptr::NonNull;
use spin::Mutex;
use squire_kernel::bitmap::FrameBitmap;
use squire_virtio::{Dma, Region};

/// How much there is: a block of the memory map.
pub const SIZE: usize = 2 << 20;
const FRAMES: usize = SIZE / FRAME_SIZE;

struct Words(UnsafeCell<[u64; FrameBitmap::words_needed(FRAMES)]>);

// SAFETY: only `init` uses it, once.
unsafe impl Sync for Words {}

static WORDS: Words = Words(UnsafeCell::new([0; FrameBitmap::words_needed(FRAMES)]));

/// Where it starts, and which frames are used.
static MEMORY: Mutex<Option<(usize, FrameBitmap<'static>)>> = Mutex::new(None);

/// Hand out `memory` from now on. Call once.
pub fn init(memory: &Range<usize>) {
    let mut state = MEMORY.lock();
    assert!(state.is_none() && memory.len() == SIZE);
    // SAFETY: only here, and only once.
    let words = unsafe { &mut *WORDS.0.get() };
    *state = Some((memory.start, FrameBitmap::new(words, FRAMES)));
}

/// The memory as a device's driver gets it.
pub struct UncachedDma;

// SAFETY: these frames are owned by nobody else until freed, contiguous, page
// aligned, and identity mapped without caching, so the CPU and devices see
// the same. They are zeroed here.
unsafe impl Dma for UncachedDma {
    fn alloc(&self, pages: usize) -> Option<Region> {
        let mut state = MEMORY.lock();
        let (base, frames) = state.as_mut()?;
        let phys = *base + frames.alloc(pages)? * FRAME_SIZE;
        let virt = NonNull::new(phys as *mut u8)?;
        // SAFETY: the frames were just allocated, for this alone.
        unsafe { virt.write_bytes(0, pages * FRAME_SIZE) };
        let phys = phys as u64;
        Some(Region { phys, virt, pages })
    }

    unsafe fn free(&self, region: Region) {
        let mut state = MEMORY.lock();
        let (base, frames) = state.as_mut().expect("it came from here");
        frames.dealloc((region.phys as usize - *base) / FRAME_SIZE, region.pages);
    }
}
