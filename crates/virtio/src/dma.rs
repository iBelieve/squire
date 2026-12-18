//! Memory for devices: where it comes from ([`Dma`]) and the buffers
//! drivers hold ([`Buffer`]).

use crate::PAGE_SIZE;
use core::fmt;
use core::ptr::NonNull;

/// Pages of memory a device can reach: where it is for the device
/// (`phys`) and for the kernel (`virt`).
#[derive(Debug)]
pub struct Region {
    /// The address a device uses.
    pub phys: u64,
    /// Where the kernel reaches it.
    pub virt: NonNull<u8>,
    /// How many pages long it is.
    pub pages: usize,
}

impl Region {
    /// Its length in bytes.
    pub fn len(&self) -> usize {
        self.pages * PAGE_SIZE
    }

    /// Whether it has no pages (never, from a [`Dma`]).
    pub fn is_empty(&self) -> bool {
        self.pages == 0
    }
}

// SAFETY: a region is exclusively owned memory (see `Dma`); moving its
// owner to another thread moves the only way to reach it.
unsafe impl Send for Region {}

// SAFETY: a shared region gives out only its addresses; what its owners
// write through them takes `&mut` ([`Buffer::write`], the queue's
// `submit`).
unsafe impl Sync for Region {}

/// Where DMA memory comes from: the kernel's frame allocator, or the heap
/// in tests.
///
/// # Safety
///
/// [`Dma::alloc`] must return memory that is zeroed, page aligned,
/// `pages` pages long, physically contiguous, owned by nobody else, and
/// reachable by the CPU at `virt` and by devices at `phys` (cache coherent
/// with the CPU) until it is given to [`Dma::free`].
pub unsafe trait Dma: Sync {
    /// `pages` contiguous pages, zeroed, if there are any.
    fn alloc(&self, pages: usize) -> Option<Region>;

    /// Give back `region`.
    ///
    /// # Safety
    ///
    /// `region` came from [`Dma::alloc`] on this allocator, and no device
    /// or CPU uses it any more.
    unsafe fn free(&self, region: Region);
}

/// The largest buffer: 64 KiB.
pub const MAX_BUFFER: u32 = 64 << 10;

/// Why a buffer cannot be made or used.
#[derive(Debug, PartialEq, Eq)]
pub enum BufferError {
    /// A size of 0, or over [`MAX_BUFFER`].
    BadSize(u32),
    /// The allocator has no memory for it.
    NoMemory,
    /// A read or write past its end.
    OutOfBounds { offset: u32, len: usize, size: u32 },
}

impl fmt::Display for BufferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BufferError::BadSize(size) => write!(f, "a buffer is 1 to {MAX_BUFFER} bytes, not {size}"),
            BufferError::NoMemory => write!(f, "no memory for DMA"),
            BufferError::OutOfBounds { offset, len, size } => write!(
                f,
                "{len} bytes at offset {offset} go past the end of a {size}-byte buffer"
            ),
        }
    }
}

/// Memory a driver can have a device read or write: [`Region`] that only
/// this crate knows the address of. It goes back to its allocator when
/// dropped, which a queue sees to only once the device is done with it.
pub struct Buffer {
    region: Region,
    size: u32,
    dma: &'static dyn Dma,
}

impl Buffer {
    /// A zeroed buffer of `size` bytes from `dma`.
    pub fn new(dma: &'static dyn Dma, size: u32) -> Result<Buffer, BufferError> {
        if size == 0 || size > MAX_BUFFER {
            return Err(BufferError::BadSize(size));
        }
        let pages = (size as usize).div_ceil(PAGE_SIZE);
        let region = dma.alloc(pages).ok_or(BufferError::NoMemory)?;
        debug_assert_eq!(region.pages, pages);
        Ok(Buffer { region, size, dma })
    }

    /// How many bytes it has.
    pub fn size(&self) -> u32 {
        self.size
    }

    /// The bytes `offset..offset + len`, checked against its size.
    fn range(&self, offset: u32, len: usize) -> Result<usize, BufferError> {
        let out = BufferError::OutOfBounds {
            offset,
            len,
            size: self.size,
        };
        let end = (offset as usize).checked_add(len).ok_or(out)?;
        if end > self.size as usize {
            return Err(BufferError::OutOfBounds {
                offset,
                len,
                size: self.size,
            });
        }
        Ok(offset as usize)
    }

    /// Copy its bytes from `offset` into `out`.
    pub fn read(&self, offset: u32, out: &mut [u8]) -> Result<(), BufferError> {
        let start = self.range(offset, out.len())?;
        // SAFETY: in bounds (checked above), and the buffer is not in a
        // queue (the queue owns it then), so no device writes it meanwhile.
        unsafe {
            core::ptr::copy_nonoverlapping(self.region.virt.as_ptr().add(start), out.as_mut_ptr(), out.len());
        }
        Ok(())
    }

    /// Copy `bytes` into it at `offset`.
    pub fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), BufferError> {
        let start = self.range(offset, bytes.len())?;
        // SAFETY: as in `read`, and `&mut self` means nobody reads it.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.region.virt.as_ptr().add(start), bytes.len());
        }
        Ok(())
    }

    /// Where the device finds it. Only queues in this crate see it.
    pub(crate) fn phys(&self) -> u64 {
        self.region.phys
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        let region = Region {
            phys: self.region.phys,
            virt: self.region.virt,
            pages: self.region.pages,
        };
        // SAFETY: it came from this allocator, and whoever drops it is
        // done with it: its holder, or a queue whose device was reset or
        // gave it back.
        unsafe { self.dma.free(region) };
    }
}

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not the address: it is the kernel's to know.
        f.debug_struct("Buffer").field("size", &self.size).finish()
    }
}
