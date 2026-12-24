//! WebAssembly's memories, linear memories and garbage-collected heaps, at
//! addresses of their own.
//!
//! Compiled code does not check that an access to a memory is inside it
//! (`squire_engine`'s settings say why). Instead, each linear memory, and
//! each store's GC heap, gets a *slot* in the upper half of the address space
//! ([`mmu::UPPER`]): 4 GiB, which is all that a 32-bit address or reference
//! can name, and a guard after them for what an access adds to it. Only what
//! the memory has grown to is mapped, a [`CHUNK`] at a time, to memory from
//! the kernel's heap. Any other access in the slot faults, and Wasmtime makes
//! a trap of it (`wasm.rs`, `wasm_fault`). Growing maps more chunks, so a
//! memory never moves and nothing is copied.
//!
//! Wasmtime still checks its own accesses: when it copies to and from a
//! linear memory, and when it collects garbage.

use crate::mmu;
use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use alloc::boxed::Box;
use alloc::vec::Vec;
use spin::Mutex;
use squire_engine::{MEMORY_GUARD, MEMORY_RESERVATION};
use squire_kernel::paging::PAGE_SIZE;
use squire_kernel::slots::Slots;
use squire_runtime::{MAX_INSTANCES, MAX_MEMORIES};
use wasmtime::{LinearMemory, MemoryCreator, MemoryKind, MemoryRequest, Result, bail, format_err};

const RESERVATION: usize = MEMORY_RESERVATION as usize;
const SLOT_SIZE: usize = RESERVATION + MEMORY_GUARD as usize;

/// How many memories there can be at once: 254.
const SLOTS: usize = mmu::UPPER_SIZE / SLOT_SIZE;

/// The most stores at once: the instances', init's, and those of the two
/// compilers, one of which may be starting again after a trap, before its old
/// store is gone.
const STORES: usize = MAX_INSTANCES + 4;

// Every store can have all the memories it may, and a GC heap, so one that
// uses many cannot keep another from starting.
const _: () = assert!(STORES * (MAX_MEMORIES + 1) <= SLOTS);

/// Which slots are taken, and what kind of memory is in each.
static TAKEN: Mutex<Slots<MemoryKind, SLOT_SIZE, SLOTS>> = Mutex::new(Slots::new());

/// Whether `va` is in the slot of a GC heap.
pub fn in_gc_heap(va: usize) -> bool {
    va >= mmu::UPPER && TAKEN.lock().at(va - mmu::UPPER) == Some(MemoryKind::GcHeap)
}

/// How much memory is mapped at a time: WebAssembly's page size, by
/// which Wasmtime grows it.
const CHUNK: usize = 64 << 10;

const CHUNK_LAYOUT: Layout = match Layout::from_size_align(CHUNK, PAGE_SIZE) {
    Ok(layout) => layout,
    Err(_) => panic!("a chunk is whole pages"),
};

/// A memory in its slot.
struct SlotMemory {
    slot: usize,
    /// The memory mapped from the slot's start on, [`CHUNK`] bytes each.
    chunks: Vec<*mut u8>,
    /// The memory's size, in bytes: at most what is mapped.
    size: usize,
}

// SAFETY: the chunks are this memory's alone.
unsafe impl Send for SlotMemory {}
// SAFETY: as above, and nothing changes through a shared reference.
unsafe impl Sync for SlotMemory {}

impl SlotMemory {
    fn new(kind: MemoryKind, size: usize) -> Result<SlotMemory> {
        let Some(slot) = TAKEN.lock().take(kind) else {
            bail!("too many WebAssembly memories (at most {SLOTS})");
        };
        // From here on, dropping it gives the slot back.
        let mut memory = SlotMemory {
            slot,
            chunks: Vec::new(),
            size: 0,
        };
        memory.grow_to(size)?;
        Ok(memory)
    }

    fn base(&self) -> usize {
        mmu::UPPER + self.slot * SLOT_SIZE
    }

    /// Map one more chunk, zeroed.
    fn add_chunk(&mut self) -> Result<()> {
        self.chunks.try_reserve(1)?;
        // SAFETY: a chunk is not of size zero.
        let chunk = unsafe { alloc_zeroed(CHUNK_LAYOUT) };
        if chunk.is_null() {
            bail!("out of memory");
        }
        let va = self.base() + self.chunks.len() * CHUNK;
        if let Err(e) = mmu::map_upper(va, chunk.addr(), CHUNK) {
            // SAFETY: allocated above, with this layout, and mapped nowhere.
            unsafe { dealloc(chunk, CHUNK_LAYOUT) };
            return Err(format_err!("cannot map WebAssembly memory: {e}"));
        }
        self.chunks.push(chunk);
        Ok(())
    }

    /// Unmap and free all chunks but the first `keep`.
    fn free_chunks(&mut self, keep: usize) {
        while self.chunks.len() > keep {
            let chunk = self.chunks.pop().expect("there are more than `keep`");
            let va = self.base() + self.chunks.len() * CHUNK;
            mmu::unmap_upper(va, CHUNK).expect("a memory's chunks are mapped");
            // SAFETY: allocated in `add_chunk` with this layout, and no
            // longer mapped in the slot.
            unsafe { dealloc(chunk, CHUNK_LAYOUT) };
        }
    }
}

impl Drop for SlotMemory {
    fn drop(&mut self) {
        self.free_chunks(0);
        TAKEN.lock().give_back(self.slot);
    }
}

// SAFETY: the first `size` bytes from the base are mapped, to zeroed memory
// that is this memory's alone. The base never changes, and nothing else in the
// slot is mapped but the rest of the last chunk.
unsafe impl LinearMemory for SlotMemory {
    fn byte_size(&self) -> usize {
        self.size
    }

    fn byte_capacity(&self) -> usize {
        RESERVATION
    }

    fn grow_to(&mut self, new_size: usize) -> Result<()> {
        if new_size > RESERVATION {
            bail!("a WebAssembly memory cannot grow to {new_size} bytes");
        }
        let before = self.chunks.len();
        while self.chunks.len() * CHUNK < new_size {
            if let Err(e) = self.add_chunk() {
                self.free_chunks(before);
                return Err(e);
            }
        }
        self.size = new_size;
        Ok(())
    }

    fn as_ptr(&self) -> *mut u8 {
        self.base() as *mut u8
    }
}

/// Makes the memories of every store.
pub struct Memories;

// SAFETY: a memory is zeroed, and has the addresses that Wasmtime asked to
// be reserved for it, unmapped past its size (to the end of a chunk: the
// accesses to a memory whose size is not whole chunks are checked).
unsafe impl MemoryCreator for Memories {
    fn new_memory(&self, request: &MemoryRequest<'_>) -> Result<Box<dyn LinearMemory>> {
        let (reserved, guard) = (request.reserved_size_in_bytes(), request.guard_size_in_bytes());
        assert!(reserved == RESERVATION && reserved + guard == SLOT_SIZE);
        Ok(Box::new(SlotMemory::new(request.kind(), request.minimum())?))
    }
}

/// Check that the MMU maps a memory as far as it has grown and no further,
/// and nothing once it is gone; that a memory finds its slot's old contents
/// gone; and that running out of slots is an error.
pub fn self_test() {
    let new = |kind| SlotMemory::new(kind, CHUNK);
    let mut memory = new(MemoryKind::LinearMemory).expect("no memory for a WebAssembly memory");
    let base = memory.base();
    // Each address, and whether the memory reaches it.
    let check = |mapped: [bool; 4]| {
        let places = [0, 2 * CHUNK - 1, 2 * CHUNK, SLOT_SIZE - 1];
        for (place, mapped) in places.into_iter().zip(mapped) {
            assert_eq!(mmu::is_writable(base + place), mapped, "memory at {place:#x}");
        }
    };
    check([true, false, false, false]);
    memory
        .grow_to(2 * CHUNK)
        .expect("no memory for a WebAssembly memory");
    check([true, true, false, false]);
    let last = (base + 2 * CHUNK - 8) as *mut u64;
    // SAFETY: the memory's last word, which is zeroed.
    unsafe {
        assert_eq!(last.read_volatile(), 0);
        last.write_volatile(7);
        assert_eq!((memory.chunks[1].add(CHUNK - 8) as *const u64).read_volatile(), 7);
    }
    assert!(!in_gc_heap(base));
    drop(memory);
    check([false; 4]);

    // The slot again, for a GC heap.
    let mut heap = new(MemoryKind::GcHeap).expect("no memory for a GC heap");
    assert_eq!(heap.base(), base);
    assert!(in_gc_heap(base) && in_gc_heap(base + SLOT_SIZE - 1) && !in_gc_heap(base + SLOT_SIZE));
    heap.grow_to(2 * CHUNK).expect("no memory for a GC heap");
    // SAFETY: as above.
    assert_eq!(unsafe { last.read_volatile() }, 0);
    drop(heap);

    // Empty ones, which take no memory but their slots.
    let all: Vec<_> = (0..SLOTS)
        .map(|_| SlotMemory::new(MemoryKind::LinearMemory, 0).expect("there is a slot left"))
        .collect();
    assert!(new(MemoryKind::LinearMemory).is_err());
    drop(all);
    check([false; 4]);
    println!("WebAssembly memories: ok, room for {SLOTS}");
}
