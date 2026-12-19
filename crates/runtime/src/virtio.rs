//! Virtio devices for driver components (the virtio foundation milestone):
//! `squire:virtio` (`wit/virtio.wit`) on top of [`squire_virtio`].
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
use crate::capabilities::squire::virtio::{device, dma, gpu, virtqueue};
use crate::devices::{Device, Kind};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::future::Future;
use core::task::Poll;
use squire_virtio::{
    AttachError, Backing, Buffer, Dma, Mmio, PAGE_SIZE, Part, Session, device_type, transport,
};
use wasmtime::component::Resource;
use wasmtime::{Result, bail, format_err};

/// The most DMA memory one driver's buffers can take, in flight or not:
/// 1 MiB.
pub const DMA_BUDGET: usize = 1 << 20;

/// The most buffers one driver can hold at once (each takes at least a
/// page, so the budget allows 256 anyway).
pub const MAX_BUFFERS: usize = DMA_BUDGET / PAGE_SIZE;

/// The most memory one GPU driver's backings can take: 32 MiB, two
/// screens of 1920 by 1080. Backings it dropped after attaching them
/// count until it is gone: the device may still read them.
pub const BACKING_BUDGET: usize = 32 << 20;

/// The most backings one driver can hold at once.
pub const MAX_BACKINGS: usize = 16;

/// What `virtqueue.queue` handles stand for: the queue's index on the
/// driver's device.
pub struct QueueHandle;

/// The bytes of memory `buffer` takes: whole pages.
fn footprint(buffer: &Buffer) -> usize {
    (buffer.size() as usize).next_multiple_of(PAGE_SIZE)
}

impl Guest {
    /// The virtio device the guest drives: its claim's device, its
    /// register window and its memory.
    fn virtio(&self) -> Result<(&'static Device, &'static dyn Mmio, &'static dyn Dma)> {
        let device = self.device()?;
        match device.kind {
            Kind::Virtio { io, dma, .. } => Ok((device, io, dma)),
            Kind::Registers { .. } => bail!("{} is not a virtio device", device.name),
        }
    }

    /// The device's session, once the driver started it.
    fn session(&mut self) -> Result<&mut Session> {
        let name = self.name.clone();
        self.device
            .as_mut()
            .and_then(|claim| claim.session.as_mut())
            .ok_or_else(|| format_err!("{name} has not started its device"))
    }

    /// The queue that `handle` stands for, by index.
    fn queue_index(&mut self, handle: &Resource<QueueHandle>) -> Result<usize> {
        let index = handle.rep() as usize;
        if index >= self.session()?.queues() {
            bail!("an unknown queue");
        }
        Ok(index)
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

    /// The next chain the device is done with on queue `index`. A device
    /// that hands back something that was not in flight traps its driver:
    /// the device is reset when the driver goes.
    fn pop_used(&mut self, index: usize) -> Result<Option<virtqueue::Used>> {
        match self.session()?.pop_used(index) {
            Ok(Some(used)) => Ok(Some(self.give_back(used)?)),
            Ok(None) => Ok(None),
            Err(e) => bail!("{e}"),
        }
    }
}

impl device::Host for Guest {
    fn device_type(&mut self) -> Result<u32> {
        match self.virtio()?.0.kind {
            Kind::Virtio { device_type, .. } => Ok(device_type),
            Kind::Registers { .. } => unreachable!("checked by virtio()"),
        }
    }

    fn features(&mut self) -> Result<u64> {
        let (device, io, _) = self.virtio()?;
        let Kind::Virtio { device_type, .. } = device.kind else {
            unreachable!("checked by virtio()")
        };
        Ok(transport::device_features(io) & squire_virtio::driver_features(device_type))
    }

    fn start(
        &mut self,
        features: u64,
        sizes: Vec<u16>,
    ) -> Result<Result<Vec<Resource<QueueHandle>>, String>> {
        let (device, io, dma) = self.virtio()?;
        let claim = self.device.as_mut().expect("checked by virtio()");
        if claim.session.is_some() {
            return Ok(Err(format!("{} is started already", device.name)));
        }
        match Session::start(io, dma, features, &sizes) {
            Ok(session) => {
                let queues = (0..session.queues() as u32).map(Resource::new_own).collect();
                claim.session = Some(session);
                Ok(Ok(queues))
            }
            Err(e) => Ok(Err(e.to_string())),
        }
    }

    fn config_generation(&mut self) -> Result<u32> {
        let (_, io, _) = self.virtio()?;
        Ok(io.read32(transport::CONFIG_GENERATION))
    }

    fn read_config(&mut self, offset: u32, width: u8) -> Result<u32> {
        let (device, io, _) = self.virtio()?;
        transport::read_config(io, offset, width).ok_or_else(|| {
            format_err!(
                "{}'s driver read {width} bytes at {offset:#x}, which is not a field of its configuration",
                device.name
            )
        })
    }

    fn write_config(&mut self, offset: u32, width: u8, value: u32) -> Result<()> {
        let (device, io, _) = self.virtio()?;
        transport::write_config(io, offset, width, value).ok_or_else(|| {
            format_err!(
                "{}'s driver wrote {value:#x} to {width} bytes at {offset:#x}, which is not a field of its configuration",
                device.name
            )
        })
    }
}

impl Guest {
    /// The GPU the guest drives, and its memory.
    fn gpu(&self) -> Result<(&'static crate::devices::Device, &'static dyn Dma)> {
        let (device, _, dma) = self.virtio()?;
        match device.kind {
            Kind::Virtio {
                device_type: device_type::GPU,
                ..
            } => Ok((device, dma)),
            _ => bail!("{} is not a GPU", device.name),
        }
    }
}

impl gpu::Host for Guest {
    fn allocate_backing(&mut self, size: u32) -> Result<Result<Resource<Backing>, String>> {
        let (_, dma) = self.gpu()?;
        let pages = (size as usize).div_ceil(PAGE_SIZE) * PAGE_SIZE;
        if self.backing_used + pages > BACKING_BUDGET || self.backings.is_full() {
            return Ok(Err(format!(
                "a GPU's driver has at most {} backings of {} MiB in all",
                MAX_BACKINGS,
                BACKING_BUDGET >> 20
            )));
        }
        let backing = match Backing::new(dma, size) {
            Ok(backing) => backing,
            Err(e) => return Ok(Err(e.to_string())),
        };
        self.backing_used += backing.footprint();
        self.backings.insert(backing)
    }

    /// Make the request with the backing's addresses, and wait for its
    /// reply as `queue.wait` waits.
    async fn attach_backing(
        &mut self,
        resource_id: u32,
        backing: Resource<Backing>,
    ) -> Result<Result<(), String>> {
        let (device, dma) = self.gpu()?;
        let name = self.name.clone();
        let Some(session) = self.device.as_mut().and_then(|claim| claim.session.as_mut()) else {
            bail!("{name} has not started its device");
        };
        let backing = self.backings.get_mut(&backing)?;
        match session.attach_backing(dma, resource_id, backing) {
            Ok(()) => {}
            Err(e @ (AttachError::Busy | AttachError::NoMemory)) => return Ok(Err(e.to_string())),
            Err(AttachError::NotGpu) => bail!("{name} started its GPU without a control queue"),
        }
        loop {
            let session = self.session()?;
            session.acknowledge_interrupt();
            match session.attach_reply() {
                Ok(Some(squire_virtio::gpu::cmd::OK_NODATA)) => return Ok(Ok(())),
                Ok(Some(reply)) => {
                    return Ok(Err(format!(
                        "the GPU refused to attach memory to resource {resource_id} (reply {reply:#06x})"
                    )));
                }
                Ok(None) => {}
                Err(e) => bail!("{e}"),
            }
            let wait = self.scheduler.wait(device.irq);
            device.interrupt.unmask();
            wait.await;
        }
    }
}

impl gpu::HostBacking for Guest {
    fn size(&mut self, backing: Resource<Backing>) -> Result<u32> {
        Ok(self.backings.get(&backing)?.size())
    }

    fn write(&mut self, backing: Resource<Backing>, offset: u32, bytes: Vec<u8>) -> Result<()> {
        let backing = self.backings.get_mut(&backing)?;
        backing.write(offset, &bytes).map_err(|e| format_err!("{e}"))
    }

    fn write_rows(
        &mut self,
        backing: Resource<Backing>,
        offset: u32,
        stride: u32,
        row_len: u32,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let backing = self.backings.get_mut(&backing)?;
        backing
            .write_rows(offset, stride, row_len, &bytes)
            .map_err(|e| format_err!("{e}"))
    }

    /// A backing that was attached stays with the device until it is reset
    /// (and stays counted); the rest go now.
    fn drop(&mut self, backing: Resource<Backing>) -> Result<()> {
        let backing = self.backings.remove(&backing)?;
        if !backing.attached() {
            self.backing_used -= backing.footprint();
            return Ok(());
        }
        match self.device.as_mut().and_then(|claim| claim.session.as_mut()) {
            Some(session) => session.retire(backing),
            // Attached means started: the device was reset already.
            None => drop(backing),
        }
        Ok(())
    }
}

impl dma::Host for Guest {
    fn allocate(&mut self, size: u32) -> Result<Result<Resource<Buffer>, String>> {
        let (_, _, dma) = self.virtio()?;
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
        let index = self.queue_index(&queue)?;
        Ok(u32::from(self.session()?.queue(index).expect("checked").size()))
    }

    fn room(&mut self, queue: Resource<QueueHandle>) -> Result<u32> {
        let index = self.queue_index(&queue)?;
        Ok(self.session()?.queue(index).expect("checked").room() as u32)
    }

    /// The chain's buffers become the queue's: the guest's handles to them
    /// were moved into this call, and they leave the guest's table here.
    /// A chain the queue refuses traps the driver (`room` says how much
    /// fits; the rest are bugs).
    fn submit(&mut self, queue: Resource<QueueHandle>, chain: Vec<virtqueue::Part>) -> Result<u32> {
        let index = self.queue_index(&queue)?;
        let mut parts = Vec::with_capacity(chain.len());
        for part in chain {
            parts.push(Part {
                buffer: self.buffers.remove(&part.buffer)?,
                len: part.len,
                device_writes: part.device_writes,
            });
        }
        let name = self.name.clone();
        match self.session()?.submit(index, parts) {
            Ok(token) => Ok(u32::from(token)),
            // The buffers go with the driver; still counted until then.
            Err((e, _)) => bail!("{name} submitted a bad chain: {e}"),
        }
    }

    fn poll(&mut self, queue: Resource<QueueHandle>) -> Result<Option<virtqueue::Used>> {
        let index = self.queue_index(&queue)?;
        self.pop_used(index)
    }

    /// Wait for the device's interrupt until the queue has a chain to give
    /// back. The interrupt is acknowledged before the queue is looked at,
    /// so a chain the device finishes after that raises it again; the
    /// line is unmasked only while the driver waits, as for
    /// `squire:hw/irq`.
    async fn wait(&mut self, queue: Resource<QueueHandle>) -> Result<virtqueue::Used> {
        let index = self.queue_index(&queue)?;
        let device = self.device()?;
        loop {
            self.session()?.acknowledge_interrupt();
            if let Some(used) = self.pop_used(index)? {
                return Ok(used);
            }
            let wait = self.scheduler.wait(device.irq);
            device.interrupt.unmask();
            wait.await;
        }
    }

    /// `wait`, with the device's interrupt and the deadline racing: the
    /// line is masked again if the deadline wins.
    async fn wait_up_to(
        &mut self,
        queue: Resource<QueueHandle>,
        timeout_ns: u64,
    ) -> Result<Option<virtqueue::Used>> {
        let index = self.queue_index(&queue)?;
        let device = self.device()?;
        let deadline = self.scheduler.now_ns().saturating_add(timeout_ns);
        loop {
            self.session()?.acknowledge_interrupt();
            if let Some(used) = self.pop_used(index)? {
                return Ok(Some(used));
            }
            if self.scheduler.now_ns() >= deadline {
                return Ok(None);
            }
            let mut wait = core::pin::pin!(self.scheduler.wait(device.irq));
            let mut sleep = core::pin::pin!(self.scheduler.sleep_until(deadline));
            device.interrupt.unmask();
            let interrupted = core::future::poll_fn(|cx| {
                if wait.as_mut().poll(cx).is_ready() {
                    Poll::Ready(true)
                } else if sleep.as_mut().poll(cx).is_ready() {
                    Poll::Ready(false)
                } else {
                    Poll::Pending
                }
            })
            .await;
            if !interrupted {
                device.interrupt.mask();
            }
        }
    }

    fn drop(&mut self, _: Resource<QueueHandle>) -> Result<()> {
        // The queue lives as long as the device is started: until the
        // driver goes.
        Ok(())
    }
}
