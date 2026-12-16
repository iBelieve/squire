//! The kernel heap, carved out of physical frames.
//!
//! The MMU is off, so physical addresses are used directly. Do not allocate
//! from interrupt handlers: the heap lock is not interrupt safe.

use crate::frame::{self, FRAME_SIZE};
use linked_list_allocator::LockedHeap;

const HEAP_SIZE: usize = 8 << 20;

#[global_allocator]
static HEAP: LockedHeap = LockedHeap::empty();

pub fn init() {
    let start = frame::alloc_contiguous(HEAP_SIZE / FRAME_SIZE).expect("no memory for the kernel heap");
    // SAFETY: the frames were just allocated for the heap alone and are
    // never freed; with the MMU off, their physical address is usable as is.
    unsafe { HEAP.lock().init(start as *mut u8, HEAP_SIZE) };
    println!("heap: {} MiB at {start:#x}", HEAP_SIZE >> 20);
}
