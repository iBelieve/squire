//! The kernel heap, carved out of physical frames.
//!
//! Wasmtime allocates everything from here, linear memories included, so the
//! heap takes the largest free run of RAM, leaving some frames for
//! drivers' DMA memory. Do not allocate from interrupt handlers: the heap
//! lock is not interrupt safe.

use crate::frame::{self, FRAME_SIZE};
use linked_list_allocator::LockedHeap;

/// Frames left out of the heap for DMA memory (`devices.rs`). (Translation
/// tables come from a pool in the kernel image, see `mmu.rs`.)
const RESERVED_FRAMES: usize = (16 << 20) / FRAME_SIZE;

#[global_allocator]
static HEAP: LockedHeap = LockedHeap::empty();

pub fn init() {
    let (free, _) = frame::stats();
    let (start, frames) =
        frame::alloc_largest(free.saturating_sub(RESERVED_FRAMES)).expect("no memory for the kernel heap");
    let size = frames * FRAME_SIZE;
    // SAFETY: the frames were just allocated for the heap alone and are
    // never freed; they are identity mapped as normal memory.
    unsafe { HEAP.lock().init(start as *mut u8, size) };
    println!("heap: {} MiB at {start:#x}", size >> 20);
}
