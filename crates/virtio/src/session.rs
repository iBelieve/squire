//! A started device: the features its driver chose, and its queues.

use crate::device_type;
use crate::dma::{Buffer, Dma};
use crate::gpu::{self, Backing};
use crate::queue::{DeviceError, MAX_QUEUE_SIZE, Part, Queue, SubmitError, Used};
use crate::transport::{self, Mmio};
use alloc::vec;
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
    /// The driver asked for a feature bit of its device type that the
    /// kernel does not allow (see [`driver_features`]).
    Withheld(u32),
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
            StartError::Withheld(bit) => {
                write!(
                    f,
                    "feature bit {bit} needs requests the kernel does not allow drivers"
                )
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

/// Why the kernel would not attach a backing to a GPU resource.
#[derive(Debug, PartialEq, Eq)]
pub enum AttachError {
    /// The device is not a GPU, or has no control queue.
    NotGpu,
    /// Requests are in flight on the control queue: the kernel attaches
    /// memory only while it is idle, so that the reply is its own.
    Busy,
    /// No memory for the request.
    NoMemory,
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AttachError::NotGpu => write!(f, "only a GPU's driver attaches backings"),
            AttachError::Busy => write!(
                f,
                "requests are in flight on the control queue (attach while it is idle)"
            ),
            AttachError::NoMemory => write!(f, "no memory for the request"),
        }
    }
}

/// The feature bits a driver may accept for a device of type
/// `device_type`: the device type's own (0 to 23), but for a GPU only those
/// whose requests the kernel allows ([`gpu::FEATURES`]).
pub fn driver_features(device_type: u32) -> u64 {
    match device_type {
        device_type::GPU => gpu::FEATURES,
        _ => transport::DEVICE_FEATURES_MASK,
    }
}

/// A device that a driver started, with its queues. Dropping it resets
/// the device first, then frees the queues' rings and the buffers in
/// flight: the device has forgotten them by then.
pub struct Session {
    io: &'static dyn Mmio,
    /// Its virtio device type: a GPU's requests are checked.
    device_type: u32,
    /// Dropped after the reset in `drop`.
    queues: Vec<Queue>,
    /// The kernel's own request on a GPU's control queue, by token.
    attaching: Option<u16>,
    /// Backings that were attached and that their driver let go of: the
    /// device may still read them, until the reset in `drop`.
    retired: Vec<Backing>,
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
        let device_type = io.read32(transport::DEVICE_ID);
        if let Some(bit) = bits(features & !driver_features(device_type)).next() {
            return Err(StartError::Withheld(bit));
        }
        if sizes.len() > MAX_QUEUES {
            return Err(StartError::TooManyQueues(sizes.len()));
        }
        // From here on, dropping it resets the device.
        let mut session = Session {
            io,
            device_type,
            queues: Vec::new(),
            attaching: None,
            retired: Vec::new(),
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

    /// Whether it is a GPU, whose requests the kernel checks.
    fn is_gpu(&self) -> bool {
        self.device_type == device_type::GPU
    }

    /// Give a driver's `chain` to the device on queue `index` and tell it
    /// (see [`Queue::submit`]). A GPU's chain must hold a request its
    /// driver may make ([`gpu`]).
    pub fn submit(&mut self, index: usize, chain: Vec<Part>) -> Result<u16, (SubmitError, Vec<Part>)> {
        if self.is_gpu() {
            if index == gpu::CONTROL_QUEUE && self.attaching.is_some() {
                return Err((SubmitError::Busy, chain));
            }
            if let Err(e) = gpu::check(index, &chain) {
                return Err((e, chain));
            }
        }
        self.submit_unchecked(index, chain)
    }

    fn submit_unchecked(&mut self, index: usize, chain: Vec<Part>) -> Result<u16, (SubmitError, Vec<Part>)> {
        let queue = self.queues.get_mut(index).expect("no such queue");
        let token = queue.submit(chain)?;
        self.io.write32(transport::QUEUE_NOTIFY, index as u32);
        Ok(token)
    }

    /// The next chain the device is done with on queue `index`, for the
    /// driver. None on a GPU's control queue while the kernel's own
    /// request is on it: its reply is the kernel's.
    pub fn pop_used(&mut self, index: usize) -> Result<Option<Used>, DeviceError> {
        if index == gpu::CONTROL_QUEUE && self.attaching.is_some() {
            return Ok(None);
        }
        self.queues.get_mut(index).expect("no such queue").pop_used()
    }

    /// Attach `backing` to the GPU's resource `resource_id`: submit the
    /// request with its addresses, which the kernel writes, on the control
    /// queue. [`Session::attach_reply`] has the device's reply. From now
    /// on the backing is the device's to read until it is reset: give it to
    /// [`Session::retire`] rather than drop it.
    pub fn attach_backing(
        &mut self,
        dma: &'static dyn Dma,
        resource_id: u32,
        backing: &mut Backing,
    ) -> Result<(), AttachError> {
        if !self.is_gpu() || self.queues.get(gpu::CONTROL_QUEUE).is_none() {
            return Err(AttachError::NotGpu);
        }
        let queue = &self.queues[gpu::CONTROL_QUEUE];
        if self.attaching.is_some() || queue.in_flight() > 0 || queue.room() < 2 {
            return Err(AttachError::Busy);
        }
        let len = Backing::request_len(backing.size());
        let mut request = Buffer::new(dma, len).map_err(|_| AttachError::NoMemory)?;
        let reply = Buffer::new(dma, gpu::HEADER).map_err(|_| AttachError::NoMemory)?;
        let bytes = backing.attach_request(resource_id);
        request.write(0, &bytes).expect("sized for it");
        let chain = vec![
            Part {
                buffer: request,
                len: bytes.len() as u32,
                device_writes: false,
            },
            Part {
                buffer: reply,
                len: gpu::HEADER,
                device_writes: true,
            },
        ];
        let token = self
            .submit_unchecked(gpu::CONTROL_QUEUE, chain)
            .map_err(|_| AttachError::Busy)?;
        self.attaching = Some(token);
        Ok(())
    }

    /// The device's reply to the kernel's attach request, once it is done
    /// with it: the reply's type ([`gpu::cmd::OK_NODATA`] if it went
    /// well). None if it is not done yet, or there is no such request.
    pub fn attach_reply(&mut self) -> Result<Option<u32>, DeviceError> {
        let Some(token) = self.attaching else {
            return Ok(None);
        };
        // The control queue was idle when the request went in, and the
        // driver could add nothing since: whatever comes back is it.
        let Some(used) = self.queues[gpu::CONTROL_QUEUE].pop_used()? else {
            return Ok(None);
        };
        self.attaching = None;
        if used.token != token {
            return Err(DeviceError {
                id: u32::from(used.token),
            });
        }
        let mut reply = [0; 4];
        if used.written >= 4 {
            used.buffers[1].read(0, &mut reply).expect("a header long");
        }
        Ok(Some(u32::from_le_bytes(reply)))
    }

    /// Take a backing its driver let go of: one that was attached is kept
    /// until the device is reset, the rest go now.
    pub fn retire(&mut self, backing: Backing) {
        if backing.attached() {
            self.retired.push(backing);
        }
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
        // Now the queues, their buffers and the backings can go.
        self.queues.clear();
        self.retired.clear();
    }
}

/// The set bits of `bits`, lowest first.
fn bits(bits: u64) -> impl Iterator<Item = u32> {
    (0..64).filter(move |bit| bits & (1 << bit) != 0)
}
