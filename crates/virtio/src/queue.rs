//! Split virtqueues whose rings the kernel owns (virtio 1.2, section 2.7).
//!
//! The descriptor table, the available ring and the used ring sit in one
//! [`Region`] of DMA memory, which only this module writes. Which
//! descriptors are free, and which buffers each chain in flight holds, are
//! kept in ordinary kernel memory: nothing the device writes is trusted to
//! say which memory is whose. A used-ring entry naming a chain that is not
//! in flight is an error, not a reason to free anything.

use crate::PAGE_SIZE;
use crate::dma::{Buffer, Dma, Region};
use alloc::vec::Vec;
use core::fmt;
use core::ptr::NonNull;
use core::sync::atomic::{Ordering, fence};

/// The largest queue the kernel sets up.
pub const MAX_QUEUE_SIZE: u16 = 256;

/// One buffer of a chain, as a driver submits it.
#[derive(Debug)]
pub struct Part {
    pub buffer: Buffer,
    /// How many of its bytes the device uses, from its start.
    pub len: u32,
    /// Whether the device writes them (otherwise it reads them).
    pub device_writes: bool,
}

/// A chain the device is done with.
#[derive(Debug)]
pub struct Used {
    /// What [`Queue::submit`] returned for it.
    pub token: u16,
    /// How many bytes the device wrote into its device-writable parts.
    pub written: u32,
    /// Its buffers, in the order they were submitted.
    pub buffers: Vec<Buffer>,
}

/// Why a chain was refused. The chain's buffers come back with it.
#[derive(Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// It has no parts.
    Empty,
    /// Part `part` is 0 bytes, or longer than its buffer.
    BadLength { part: usize, len: u32, size: u32 },
    /// Part `part` is read by the device but comes after one it writes.
    ReadAfterWrite { part: usize },
    /// It has more parts than the queue has room for.
    NoRoom { parts: usize, room: usize },
    /// A GPU's chain whose first part is not a request for the device to
    /// read (a header's worth of bytes at least).
    NoRequest,
    /// A GPU's request that only the kernel may make, or that the kernel
    /// does not allow at all (see [`crate::gpu`]).
    Forbidden { queue: usize, command: u32 },
    /// A GPU's control queue, while the kernel's own request is on it.
    Busy,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SubmitError::Empty => write!(f, "a chain needs at least one buffer"),
            SubmitError::BadLength { part, len, size } => write!(
                f,
                "part {part} of the chain uses {len} bytes of a {size}-byte buffer (1 to its size)"
            ),
            SubmitError::ReadAfterWrite { part } => write!(
                f,
                "part {part} of the chain is for the device to read, after one it writes"
            ),
            SubmitError::NoRoom { parts, room } => {
                write!(f, "a chain of {parts} buffers, with room for {room}")
            }
            SubmitError::NoRequest => write!(
                f,
                "a GPU's chain starts with a request for the device to read, of {} bytes or more",
                crate::gpu::HEADER
            ),
            SubmitError::Forbidden { queue, command } => {
                write!(
                    f,
                    "request {command:#06x} on queue {queue} is not one a GPU's driver may make"
                )
            }
            SubmitError::Busy => write!(f, "the kernel is attaching memory on that queue"),
        }
    }
}

/// The device put something in the used ring that was never in flight.
#[derive(Debug, PartialEq, Eq)]
pub struct DeviceError {
    pub id: u32,
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the device returned descriptor {}, which was not in flight",
            self.id
        )
    }
}

// Descriptor flags.
const NEXT: u16 = 1;
const WRITE: u16 = 2;

/// Bytes per descriptor: address (8), length (4), flags (2), next (2).
const DESCRIPTOR: usize = 16;

/// Where each ring sits in the region, for a queue of `size`.
struct Layout {
    avail: usize,
    used: usize,
    len: usize,
}

impl Layout {
    fn new(size: u16) -> Layout {
        let size = usize::from(size);
        // flags, idx, ring[size], used_event.
        let avail = DESCRIPTOR * size;
        let avail_len = 2 + 2 + 2 * size + 2;
        // The used ring is 4-byte aligned: flags, idx, ring[size] of
        // (id: u32, len: u32), avail_event.
        let used = (avail + avail_len).next_multiple_of(4);
        let used_len = 2 + 2 + 8 * size + 2;
        Layout {
            avail,
            used,
            len: used + used_len,
        }
    }
}

/// A chain in flight: its descriptors and its buffers.
struct Chain {
    descriptors: Vec<u16>,
    buffers: Vec<Buffer>,
    /// Bytes the device may write: the most it can claim it wrote.
    writable: u32,
}

/// A split virtqueue in DMA memory, with the kernel's own record of what
/// is in flight.
pub struct Queue {
    ring: Region,
    dma: &'static dyn Dma,
    size: u16,
    layout: Layout,
    /// Descriptors no chain uses.
    free: Vec<u16>,
    /// The chains in flight, by head descriptor.
    chains: Vec<Option<Chain>>,
    /// The next available ring index to fill (wraps).
    avail_idx: u16,
    /// The next used ring index to read (wraps).
    used_idx: u16,
}

// SAFETY: the queue owns its ring region and buffers; nothing else
// reaches them through the CPU.
unsafe impl Send for Queue {}

// SAFETY: through `&Queue` it only reads its own bookkeeping; writing the
// rings takes `&mut`.
unsafe impl Sync for Queue {}

impl Queue {
    /// A queue of `size` descriptors (a power of two, at most
    /// [`MAX_QUEUE_SIZE`]), with its rings in memory from `dma`. `None` if
    /// the size is wrong or there is no memory.
    pub(crate) fn new(dma: &'static dyn Dma, size: u16) -> Option<Queue> {
        if !size.is_power_of_two() || size > MAX_QUEUE_SIZE {
            return None;
        }
        let layout = Layout::new(size);
        let ring = dma.alloc(layout.len.div_ceil(PAGE_SIZE))?;
        Some(Queue {
            ring,
            dma,
            size,
            layout,
            free: (0..size).rev().collect(),
            chains: (0..size).map(|_| None).collect(),
            avail_idx: 0,
            used_idx: 0,
        })
    }

    /// How many descriptors it has.
    pub fn size(&self) -> u16 {
        self.size
    }

    /// How many more buffers it can take now.
    pub fn room(&self) -> usize {
        self.free.len()
    }

    /// Whether any chain is in flight.
    pub fn in_flight(&self) -> usize {
        self.chains.iter().filter(|c| c.is_some()).count()
    }

    /// The device addresses of its descriptor table, available ring and
    /// used ring, for the transport.
    pub(crate) fn addresses(&self) -> (u64, u64, u64) {
        let base = self.ring.phys;
        (
            base,
            base + self.layout.avail as u64,
            base + self.layout.used as u64,
        )
    }

    /// A pointer to the `T` at byte `offset` of the ring region.
    fn at<T>(&self, offset: usize) -> NonNull<T> {
        debug_assert!(offset + size_of::<T>() <= self.layout.len && offset.is_multiple_of(align_of::<T>()));
        // SAFETY: in the region (callers compute offsets from the layout).
        unsafe { self.ring.virt.add(offset).cast() }
    }

    fn write<T>(&self, offset: usize, value: T) {
        // SAFETY: an aligned field of the rings, which only this queue
        // writes from the CPU. Volatile, because the device reads it.
        unsafe { self.at::<T>(offset).write_volatile(value) }
    }

    fn read<T>(&self, offset: usize) -> T {
        // SAFETY: an aligned field of the rings; volatile, because the
        // device writes it.
        unsafe { self.at::<T>(offset).read_volatile() }
    }

    /// Give the device `chain`: write its descriptors and put its head in
    /// the available ring. Returns the chain's token (its head
    /// descriptor). The caller then notifies the device. A refused chain
    /// comes back whole.
    pub(crate) fn submit(&mut self, chain: Vec<Part>) -> Result<u16, (SubmitError, Vec<Part>)> {
        if let Err(e) = self.check(&chain) {
            return Err((e, chain));
        }
        let mut descriptors = Vec::with_capacity(chain.len());
        let mut buffers = Vec::with_capacity(chain.len());
        let mut writable = 0u32;
        // Take descriptors first, so each knows the next.
        for _ in 0..chain.len() {
            descriptors.push(self.free.pop().expect("room was checked"));
        }
        for (i, part) in chain.into_iter().enumerate() {
            let at = DESCRIPTOR * usize::from(descriptors[i]);
            let mut flags = 0;
            if part.device_writes {
                flags |= WRITE;
                writable += part.len;
            }
            let next = match descriptors.get(i + 1) {
                Some(&next) => {
                    flags |= NEXT;
                    next
                }
                None => 0,
            };
            // The address is the kernel's own, from the buffer: the driver
            // only ever named the buffer.
            self.write(at, part.buffer.phys());
            self.write(at + 8, part.len);
            self.write(at + 12, flags);
            self.write(at + 14, next);
            buffers.push(part.buffer);
        }
        let head = descriptors[0];
        self.chains[usize::from(head)] = Some(Chain {
            descriptors,
            buffers,
            writable,
        });
        let slot = usize::from(self.avail_idx % self.size);
        self.write(self.layout.avail + 4 + 2 * slot, head);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        // The device must see the descriptors and the ring entry before
        // the new index.
        fence(Ordering::Release);
        self.write(self.layout.avail + 2, self.avail_idx);
        // And the index before it is notified.
        fence(Ordering::SeqCst);
        Ok(head)
    }

    /// Why `chain` cannot go in, if it cannot.
    fn check(&self, chain: &[Part]) -> Result<(), SubmitError> {
        if chain.is_empty() {
            return Err(SubmitError::Empty);
        }
        if chain.len() > self.free.len() {
            return Err(SubmitError::NoRoom {
                parts: chain.len(),
                room: self.free.len(),
            });
        }
        let mut writing = false;
        for (i, part) in chain.iter().enumerate() {
            let size = part.buffer.size();
            if part.len == 0 || part.len > size {
                return Err(SubmitError::BadLength {
                    part: i,
                    len: part.len,
                    size,
                });
            }
            if writing && !part.device_writes {
                return Err(SubmitError::ReadAfterWrite { part: i });
            }
            writing |= part.device_writes;
        }
        Ok(())
    }

    /// How many chains the device has been done with, wrapping: as it says.
    pub fn done(&self) -> u16 {
        self.read(self.layout.used + 2)
    }

    /// Whether [`pop_used`](Self::pop_used) has something to say.
    pub fn has_used(&self) -> bool {
        self.done() != self.used_idx
    }

    /// The next chain the device is done with, if any.
    pub(crate) fn pop_used(&mut self) -> Result<Option<Used>, DeviceError> {
        if !self.has_used() {
            return Ok(None);
        }
        // Read the entry only after seeing the index that covers it.
        fence(Ordering::Acquire);
        let slot = usize::from(self.used_idx % self.size);
        let entry = self.layout.used + 4 + 8 * slot;
        let id: u32 = self.read(entry);
        let len: u32 = self.read(entry + 4);
        self.used_idx = self.used_idx.wrapping_add(1);
        let chain = usize::try_from(id)
            .ok()
            .and_then(|id| self.chains.get_mut(id))
            .and_then(Option::take)
            .ok_or(DeviceError { id })?;
        self.free.extend(chain.descriptors.iter().rev());
        Ok(Some(Used {
            token: id as u16,
            // A device claiming more than it could write is wrong; the
            // driver never reads past the buffers anyway.
            written: len.min(chain.writable),
            buffers: chain.buffers,
        }))
    }
}

impl Drop for Queue {
    /// Frees the rings and the buffers in flight. The owner resets the
    /// device first (see [`Session`](crate::Session)), so nothing uses
    /// them any more.
    fn drop(&mut self) {
        self.chains.clear();
        let ring = Region {
            phys: self.ring.phys,
            virt: self.ring.virt,
            pages: self.ring.pages,
        };
        // SAFETY: the ring came from this allocator, and the device was
        // reset (or never told about it).
        unsafe { self.dma.free(ring) };
    }
}
