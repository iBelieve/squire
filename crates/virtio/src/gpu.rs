//! Virtio GPUs (virtio 1.2, section 5.7), in 2D: what lets the kernel hand
//! one to an untrusted driver.
//!
//! A GPU's requests are data, with one exception: a resource's pixels live
//! in guest memory that the driver attaches to it
//! (`RESOURCE_ATTACH_BACKING`), by physical address. So the kernel keeps
//! that one request to itself. A driver allocates a [`Backing`], writes its
//! pixels by handle, and asks the kernel to attach it
//! ([`Session::attach_backing`](crate::Session::attach_backing)): the
//! kernel writes the addresses into the request, and the driver never sees
//! them. Every other request a driver submits must be one of the 2D
//! requests that carry no address ([`check`]); 3D, blob resources and
//! shared memory are refused, and so are their feature bits
//! ([`FEATURES`]).
//!
//! Once attached, a backing's memory is the device's to read until the
//! device is reset: a driver can tell the device to forget a resource, but
//! nothing tells the kernel when the device is done with its memory. So a
//! backing that was attached is never freed while its device runs (the
//! [`Session`](crate::Session) keeps it once its driver lets go of it), and
//! goes back only after the reset.

use crate::dma::{Buffer, BufferError, Dma, MAX_BUFFER};
use crate::queue::{Part, SubmitError};
use alloc::vec::Vec;

/// The control queue's index: requests and their replies.
pub const CONTROL_QUEUE: usize = 0;

/// The cursor queue's index: moving and changing the pointer.
pub const CURSOR_QUEUE: usize = 1;

/// The feature bits a GPU's driver may accept: EDID (bit 1). Not VIRGL
/// (0, 3D), RESOURCE_UUID (2), RESOURCE_BLOB (3) or CONTEXT_INIT (4),
/// whose requests the kernel would have to read.
pub const FEATURES: u64 = 1 << 1;

/// Every request and reply starts with this header: type, flags, fence,
/// context, ring index and padding.
pub const HEADER: u32 = 24;

/// Request and reply types.
pub mod cmd {
    pub const GET_DISPLAY_INFO: u32 = 0x0100;
    pub const RESOURCE_CREATE_2D: u32 = 0x0101;
    pub const RESOURCE_UNREF: u32 = 0x0102;
    pub const SET_SCANOUT: u32 = 0x0103;
    pub const RESOURCE_FLUSH: u32 = 0x0104;
    pub const TRANSFER_TO_HOST_2D: u32 = 0x0105;
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
    pub const RESOURCE_DETACH_BACKING: u32 = 0x0107;
    pub const GET_EDID: u32 = 0x010a;
    pub const UPDATE_CURSOR: u32 = 0x0300;
    pub const MOVE_CURSOR: u32 = 0x0301;
    pub const OK_NODATA: u32 = 0x1100;
}

/// Whether a driver may submit a request of type `command` on queue
/// `queue`: the 2D requests that hold no address.
fn allowed(queue: usize, command: u32) -> bool {
    use cmd::*;
    match queue {
        CONTROL_QUEUE => matches!(
            command,
            GET_DISPLAY_INFO
                | RESOURCE_CREATE_2D
                | RESOURCE_UNREF
                | SET_SCANOUT
                | RESOURCE_FLUSH
                | TRANSFER_TO_HOST_2D
                | RESOURCE_DETACH_BACKING
                | GET_EDID
        ),
        CURSOR_QUEUE => matches!(command, UPDATE_CURSOR | MOVE_CURSOR),
        _ => false,
    }
}

/// Check a chain a GPU's driver submits on `queue`: its request, which the
/// device reads from the start of its first part, must be one the driver
/// may send. The chain is the queue's by now, so its driver cannot change
/// the request after this.
pub(crate) fn check(queue: usize, chain: &[Part]) -> Result<(), SubmitError> {
    let Some(first) = chain.first() else {
        return Err(SubmitError::Empty);
    };
    if first.device_writes || first.len < HEADER {
        return Err(SubmitError::NoRequest);
    }
    let mut command = [0; 4];
    first
        .buffer
        .read(0, &mut command)
        .map_err(|_| SubmitError::NoRequest)?;
    let command = u32::from_le_bytes(command);
    if !allowed(queue, command) {
        return Err(SubmitError::Forbidden { queue, command });
    }
    Ok(())
}

/// Memory for a GPU resource's pixels: buffers of up to [`MAX_BUFFER`]
/// bytes, which the device sees as one run of bytes. Its holder writes it
/// by offset, and never learns where it is.
pub struct Backing {
    chunks: Vec<Buffer>,
    size: u32,
    /// Whether it was ever attached to a resource: then only a reset of
    /// the device lets it go.
    attached: bool,
}

impl Backing {
    /// A zeroed backing of `size` bytes from `dma`.
    pub fn new(dma: &'static dyn Dma, size: u32) -> Result<Backing, BufferError> {
        if size == 0 {
            return Err(BufferError::BadSize(0));
        }
        let mut chunks = Vec::new();
        let mut left = size;
        while left > 0 {
            let len = left.min(MAX_BUFFER);
            chunks.push(Buffer::new(dma, len)?);
            left -= len;
        }
        Ok(Backing {
            chunks,
            size,
            attached: false,
        })
    }

    /// How many bytes it has.
    pub fn size(&self) -> u32 {
        self.size
    }

    /// The bytes of memory it takes: whole pages.
    pub fn footprint(&self) -> usize {
        self.chunks
            .iter()
            .map(|c| (c.size() as usize).next_multiple_of(crate::PAGE_SIZE))
            .sum()
    }

    /// Whether it was ever attached to a resource.
    pub fn attached(&self) -> bool {
        self.attached
    }

    /// Copy `bytes` into it at `offset`.
    pub fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), BufferError> {
        let out = BufferError::OutOfBounds {
            offset,
            len: bytes.len(),
            size: self.size,
        };
        let end = (offset as usize).checked_add(bytes.len()).ok_or(out)?;
        if end > self.size as usize {
            return Err(BufferError::OutOfBounds {
                offset,
                len: bytes.len(),
                size: self.size,
            });
        }
        let mut at = offset as usize;
        let mut bytes = bytes;
        while !bytes.is_empty() {
            let chunk = at / MAX_BUFFER as usize;
            let within = at % MAX_BUFFER as usize;
            let room = self.chunks[chunk].size() as usize - within;
            let (now, rest) = bytes.split_at(room.min(bytes.len()));
            self.chunks[chunk].write(within as u32, now)?;
            at += now.len();
            bytes = rest;
        }
        Ok(())
    }

    /// Copy `bytes` into it as rows of `row_len` bytes, the first at
    /// `offset` and each `stride` bytes after the one before: a rectangle
    /// of an image `stride` bytes wide. Checked whole before anything is
    /// written.
    pub fn write_rows(
        &mut self,
        offset: u32,
        stride: u32,
        row_len: u32,
        bytes: &[u8],
    ) -> Result<(), BufferError> {
        let bad = BufferError::OutOfBounds {
            offset,
            len: bytes.len(),
            size: self.size,
        };
        if row_len == 0 || row_len > stride || !bytes.len().is_multiple_of(row_len as usize) {
            return Err(bad);
        }
        let rows = bytes.len() / row_len as usize;
        if rows > 0 {
            let last = u64::from(offset) + u64::from(stride) * (rows as u64 - 1) + u64::from(row_len);
            if last > u64::from(self.size) {
                return Err(bad);
            }
        }
        for (i, row) in bytes.chunks_exact(row_len as usize).enumerate() {
            self.write(offset + stride * i as u32, row)?;
        }
        Ok(())
    }

    /// The request that attaches it to resource `resource_id`, with the
    /// addresses of its memory: for the kernel to submit, never for a
    /// driver to see. Marks it attached.
    pub(crate) fn attach_request(&mut self, resource_id: u32) -> Vec<u8> {
        self.attached = true;
        let mut request = Vec::with_capacity(HEADER as usize + 8 + 16 * self.chunks.len());
        request.extend(cmd::RESOURCE_ATTACH_BACKING.to_le_bytes());
        request.resize(HEADER as usize, 0);
        request.extend(resource_id.to_le_bytes());
        request.extend((self.chunks.len() as u32).to_le_bytes());
        for chunk in &self.chunks {
            request.extend(chunk.phys().to_le_bytes());
            request.extend(chunk.size().to_le_bytes());
            request.extend(0u32.to_le_bytes());
        }
        request
    }

    /// The most bytes [`Backing::attach_request`] makes for a backing of
    /// `size` bytes.
    pub(crate) fn request_len(size: u32) -> u32 {
        HEADER + 8 + 16 * size.div_ceil(MAX_BUFFER)
    }
}

impl core::fmt::Debug for Backing {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Not the addresses: they are the kernel's to know.
        f.debug_struct("Backing")
            .field("size", &self.size)
            .field("attached", &self.attached)
            .finish()
    }
}
