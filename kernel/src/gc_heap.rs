//! Memory for WebAssembly: garbage-collected heaps at addresses of their own,
//! and linear memories on the kernel's heap.
//!
//! Compiled code does not check that an access to the GC heap is inside it
//! (`squire_engine`'s settings say why). Instead, each store's GC heap gets a
//! *slot* in the upper half of the address space ([`mmu::UPPER`]): 4 GiB,
//! which is all that a 32-bit reference can name, and a guard after them for
//! what is added to a reference to reach a field. Only what the heap has
//! grown to is mapped, a [`CHUNK`] at a time, to memory from the kernel's
//! heap, but for its first [`GUARD`] bytes: a null reference is 0, and compiled
//! code finds out that a reference is null by reading through it. Any other
//! access in the slot faults too, and Wasmtime makes a trap of it (`wasm.rs`,
//! `wasm_fault`). Growing maps more chunks, so a heap never moves and nothing is
//! copied.
//!
//! Wasmtime still checks its own accesses to a GC heap, when it collects.

use crate::mmu;
use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use alloc::boxed::Box;
use alloc::vec::Vec;
use spin::Mutex;
use squire_engine::{GC_HEAP_GUARD, GC_HEAP_RESERVATION, LINEAR_MEMORY_SPARE};
use squire_kernel::paging::{PAGE_SIZE, VA_BITS};
use wasmtime::{LinearMemory, MemoryCreator, MemoryKind, MemoryRequest, Result, bail, format_err};

const RESERVATION: usize = GC_HEAP_RESERVATION as usize;
const SLOT_SIZE: usize = RESERVATION + GC_HEAP_GUARD as usize;

/// How many GC heaps there can be at once: 127. Every store that runs GC code
/// has one, and the runtime allows far fewer instances
/// (`squire_runtime::instances::MAX_INSTANCES`).
const SLOTS: usize = (1 << VA_BITS) / SLOT_SIZE;

/// Which slots are taken, a bit each. The lowest free one goes first, so the
/// translation tables of slots used before are used again.
static TAKEN: Mutex<u128> = Mutex::new(0);

const _: () = assert!(SLOTS < u128::BITS as usize);

/// How much memory a GC heap gets at a time: WebAssembly's page size, by
/// which Wasmtime grows it.
const CHUNK: usize = 64 << 10;

const CHUNK_LAYOUT: Layout = match Layout::from_size_align(CHUNK, PAGE_SIZE) {
    Ok(layout) => layout,
    Err(_) => panic!("a chunk is whole pages"),
};

/// How many bytes at the start of a GC heap are part of it and never mapped, as
/// `Config::gc_heap_null_guard` has it.
const GUARD: usize = 64 << 10;

/// A GC heap in its slot.
struct GcHeap {
    slot: usize,
    /// The memory mapped from [`GUARD`] bytes after the slot's start on,
    /// [`CHUNK`] bytes each.
    chunks: Vec<*mut u8>,
    /// The heap's size, in bytes: at most what is mapped.
    size: usize,
}

// SAFETY: the chunks are this heap's alone.
unsafe impl Send for GcHeap {}
// SAFETY: as above, and nothing changes through a shared reference.
unsafe impl Sync for GcHeap {}

impl GcHeap {
    fn new(size: usize) -> Result<GcHeap> {
        let slot = {
            let mut taken = TAKEN.lock();
            let slot = taken.trailing_ones() as usize;
            if slot >= SLOTS {
                bail!("too many garbage-collected heaps (at most {SLOTS})");
            }
            *taken |= 1 << slot;
            slot
        };
        // From here on, dropping it gives the slot back.
        let mut heap = GcHeap {
            slot,
            chunks: Vec::new(),
            size: 0,
        };
        heap.grow_to(size)?;
        Ok(heap)
    }

    fn base(&self) -> usize {
        mmu::UPPER + self.slot * SLOT_SIZE
    }

    /// Where the chunk with this number goes.
    fn chunk_at(&self, number: usize) -> usize {
        self.base() + GUARD + number * CHUNK
    }

    /// Map one more chunk, zeroed.
    fn add_chunk(&mut self) -> Result<()> {
        self.chunks.try_reserve(1)?;
        // SAFETY: a chunk is not of size zero.
        let chunk = unsafe { alloc_zeroed(CHUNK_LAYOUT) };
        if chunk.is_null() {
            bail!("out of memory");
        }
        let va = self.chunk_at(self.chunks.len());
        if let Err(e) = mmu::map_upper(va, chunk.addr(), CHUNK) {
            // SAFETY: allocated above, with this layout, and mapped nowhere.
            unsafe { dealloc(chunk, CHUNK_LAYOUT) };
            return Err(format_err!("cannot map memory for a GC heap: {e}"));
        }
        self.chunks.push(chunk);
        Ok(())
    }

    /// Unmap and free all chunks but the first `keep`.
    fn free_chunks(&mut self, keep: usize) {
        while self.chunks.len() > keep {
            let chunk = self.chunks.pop().expect("there are more than `keep`");
            let va = self.chunk_at(self.chunks.len());
            mmu::unmap_upper(va, CHUNK).expect("a GC heap's chunks are mapped");
            // SAFETY: allocated in `add_chunk` with this layout, and no
            // longer mapped in the slot.
            unsafe { dealloc(chunk, CHUNK_LAYOUT) };
        }
    }
}

impl Drop for GcHeap {
    fn drop(&mut self) {
        self.free_chunks(0);
        *TAKEN.lock() &= !(1 << self.slot);
    }
}

// SAFETY: the first `size` bytes from the base are mapped, but for those that
// Wasmtime leaves alone, to zeroed memory that is this heap's alone. The base
// never changes, and nothing else in the slot is mapped but the rest of the
// last chunk.
unsafe impl LinearMemory for GcHeap {
    fn byte_size(&self) -> usize {
        self.size
    }

    fn byte_capacity(&self) -> usize {
        RESERVATION
    }

    fn grow_to(&mut self, new_size: usize) -> Result<()> {
        if new_size > RESERVATION {
            bail!("a GC heap cannot grow to {new_size} bytes");
        }
        let before = self.chunks.len();
        while GUARD + self.chunks.len() * CHUNK < new_size {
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

/// A linear memory: an allocation on the kernel's heap, which moves when it
/// outgrows its place.
struct HeapMemory {
    /// 16 bytes each, for their alignment.
    storage: Vec<u128>,
    size: usize,
}

impl HeapMemory {
    fn new(size: usize) -> Result<HeapMemory> {
        let spare = LINEAR_MEMORY_SPARE as usize;
        let Some(capacity) = size.checked_add(spare) else {
            bail!("a linear memory cannot have {size} bytes");
        };
        let mut memory = HeapMemory {
            storage: Vec::new(),
            size: 0,
        };
        memory.storage.try_reserve_exact(capacity.div_ceil(16))?;
        memory.grow_to(size)?;
        Ok(memory)
    }
}

// SAFETY: `storage` holds at least `size` bytes, zeroed as they are added,
// and moves only when it grows past its capacity.
unsafe impl LinearMemory for HeapMemory {
    fn byte_size(&self) -> usize {
        self.size
    }

    fn byte_capacity(&self) -> usize {
        self.storage.capacity() * 16
    }

    fn grow_to(&mut self, new_size: usize) -> Result<()> {
        let len = new_size.div_ceil(16);
        if len > self.storage.len() {
            self.storage.try_reserve(len - self.storage.len())?;
            self.storage.resize(len, 0);
        }
        self.size = new_size;
        Ok(())
    }

    fn as_ptr(&self) -> *mut u8 {
        self.storage.as_ptr().cast_mut().cast()
    }
}

/// Makes the memories of every store.
pub struct Memories;

// SAFETY: both kinds of memory are zeroed, and a GC heap has the addresses
// that Wasmtime asked to be reserved for it, unmapped past its size.
unsafe impl MemoryCreator for Memories {
    fn new_memory(&self, request: &MemoryRequest<'_>) -> Result<Box<dyn LinearMemory>> {
        let (reserved, guard) = (request.reserved_size_in_bytes(), request.guard_size_in_bytes());
        if request.kind() == MemoryKind::GcHeap {
            assert!(reserved == RESERVATION && reserved + guard == SLOT_SIZE);
            Ok(Box::new(GcHeap::new(request.minimum())?))
        } else {
            assert!(reserved == 0 && guard == 0);
            Ok(Box::new(HeapMemory::new(request.minimum())?))
        }
    }
}

/// Check that the MMU maps a GC heap as far as it has grown and no further,
/// and nothing once it is gone.
pub fn self_test() {
    let mut heap = GcHeap::new(GUARD + CHUNK).expect("no memory for a GC heap");
    let base = heap.base();
    // Each address, and whether the heap reaches it.
    let check = |mapped: [bool; 5]| {
        let places = [
            GUARD - 1,
            GUARD,
            GUARD + 2 * CHUNK - 1,
            GUARD + 2 * CHUNK,
            SLOT_SIZE - 1,
        ];
        for (place, mapped) in places.into_iter().zip(mapped) {
            assert_eq!(mmu::is_writable(base + place), mapped, "GC heap at {place:#x}");
        }
    };
    check([false, true, false, false, false]);
    heap.grow_to(GUARD + 2 * CHUNK).expect("no memory for a GC heap");
    check([false, true, true, false, false]);
    // SAFETY: the heap's first and last words, which are zeroed.
    unsafe {
        let last = (base + GUARD + 2 * CHUNK - 8) as *mut u64;
        assert_eq!(last.read_volatile(), 0);
        last.write_volatile(7);
        assert_eq!((heap.chunks[1].add(CHUNK - 8) as *const u64).read_volatile(), 7);
    }
    drop(heap);
    check([false; 5]);
    println!("GC heaps: ok, room for {SLOTS}");
}
