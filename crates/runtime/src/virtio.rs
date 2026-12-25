//! Virtio devices for driver components: `squire:virtio` (`wit/virtio.wit`)
//! on top of [`squire_virtio`].
//!
//! A virtio driver gets no registers and no addresses. It allocates
//! buffers, which it reads and writes by handle; it starts its device with
//! the features and queue sizes it wants, and the kernel does the
//! transport's part; it submits chains of buffers to a queue, and gets them
//! back when the device is done. Everything that reaches the device as an
//! address, the kernel wrote: the driver has no way to point the device at
//! memory it was not given.
//!
//! A submitted buffer is no longer the driver's: the component model moves
//! an owned handle into the call, so the driver cannot read it, free it or
//! submit it twice while the device has it. The kernel keeps it in the
//! queue and hands it back with the chain. If the driver traps or goes
//! away, its claim on the device resets the device first, then frees what
//! was in flight (see [`Claim`](crate::devices::Claim)).
//!
//! What a driver can take is bounded: [`DMA_BUDGET`] bytes of buffers,
//! [`squire_virtio::MAX_QUEUES`] queues of at most
//! [`squire_virtio::MAX_QUEUE_SIZE`] descriptors.

use crate::Guest;
use crate::capabilities::named_imports::squire::virtio::device;
use crate::capabilities::squire::virtio::{dma, virtqueue};
use crate::devices::{Device, Kind, Slot};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::Poll;
use squire_virtio::{Buffer, Dma, Mmio, PAGE_SIZE, Part, Session, transport};
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime::{Result, bail, format_err};

/// The most DMA memory one driver's buffers can take, in flight or not:
/// 1 MiB.
pub const DMA_BUDGET: usize = 1 << 20;

/// The most buffers one driver can hold at once (each takes at least a
/// page, so the budget allows 256 anyway).
pub const MAX_BUFFERS: usize = DMA_BUDGET / PAGE_SIZE;

/// What `virtqueue.queue` handles stand for: a queue of one of the
/// driver's devices. A handle's representation is the device's [`Slot`]
/// and the queue's index on it, [`QUEUE_BITS`] wide.
pub struct QueueHandle;

/// See [`QueueHandle`].
const QUEUE_BITS: u32 = 8;

const _: () = assert!(squire_virtio::MAX_QUEUES <= 1 << QUEUE_BITS);

/// The bytes of memory `buffer` takes: whole pages.
fn footprint(buffer: &Buffer) -> usize {
    (buffer.size() as usize).next_multiple_of(PAGE_SIZE)
}

impl Guest {
    /// The virtio device in `slot`, its register window and its memory.
    fn virtio(&self, slot: Slot) -> Result<(&'static Device, &'static dyn Mmio, &'static dyn Dma)> {
        let device = self.device(slot)?;
        match device.kind {
            Kind::Virtio { io, dma, .. } => Ok((device, io, dma)),
            Kind::Registers { .. } => bail!("{} is not a virtio device", device.name),
        }
    }

    /// The session of the device in `slot`, once the driver started it.
    fn session(&mut self, slot: Slot) -> Result<&mut Session> {
        let name = self.name.clone();
        self.devices
            .get_mut(slot.0 as usize)
            .and_then(|claim| claim.session.as_mut())
            .ok_or_else(|| format_err!("{name} has not started its device"))
    }

    /// The queue that `handle` stands for: its device, and its index there.
    fn queue(&mut self, handle: &Resource<QueueHandle>) -> Result<(Slot, usize)> {
        let slot = Slot(handle.rep() >> QUEUE_BITS);
        let index = handle.rep() as usize & ((1 << QUEUE_BITS) - 1);
        if index >= self.session(slot)?.queues() {
            bail!("an unknown queue");
        }
        Ok((slot, index))
    }

    /// Hand `used` back to the driver: its buffers become the driver's
    /// again.
    fn give_back(&mut self, used: squire_virtio::Used) -> Result<virtqueue::Used> {
        let mut buffers = Vec::with_capacity(used.buffers.len());
        for buffer in used.buffers {
            buffers.push(self.buffers.push(buffer)?);
        }
        Ok(virtqueue::Used {
            token: u32::from(used.token),
            written: used.written,
            buffers,
        })
    }

    /// The next chain the device in `slot` is done with on queue `index`. A device
    /// that hands back something that was not in flight traps its driver:
    /// the device is reset when the driver goes.
    fn pop_used(&mut self, slot: Slot, index: usize) -> Result<Option<virtqueue::Used>> {
        match self.session(slot)?.pop_used(index) {
            Ok(Some(used)) => Ok(Some(self.give_back(used)?)),
            Ok(None) => Ok(None),
            Err(e) => bail!("{e}"),
        }
    }
}

impl device::Host for Guest {
    fn features(&mut self, slot: Slot) -> Result<u64> {
        let (_, io, _) = self.virtio(slot)?;
        Ok(transport::device_features(io) & transport::DEVICE_FEATURES_MASK)
    }

    fn start(
        &mut self,
        slot: Slot,
        features: u64,
        sizes: Vec<u16>,
    ) -> Result<Result<Vec<Resource<QueueHandle>>, String>> {
        let (device, io, dma) = self.virtio(slot)?;
        let claim = &mut self.devices[slot.0 as usize];
        if claim.session.is_some() {
            return Ok(Err(format!("{} is started already", device.name)));
        }
        match Session::start(io, dma, features, &sizes) {
            Ok(session) => {
                let queues = (0..session.queues() as u32)
                    .map(|index| Resource::new_own(slot.0 << QUEUE_BITS | index))
                    .collect();
                claim.session = Some(session);
                Ok(Ok(queues))
            }
            Err(e) => Ok(Err(e.to_string())),
        }
    }

    fn config_generation(&mut self, slot: Slot) -> Result<u32> {
        let (_, io, _) = self.virtio(slot)?;
        Ok(io.read32(transport::CONFIG_GENERATION))
    }

    fn read_config(&mut self, slot: Slot, offset: u32, width: u8) -> Result<u32> {
        let (device, io, _) = self.virtio(slot)?;
        transport::read_config(io, offset, width).ok_or_else(|| {
            format_err!(
                "{}'s driver read {width} bytes at {offset:#x}, which is not a field of its configuration",
                device.name
            )
        })
    }
}

impl dma::Host for Guest {
    fn allocate(&mut self, size: u32) -> Result<Result<Resource<Buffer>, String>> {
        // Every device's memory comes from the same place, so a buffer can
        // go to any of the driver's.
        let dma = self.devices.iter().find_map(|claim| match claim.device.kind {
            Kind::Virtio { dma, .. } => Some(dma),
            Kind::Registers { .. } => None,
        });
        let Some(dma) = dma else {
            bail!("{} has no virtio device", self.name);
        };
        let pages = (size as usize).div_ceil(PAGE_SIZE) * PAGE_SIZE;
        if self.dma_used + pages > DMA_BUDGET || self.buffers.is_full() {
            return Ok(Err(format!(
                "a driver's buffers come to at most {} KiB",
                DMA_BUDGET >> 10
            )));
        }
        let buffer = match Buffer::new(dma, size) {
            Ok(buffer) => buffer,
            Err(e) => return Ok(Err(e.to_string())),
        };
        self.dma_used += footprint(&buffer);
        Ok(Ok(self.buffers.push(buffer)?))
    }
}

impl dma::HostBuffer for Guest {
    fn size(&mut self, buffer: Resource<Buffer>) -> Result<u32> {
        Ok(self.buffers.get(&buffer)?.size())
    }

    fn read(&mut self, buffer: Resource<Buffer>, offset: u32, len: u32) -> Result<Vec<u8>> {
        let buffer = self.buffers.get(&buffer)?;
        if len > buffer.size() {
            bail!("a read of {len} bytes from a {}-byte buffer", buffer.size());
        }
        let mut bytes = alloc::vec![0; len as usize];
        buffer.read(offset, &mut bytes).map_err(|e| format_err!("{e}"))?;
        Ok(bytes)
    }

    fn write(&mut self, buffer: Resource<Buffer>, offset: u32, bytes: Vec<u8>) -> Result<()> {
        let buffer = self.buffers.get_mut(&buffer)?;
        buffer.write(offset, &bytes).map_err(|e| format_err!("{e}"))
    }

    fn drop(&mut self, buffer: Resource<Buffer>) -> Result<()> {
        let buffer = self.buffers.remove(&buffer)?;
        self.dma_used -= footprint(&buffer);
        Ok(())
    }
}

impl virtqueue::Host for Guest {}

impl virtqueue::HostQueue for Guest {
    fn size(&mut self, queue: Resource<QueueHandle>) -> Result<u32> {
        let (slot, index) = self.queue(&queue)?;
        Ok(u32::from(
            self.session(slot)?.queue(index).expect("checked").size(),
        ))
    }

    fn room(&mut self, queue: Resource<QueueHandle>) -> Result<u32> {
        let (slot, index) = self.queue(&queue)?;
        Ok(self.session(slot)?.queue(index).expect("checked").room() as u32)
    }

    /// The chain's buffers become the queue's: the guest's handles to them
    /// were moved into this call, and they leave the guest's table here.
    /// A chain the queue refuses traps the driver (`room` says how much
    /// fits; the rest are bugs).
    fn submit(&mut self, queue: Resource<QueueHandle>, chain: Vec<virtqueue::Part>) -> Result<u32> {
        let (slot, index) = self.queue(&queue)?;
        let mut parts = Vec::with_capacity(chain.len());
        for part in chain {
            parts.push(Part {
                buffer: self.buffers.remove(&part.buffer)?,
                len: part.len,
                device_writes: part.device_writes,
            });
        }
        let name = self.name.clone();
        match self.session(slot)?.submit(index, parts) {
            Ok(token) => Ok(u32::from(token)),
            // The buffers go with the driver; still counted until then.
            Err((e, _)) => bail!("{name} submitted a bad chain: {e}"),
        }
    }

    fn poll(&mut self, queue: Resource<QueueHandle>) -> Result<Option<virtqueue::Used>> {
        let (slot, index) = self.queue(&queue)?;
        self.pop_used(slot, index)
    }

    /// Wait for the device's interrupt until the queue has a chain to give
    /// back. The interrupt is acknowledged before the queue is looked at,
    /// so a chain the device finishes after that raises it again; the
    /// line is unmasked only while the driver waits, as for
    /// `squire:hw/irq`.
    async fn wait(&mut self, queue: Resource<QueueHandle>) -> Result<virtqueue::Used> {
        let (slot, index) = self.queue(&queue)?;
        let device = self.device(slot)?;
        let listening = Listening::start(device, self.devices[slot.0 as usize].heard.clone());
        loop {
            self.session(slot)?.acknowledge_interrupt();
            if let Some(used) = self.pop_used(slot, index)? {
                return Ok(used);
            }
            listening.interrupt(self.scheduler.wait(device.irq)).await;
        }
    }

    fn drop(&mut self, _: Resource<QueueHandle>) -> Result<()> {
        // The queue lives as long as the device is started: until the
        // driver goes.
        Ok(())
    }
}

impl<T> virtqueue::HostQueueWithStore<T> for HasSelf<Guest> {
    /// Wait for the device's interrupt until it has been done with a chain
    /// of the queue since the call began, or one waits for `poll`. The
    /// driver runs meanwhile, so this holds none of the driver's state while
    /// it waits.
    async fn wait_up_to(
        accessor: &Accessor<T, Self>,
        queue: Resource<QueueHandle>,
        timeout_ns: u64,
    ) -> Result<()> {
        let (slot, index, device, scheduler, listening) = accessor.with(|mut access| -> Result<_> {
            let guest = access.get();
            let (slot, index) = guest.queue(&queue)?;
            let device = guest.device(slot)?;
            let listening = Listening::start(device, guest.devices[slot.0 as usize].heard.clone());
            Ok((slot, index, device, guest.scheduler.clone(), listening))
        })?;
        let look = || {
            accessor.with(|mut access| -> Result<_> {
                let session = access.get().session(slot)?;
                session.acknowledge_interrupt();
                let queue = session.queue(index).expect("checked");
                Ok((queue.done(), queue.has_used()))
            })
        };
        let deadline = scheduler.now_ns().saturating_add(timeout_ns);
        let (before, mut is_done) = look()?;
        while !is_done && scheduler.now_ns() < deadline {
            let mut interrupt = core::pin::pin!(listening.interrupt(scheduler.wait(device.irq)));
            let mut sleep = core::pin::pin!(scheduler.sleep_until(deadline));
            core::future::poll_fn(|cx| {
                if interrupt.as_mut().poll(cx).is_ready() || sleep.as_mut().poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
            let (done, has_used) = look()?;
            // Another wait's caller may have taken it.
            is_done = has_used || done != before;
        }
        Ok(())
    }
}

/// What the waits for one device share.
#[derive(Default)]
pub(crate) struct Heard {
    /// How many of them are under way.
    listening: AtomicUsize,
    /// How many interrupts they have heard.
    interrupts: AtomicUsize,
}

/// A wait for a device's interrupt, under way. When the last one for the
/// device ends, or the driver goes, its line is masked: nobody listens to it.
pub(crate) struct Listening {
    device: &'static Device,
    heard: Arc<Heard>,
}

impl Listening {
    pub(crate) fn start(device: &'static Device, heard: Arc<Heard>) -> Self {
        heard.listening.fetch_add(1, Ordering::AcqRel);
        Listening { device, heard }
    }

    /// Unmask the line, and wait for the device's next interrupt, `raised`.
    /// The signal wakes every wait, but the first to look lowers it: that one
    /// counts it, and the others go by the count.
    pub(crate) fn interrupt(&self, raised: impl Future<Output = ()>) -> impl Future<Output = ()> {
        let before = self.heard.interrupts.load(Ordering::Acquire);
        self.device.interrupt.unmask();
        async move {
            let mut raised = core::pin::pin!(raised);
            core::future::poll_fn(|cx| {
                if self.heard.interrupts.load(Ordering::Acquire) != before {
                    return Poll::Ready(());
                }
                let is_raised = raised.as_mut().poll(cx);
                if is_raised.is_ready() {
                    self.heard.interrupts.fetch_add(1, Ordering::AcqRel);
                }
                is_raised
            })
            .await;
        }
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        if self.heard.listening.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.device.interrupt.mask();
        }
    }
}
