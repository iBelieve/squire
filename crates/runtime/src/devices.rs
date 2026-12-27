//! Devices that drivers get: a device's registers and its interrupt line,
//! as `squire:hw/device` (`wit/hw.wit`) hands them to the one component the
//! composition graph links to the device, or a virtio device, as
//! `squire:virtio/device` (`wit/virtio.wit`) hands it out, with the kernel
//! in charge of its queues and memory (see [`crate::virtio`]).
//!
//! The platform says which devices there are ([`Platform::devices`]) and
//! does the actual register access and interrupt masking ([`DeviceIo`],
//! [`Interrupt`]). This module checks what a driver asks for against the
//! device's [`Register`] list first: a driver can touch only those
//! registers, and write only the bits of them that the list allows. A
//! driver that tries more traps, and the kernel is none the worse. A virtio
//! driver gets no registers at all.
//!
//! [`Platform::devices`]: crate::Platform::devices

use crate::capabilities::named_imports::squire::hw::device;
use crate::capabilities::squire::hw::{irq, mmio};
use crate::virtio::Listening;
use crate::{Guest, Platform};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use squire_sched::Signal;
use squire_virtio::{Dma, Mmio, Session};
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime::{Result, bail, format_err};

/// Access to a device's registers, which only the platform can do.
pub trait DeviceIo: Sync {
    /// Read the 32-bit register at byte `offset`. The offset is one of the
    /// device's [`Register`]s, and readable.
    fn read32(&self, offset: u32) -> u32;

    /// Write `value` to the 32-bit register at byte `offset`. The offset is
    /// one of the device's [`Register`]s, and `value` only has bits it may
    /// write.
    fn write32(&self, offset: u32, value: u32);
}

/// A device's interrupt line, which only the platform can mask.
pub trait Interrupt: Sync {
    /// Let the interrupt through. When it fires, the platform masks it
    /// again and raises the device's [`Device::irq`] signal.
    fn unmask(&self);

    /// Keep the interrupt out.
    fn mask(&self);
}

/// One register a driver may use.
#[derive(Clone, Copy, Debug)]
pub struct Register {
    /// Its byte offset from the device's base. A multiple of 4.
    pub offset: u32,
    /// Whether the driver may read it.
    pub read: bool,
    /// The bits the driver may write (none: it may not write it).
    pub write: u32,
}

/// What kind of device it is, and what its driver gets.
pub enum Kind {
    /// Registers the driver reads and writes itself, through
    /// `squire:hw/device`.
    Registers {
        /// The registers a driver may use. The rest are the kernel's, or
        /// nobody's.
        registers: &'static [Register],
        io: &'static dyn DeviceIo,
    },
    /// A virtio-mmio device, through `squire:virtio/device`: the kernel
    /// drives the transport, and the driver gets queues and buffers.
    Virtio {
        /// Its register window, which only the kernel touches.
        io: &'static dyn Mmio,
        /// Where its queues and its driver's buffers come from.
        dma: &'static dyn Dma,
    },
}

/// A device that a driver can be given.
pub struct Device {
    /// Its name, which the graph links a driver to (`uart`,
    /// `virtio-rng`).
    pub name: &'static str,
    /// Its IDs, the most specific first: `virtio:rng`,
    /// `virtio:input/keyboard` then `virtio:input`, or `dt:arm,pl011` for
    /// what the device tree says. A driver gets the device only through an
    /// import that says it is for one of them ([`Device::is_for`]).
    pub ids: &'static [&'static str],
    pub kind: Kind,
    pub interrupt: &'static dyn Interrupt,
    /// Raised when its interrupt fires.
    pub irq: &'static Signal,
    /// Whether a driver has it.
    claimed: AtomicBool,
}

impl Device {
    pub const fn new(
        name: &'static str,
        ids: &'static [&'static str],
        kind: Kind,
        interrupt: &'static dyn Interrupt,
        irq: &'static Signal,
    ) -> Self {
        Device {
            name,
            ids,
            kind,
            interrupt,
            irq,
            claimed: AtomicBool::new(false),
        }
    }

    /// The interface its driver imports to get it.
    pub fn interface(&self) -> &'static str {
        match self.kind {
            Kind::Registers { .. } => crate::DEVICE,
            Kind::Virtio { .. } => crate::VIRTIO_DEVICE,
        }
    }

    /// Fail unless a driver's import `name`, which says it is for the
    /// device `id` (its `@external-id`), can have this device.
    pub fn is_for(&self, name: &str, id: Option<&str>) -> Result<(), String> {
        match id {
            Some(id) if self.ids.contains(&id) => Ok(()),
            Some(id) => Err(alloc::format!(
                "its import {name} is for {id}, and {} is {}",
                self.name,
                self.ids.join(" or ")
            )),
            None => Err(alloc::format!(
                "its import {name} does not say which device it is for, so it cannot have {} (say it with `for` on a Squire use line, or `@external-id` in WIT)",
                self.name
            )),
        }
    }

    /// The register at `offset`, if the driver may use it.
    fn register(&self, offset: u32) -> Result<&Register> {
        let Kind::Registers { registers, .. } = &self.kind else {
            bail!("{} has no registers for its driver", self.name);
        };
        registers
            .iter()
            .find(|r| r.offset == offset)
            .ok_or_else(|| format_err!("{} has no register at {offset:#x} for its driver", self.name))
    }

    /// Its registers' access, if it is that kind of device.
    fn io(&self) -> Result<&'static dyn DeviceIo> {
        match self.kind {
            Kind::Registers { io, .. } => Ok(io),
            Kind::Virtio { .. } => bail!(
                "{} is a virtio device, with no registers for its driver",
                self.name
            ),
        }
    }
}

/// The interfaces of the resources that `interface`, a device's (see
/// [`Device::interface`]), hands out. A driver imports them too, and its
/// link to the device covers them. Other interfaces have none.
pub(crate) fn resource_interfaces(interface: &str) -> &'static [&'static str] {
    match interface {
        crate::DEVICE => &crate::DEVICE_TYPES,
        crate::VIRTIO_DEVICE => &crate::VIRTIO_TYPES,
        _ => &[],
    }
}

/// A device that an instance holds, from when it is linked to it until its
/// store is dropped. One instance at a time can hold a device, and an
/// instance holds one for each of its device imports: its number among them
/// is its [`Slot`].
pub struct Claim {
    pub(crate) device: &'static Device,
    platform: &'static dyn Platform,
    /// The virtio device, once its driver started it. Dropped first, which
    /// resets the device before its memory goes back.
    pub(crate) session: Option<Session>,
    /// What the waits for it share.
    pub(crate) heard: Arc<crate::virtio::Heard>,
}

impl Claim {
    /// Take `device` for an instance, unless another one has it.
    pub fn new(device: &'static Device, platform: &'static dyn Platform) -> Result<Claim, String> {
        if device
            .claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(alloc::format!("the device {} has a driver already", device.name));
        }
        // Whatever the last driver left behind.
        device.interrupt.mask();
        device.irq.take();
        Ok(Claim {
            device,
            platform,
            session: None,
            heard: Arc::default(),
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Reset a virtio device, and only then free its rings and the
        // buffers it still had.
        if let Some(mut session) = self.session.take() {
            let in_flight: usize = (0..session.queues())
                .filter_map(|i| session.queue(i).map(|q| q.in_flight()))
                .sum();
            drop(session);
            crate::log!(
                self.platform,
                "wasm: reset {} as its driver went (requests in flight: {in_flight})",
                self.device.name
            );
        }
        // A driver that is gone cannot handle its interrupt any more.
        self.device.interrupt.mask();
        self.device.irq.take();
        self.device.claimed.store(false, Ordering::Release);
    }
}

/// The most values `write32-each` writes in one call. It runs without a
/// break (no other task runs meanwhile), so it has to be short.
pub const MAX_EACH: usize = 4096;

/// Whether the driver may write `value` to `register` of `device`.
fn check_write(device: &Device, register: &Register, value: u32) -> Result<()> {
    if register.write == 0 || value & !register.write != 0 {
        bail!(
            "{}'s driver may not write {value:#x} to its register at {:#x} (only bits {:#x})",
            device.name,
            register.offset,
            register.write
        );
    }
    Ok(())
}

/// Which of its driver's devices one is: its index in `Guest::devices`.
/// Each device import is linked with its device's, and a handle to a
/// device's registers or line has it as its representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot(pub(crate) u32);

impl Slot {
    /// That of a device the machine does not have, which its driver can do
    /// without: every use of it traps.
    pub(crate) const NONE: Slot = Slot(u32::MAX);
}

/// What `mmio.registers` handles stand for (in the guest's store data).
pub struct Registers;

/// What `irq.line` handles stand for.
pub struct Line;

impl Guest {
    pub(crate) fn device(&self, slot: Slot) -> Result<&'static Device> {
        match self.devices.get(slot.0 as usize) {
            Some(claim) => Ok(claim.device),
            None => bail!("{} has no such device", self.name),
        }
    }
}

impl device::Host for Guest {
    fn mmio(&mut self, slot: Slot) -> Result<Resource<Registers>> {
        self.device(slot)?.io()?;
        Ok(Resource::new_own(slot.0))
    }

    fn interrupt(&mut self, slot: Slot) -> Result<Resource<Line>> {
        self.device(slot)?;
        Ok(Resource::new_own(slot.0))
    }
}

impl mmio::Host for Guest {}

impl mmio::HostRegisters for Guest {
    fn read32(&mut self, registers: Resource<Registers>, offset: u32) -> Result<u32> {
        let device = self.device(Slot(registers.rep()))?;
        if !device.register(offset)?.read {
            bail!(
                "{}'s driver may not read its register at {offset:#x}",
                device.name
            );
        }
        Ok(device.io()?.read32(offset))
    }

    fn write32(&mut self, registers: Resource<Registers>, offset: u32, value: u32) -> Result<()> {
        let device = self.device(Slot(registers.rep()))?;
        let register = device.register(offset)?;
        check_write(device, register, value)?;
        device.io()?.write32(offset, value);
        Ok(())
    }

    fn write32_each(&mut self, registers: Resource<Registers>, offset: u32, values: Vec<u32>) -> Result<()> {
        let device = self.device(Slot(registers.rep()))?;
        let register = device.register(offset)?;
        if values.len() > MAX_EACH {
            bail!(
                "{}'s driver wrote {} values at once (at most {MAX_EACH})",
                device.name,
                values.len()
            );
        }
        for &value in &values {
            check_write(device, register, value)?;
        }
        let io = device.io()?;
        for value in values {
            io.write32(offset, value);
        }
        Ok(())
    }

    fn drop(&mut self, _: Resource<Registers>) -> Result<()> {
        Ok(())
    }
}

impl irq::Host for Guest {}

impl irq::HostLine for Guest {
    fn drop(&mut self, _: Resource<Line>) -> Result<()> {
        Ok(())
    }
}

impl<T> irq::HostLineWithStore<T> for HasSelf<Guest> {
    /// Unmask the line and wait for the platform's interrupt handler to
    /// raise its signal. The driver runs meanwhile, so this holds none of the
    /// driver's state while it waits.
    async fn wait(accessor: &Accessor<T, Self>, line: Resource<Line>) -> Result<()> {
        let (device, scheduler, listening) = accessor.with(|mut access| -> Result<_> {
            let guest = access.get();
            let slot = Slot(line.rep());
            let device = guest.device(slot)?;
            let listening = Listening::start(device, guest.devices[slot.0 as usize].heard.clone());
            Ok((device, guest.scheduler.clone(), listening))
        })?;
        listening.interrupt(scheduler.wait(device.irq)).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Claim, Device, DeviceIo, Interrupt, Kind, Listening, Register};
    use core::sync::atomic::{AtomicU32, Ordering};
    use squire_sched::Signal;

    struct NoPlatform;

    impl squire_sched::Clock for NoPlatform {
        fn now_ns(&self) -> u64 {
            0
        }
        fn idle(&self, _: Option<u64>) {}
    }

    impl crate::Platform for NoPlatform {
        fn log(&self, _: core::fmt::Arguments<'_>) {}
        fn guest_line(&self, _: &str, _: &str) {}
        fn report(&self, _: &str, _: &str) {}
        fn unix_time(&self) -> u64 {
            0
        }
        fn set_unix_time(&self, _: u64) {}
    }

    struct FakeIo {
        masked: AtomicU32,
    }

    impl DeviceIo for FakeIo {
        fn read32(&self, _: u32) -> u32 {
            0
        }
        fn write32(&self, _: u32, _: u32) {}
    }

    impl Interrupt for FakeIo {
        fn unmask(&self) {
            self.masked.store(0, Ordering::Relaxed);
        }
        fn mask(&self) {
            self.masked.store(1, Ordering::Relaxed);
        }
    }

    static IO: FakeIo = FakeIo {
        masked: AtomicU32::new(0),
    };
    static IRQ: Signal = Signal::new();
    static REGISTERS: [Register; 1] = [Register {
        offset: 4,
        read: true,
        write: 0xff,
    }];
    static DEVICE: Device = Device::new(
        "fake",
        &["dt:test,fake-2", "dt:test,fake"],
        Kind::Registers {
            registers: &REGISTERS,
            io: &IO,
        },
        &IO,
        &IRQ,
    );

    static LISTENED_IO: FakeIo = FakeIo {
        masked: AtomicU32::new(1),
    };
    static LISTENED_IRQ: Signal = Signal::new();
    static LISTENED: Device = Device::new(
        "listened",
        &[],
        Kind::Registers {
            registers: &[],
            io: &LISTENED_IO,
        },
        &LISTENED_IO,
        &LISTENED_IRQ,
    );

    #[test]
    fn a_device_has_one_driver_at_a_time() {
        let claim = Claim::new(&DEVICE, &NoPlatform).unwrap();
        assert_eq!(IO.masked.load(Ordering::Relaxed), 1);
        let Err(e) = Claim::new(&DEVICE, &NoPlatform) else {
            panic!("claimed twice");
        };
        assert_eq!(e, "the device fake has a driver already");
        // A driver that goes leaves its line masked and its signal down.
        IO.unmask();
        IRQ.raise();
        drop(claim);
        assert_eq!(IO.masked.load(Ordering::Relaxed), 1);
        assert!(!IRQ.is_raised());
        drop(Claim::new(&DEVICE, &NoPlatform).unwrap());
    }

    #[test]
    fn an_interrupt_ends_every_wait_for_the_device() {
        use core::future::Future;
        use core::task::{Context, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let is_masked = || LISTENED_IO.masked.load(Ordering::Relaxed) == 1;
        let raised = || {
            core::future::poll_fn(|_| match LISTENED_IRQ.take() {
                true => core::task::Poll::Ready(()),
                false => core::task::Poll::Pending,
            })
        };
        let heard = alloc::sync::Arc::default();
        let (one, two) = (
            Listening::start(&LISTENED, alloc::sync::Arc::clone(&heard)),
            Listening::start(&LISTENED, heard),
        );
        {
            let mut first = core::pin::pin!(one.interrupt(raised()));
            let mut second = core::pin::pin!(two.interrupt(raised()));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert!(second.as_mut().poll(&mut cx).is_pending());
            assert!(!is_masked());
            LISTENED_IRQ.raise();
            // The first lowers the signal, and the second has heard it as well.
            assert!(first.as_mut().poll(&mut cx).is_ready());
            assert!(!LISTENED_IRQ.is_raised());
            assert!(second.as_mut().poll(&mut cx).is_ready());
            // The next wait is for the next interrupt.
            let mut next = core::pin::pin!(two.interrupt(raised()));
            assert!(next.as_mut().poll(&mut cx).is_pending());
        }
        // The line stays unmasked until nobody listens.
        drop(one);
        assert!(!is_masked());
        drop(two);
        assert!(is_masked());
    }

    #[test]
    fn a_device_goes_only_to_an_import_for_it() {
        assert_eq!(DEVICE.is_for("port", Some("dt:test,fake")), Ok(()));
        assert_eq!(DEVICE.is_for("port", Some("dt:test,fake-2")), Ok(()));
        assert_eq!(
            DEVICE.is_for("port", Some("virtio:rng")).unwrap_err(),
            "its import port is for virtio:rng, and fake is dt:test,fake-2 or dt:test,fake"
        );
        let err = DEVICE.is_for("port", None).unwrap_err();
        assert!(
            err.starts_with("its import port does not say which device it is for"),
            "{err}"
        );
    }

    #[test]
    fn only_listed_registers_are_there() {
        assert!(DEVICE.register(4).is_ok());
        assert!(DEVICE.register(0).is_err());
        assert!(DEVICE.register(8).is_err());
    }
}
