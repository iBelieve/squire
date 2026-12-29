//! Virtio devices with the kernel in charge of DMA.
//!
//! A virtio device reads and writes memory by physical address: the
//! addresses in its queues' descriptors. A driver that could write a
//! descriptor could point the device at the kernel, so DMA would quietly
//! make every driver trusted code. QEMU's `virt` machine has no IOMMU to
//! fence the device in, so Squire keeps drivers out of the rings instead:
//!
//! - A [`Buffer`] is physically contiguous memory from the kernel ([`Dma`]).
//!   Its holder reads and writes its bytes; its address stays inside this
//!   crate.
//! - A [`Queue`] is a split virtqueue whose rings the kernel owns. A driver
//!   submits a chain of buffers; the queue takes them, checks the chain,
//!   and writes their addresses into the descriptors itself. The buffers
//!   are the queue's until the device hands them back.
//! - A [`Session`] is a started device: the virtio-mmio transport
//!   ([`transport`]) with the features the driver chose and its queues.
//!   Dropping it resets the device before its queues free a single buffer,
//!   so a driver that traps or goes away cannot leave the device writing to
//!   memory that is someone else's by then.
//!
//! Only device types whose requests never carry addresses of their own are
//! handed to drivers ([`driver_may_have`]), and GPUs, whose one request
//! with addresses the kernel makes itself, checking every other request a
//! GPU's driver submits ([`gpu`]). A balloon's would carry page numbers.
//!
//! An SMMUv3 is the stronger answer on real hardware, and can come later
//! behind the same interface, without changing drivers.
//!
//! Nothing here touches hardware directly: registers go through [`Mmio`],
//! memory through [`Dma`]. So it all runs in host unit tests, against a
//! simulated device, under Miri too.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod dma;
pub mod gpu;
mod input;
mod queue;
mod session;
pub mod transport;

pub use dma::{Buffer, BufferError, Dma, MAX_BUFFER, Region};
pub use gpu::Backing;
pub use queue::{DeviceError, MAX_QUEUE_SIZE, Part, Queue, SubmitError, Used};
pub use session::{AttachError, MAX_QUEUES, Session, StartError, driver_features};
pub use transport::Mmio;

#[cfg(test)]
mod tests;

/// The page size DMA memory comes in.
pub const PAGE_SIZE: usize = 4096;

/// Virtio device types (virtio 1.2, section 5).
pub mod device_type {
    pub const NETWORK: u32 = 1;
    pub const BLOCK: u32 = 2;
    pub const CONSOLE: u32 = 3;
    pub const ENTROPY: u32 = 4;
    pub const BALLOON: u32 = 5;
    pub const GPU: u32 = 16;
    pub const INPUT: u32 = 18;
}

/// Whether a driver component may be given a device of virtio type
/// `device_type`: one whose requests and replies hold data only, never a
/// guest physical address. Those addresses would reach the device without
/// the kernel writing them, which is the one thing a driver must not be
/// able to do. A GPU's one such request (backing pages for its resources)
/// the kernel makes itself, and checks the rest ([`gpu`]). A memory
/// balloon (page frame numbers) and shared-memory devices are out until
/// the kernel translates their requests too.
pub fn driver_may_have(device_type: u32) -> bool {
    use device_type::*;
    matches!(device_type, NETWORK | BLOCK | CONSOLE | ENTROPY | GPU | INPUT)
}

/// A short name for virtio type `device_type`, to name devices by
/// (`virtio-rng`).
pub fn type_name(device_type: u32) -> Option<&'static str> {
    use device_type::*;
    Some(match device_type {
        NETWORK => "net",
        BLOCK => "blk",
        CONSOLE => "console",
        ENTROPY => "rng",
        BALLOON => "balloon",
        GPU => "gpu",
        INPUT => "input",
        _ => return None,
    })
}

/// What kind of `device_type` the device behind `io` is, where the type
/// alone does not say which driver it needs: `keyboard`, `tablet` or
/// `mouse` for an input device. None for other types, and for an input
/// device that is none of these. Only for a device no driver has yet: it
/// may reset it.
pub fn subtype_name(device_type: u32, io: &dyn Mmio) -> Option<&'static str> {
    match device_type {
        device_type::INPUT => input::subtype(io),
        _ => None,
    }
}
