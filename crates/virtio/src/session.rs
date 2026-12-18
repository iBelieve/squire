//! A started device: the features its driver chose, and its queues.

use crate::dma::Dma;
use crate::queue::{DeviceError, MAX_QUEUE_SIZE, Part, Queue, SubmitError, Used};
use crate::transport::{self, Mmio};
use alloc::vec::Vec;
use core::fmt;

/// The most queues a driver can set up. (virtio-net with one queue pair
/// and a control queue needs 3; virtio-input 2.)
pub const MAX_QUEUES: usize = 8;

/// Why a device would not start.
#[derive(Debug, PartialEq, Eq)]
pub enum StartError {
    /// The driver asked for a feature bit the kernel keeps to itself.
    NotDriverFeature(u32),
    /// The driver asked for a feature bit the device does not offer.
    NotOffered(u32),
    /// The device does not offer [`transport::VERSION_1`].
    NotVersion1,
    /// The device did not accept the features.
    FeaturesRefused,
    /// More queues than [`MAX_QUEUES`].
    TooManyQueues(usize),
    /// Queue `queue` is not a power of two up to the device's and the
    /// kernel's limit.
    BadQueueSize { queue: usize, size: u16, max: u16 },
    /// Queue `queue` is in use already, or the device has no such queue.
    QueueUnavailable(usize),
    /// No memory for a queue's rings.
    NoMemory,
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::NotDriverFeature(bit) => {
                write!(f, "feature bit {bit} is the kernel's, not the driver's (0 to 23)")
            }
            StartError::NotOffered(bit) => write!(f, "the device does not offer feature bit {bit}"),
            StartError::NotVersion1 => write!(f, "the device does not offer virtio 1.0"),
            StartError::FeaturesRefused => write!(f, "the device refused the features"),
            StartError::TooManyQueues(n) => write!(f, "{n} queues (at most {MAX_QUEUES})"),
            StartError::BadQueueSize { queue, size, max } => {
                write!(f, "queue {queue} of size {size}: a power of two up to {max}")
            }
            StartError::QueueUnavailable(queue) => write!(f, "the device has no queue {queue} to set up"),
            StartError::NoMemory => write!(f, "no memory for the queues"),
        }
    }
}

/// A device that a driver started, with its queues. Dropping it resets
/// the device first, then frees the queues' rings and the buffers in
/// flight: the device has forgotten them by then.
pub struct Session {
    io: &'static dyn Mmio,
    /// Dropped after the reset in `drop`.
    queues: Vec<Queue>,
}

impl Session {
    /// Reset the device behind `io`, accept `features`, set up a queue for
    /// each of `sizes` with rings from `dma`, and start it (virtio 1.2,
    /// section 3.1.1). On an error the device is left reset, with the
    /// FAILED bit set if it got that far.
    pub fn start(
        io: &'static dyn Mmio,
        dma: &'static dyn Dma,
        features: u64,
        sizes: &[u16],
    ) -> Result<Session, StartError> {
        if let Some(bit) = bits(features & !transport::DEVICE_FEATURES_MASK).next() {
            return Err(StartError::NotDriverFeature(bit));
        }
        if sizes.len() > MAX_QUEUES {
            return Err(StartError::TooManyQueues(sizes.len()));
        }
        // From here on, dropping it resets the device.
        let mut session = Session {
            io,
            queues: Vec::new(),
        };
        transport::reset(io);
        transport::add_status(io, transport::ACKNOWLEDGE | transport::DRIVER);
        let offered = transport::device_features(io);
        if let Some(bit) = bits(features & !offered).next() {
            return Err(session.fail(StartError::NotOffered(bit)));
        }
        if offered & transport::VERSION_1 == 0 {
            return Err(session.fail(StartError::NotVersion1));
        }
        transport::set_driver_features(io, features | transport::VERSION_1);
        transport::add_status(io, transport::FEATURES_OK);
        if io.read32(transport::STATUS) & transport::FEATURES_OK == 0 {
            return Err(session.fail(StartError::FeaturesRefused));
        }
        for (index, &size) in sizes.iter().enumerate() {
            io.write32(transport::QUEUE_SEL, index as u32);
            if io.read32(transport::QUEUE_READY) != 0 {
                return Err(session.fail(StartError::QueueUnavailable(index)));
            }
            let device_max = io.read32(transport::QUEUE_NUM_MAX);
            if device_max == 0 {
                return Err(session.fail(StartError::QueueUnavailable(index)));
            }
            let max = MAX_QUEUE_SIZE.min(u16::try_from(device_max).unwrap_or(u16::MAX));
            if !size.is_power_of_two() || size > max {
                return Err(session.fail(StartError::BadQueueSize {
                    queue: index,
                    size,
                    max,
                }));
            }
            let Some(queue) = Queue::new(dma, size) else {
                return Err(session.fail(StartError::NoMemory));
            };
            let (desc, avail, used) = queue.addresses();
            io.write32(transport::QUEUE_NUM, u32::from(size));
            transport::write64(io, transport::QUEUE_DESC_LOW, desc);
            transport::write64(io, transport::QUEUE_DRIVER_LOW, avail);
            transport::write64(io, transport::QUEUE_DEVICE_LOW, used);
            // Kept before the device can use it: dropping the session
            // resets the device before freeing it.
            session.queues.push(queue);
            io.write32(transport::QUEUE_READY, 1);
        }
        transport::add_status(io, transport::DRIVER_OK);
        Ok(session)
    }

    /// Mark the device failed, and return `error`. Dropping the session
    /// resets it.
    fn fail(&self, error: StartError) -> StartError {
        transport::add_status(self.io, transport::FAILED);
        error
    }

    /// How many queues it has.
    pub fn queues(&self) -> usize {
        self.queues.len()
    }

    /// Queue `index`.
    pub fn queue(&mut self, index: usize) -> Option<&mut Queue> {
        self.queues.get_mut(index)
    }

    /// Give `chain` to the device on queue `index` and tell it (see
    /// [`Queue::submit`]).
    pub fn submit(&mut self, index: usize, chain: Vec<Part>) -> Result<u16, (SubmitError, Vec<Part>)> {
        let queue = self.queues.get_mut(index).expect("no such queue");
        let token = queue.submit(chain)?;
        self.io.write32(transport::QUEUE_NOTIFY, index as u32);
        Ok(token)
    }

    /// The next chain the device is done with on queue `index`.
    pub fn pop_used(&mut self, index: usize) -> Result<Option<Used>, DeviceError> {
        self.queues.get_mut(index).expect("no such queue").pop_used()
    }

    /// Acknowledge the device's interrupt, so it lowers it, and return
    /// why it was raised (bit 0: used buffers, bit 1: configuration
    /// change).
    pub fn acknowledge_interrupt(&self) -> u32 {
        let status = self.io.read32(transport::INTERRUPT_STATUS);
        if status != 0 {
            self.io.write32(transport::INTERRUPT_ACK, status);
        }
        status
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        transport::reset(self.io);
        // Now the queues and their buffers can go.
        self.queues.clear();
    }
}

/// The set bits of `bits`, lowest first.
fn bits(bits: u64) -> impl Iterator<Item = u32> {
    (0..64).filter(move |bit| bits & (1 << bit) != 0)
}
