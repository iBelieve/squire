//! Devices that drivers get: a device's registers and its interrupt line,
//! as `squire:hw/device` (`wit/hw.wit`) hands them to the one component the
//! composition graph links to the device, or a virtio device, as
//! `squire:virtio/device` (`wit/virtio.wit`) hands it out, with the kernel
//! in charge of its queues and memory (see [`crate::virtio`]). Or a USB
//! host controller, as `squire:usb/host` (see [`crate::usb`]), or a
//! network card, as `squire:nic/card` (see [`crate::nic`]).
//!
//! The platform says which devices there are ([`Platform::devices`]) and
//! does the actual register access and interrupt masking ([`DeviceIo`],
//! [`Interrupt`]). This module checks what a driver asks for against the
//! device's [`Register`] list first: a driver can touch only those
//! registers, and write only the bits of them that the list allows. A
//! driver that tries more traps, and the kernel is none the worse. Drivers
//! of the other kinds get no registers at all.
//!
//! [`Platform::devices`]: crate::Platform::devices

use crate::capabilities::named_imports::squire::hw::device;
use crate::capabilities::squire::hw::{irq, mmio};
use crate::nic::NetworkCard;
use crate::{Guest, Platform};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;
use squire_sched::{Handle, Signal};
use squire_usb::Controller;
use squire_virtio::{Dma, Mmio, Session};
use wasmtime::component::Resource;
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
    /// A USB host controller, through `squire:usb/host`: the kernel drives
    /// it, and the driver gets the devices plugged into it.
    Usb {
        /// Its registers, which only the kernel touches.
        registers: &'static dyn squire_usb::Registers,
        /// Where its rings and the data of its transfers go.
        dma: &'static dyn Dma,
    },
    /// A network card, through `squire:nic/card`: the kernel drives it, and
    /// the driver gets frames in and out.
    NetworkCard(&'static dyn NetworkCard),
}

/// A device that a driver can be given.
pub struct Device {
    /// Its name, which the graph links a driver to (`uart`,
    /// `virtio-rng`).
    pub name: &'static str,
    /// Its IDs, the most specific first: `virtio:rng`, or `dt:arm,pl011`
    /// for what the device tree says. A driver gets the device only through
    /// an import that says it is for one of them ([`Device::is_for`]).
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
            Kind::Usb { .. } => crate::USB_HOST,
            Kind::NetworkCard(_) => crate::NETWORK_CARD,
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
            Kind::Virtio { .. } | Kind::Usb { .. } | Kind::NetworkCard(_) => {
                bail!("{} has no registers for its driver", self.name)
            }
        }
    }

    /// Wait for its interrupt, until `deadline` at the latest. Returns
    /// whether it came. The line is unmasked only meanwhile.
    pub(crate) async fn interrupted_by(&self, scheduler: &Handle, deadline: u64) -> bool {
        let mut wait = core::pin::pin!(scheduler.wait(self.irq));
        let mut sleep = core::pin::pin!(scheduler.sleep_until(deadline));
        self.interrupt.unmask();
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
            self.interrupt.mask();
        }
        interrupted
    }
}

/// A wait for a device's interrupt under way. When it ends, or the driver
/// goes, the line is masked: nobody listens to it.
pub(crate) struct Waiting {
    device: &'static Device,
    waiting: Arc<AtomicBool>,
}

impl Waiting {
    /// Fails if there is one for the device: two would mask the line for
    /// each other.
    pub(crate) fn start(device: &'static Device, waiting: Arc<AtomicBool>) -> Result<Self> {
        if waiting.swap(true, Ordering::AcqRel) {
            bail!("a wait for {} is under way already", device.name);
        }
        Ok(Waiting { device, waiting })
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.device.interrupt.mask();
        self.waiting.store(false, Ordering::Release);
    }
}

/// Whether `interface` is one that a device provides ([`Device::interface`]).
pub(crate) fn is_a_device(interface: &str) -> bool {
    [
        crate::DEVICE,
        crate::VIRTIO_DEVICE,
        crate::USB_HOST,
        crate::NETWORK_CARD,
    ]
    .contains(&interface)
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
    /// The USB controller, likewise.
    pub(crate) controller: Option<Controller>,
    /// Whether a wait for its interrupt is under way.
    pub(crate) waiting: Arc<AtomicBool>,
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
            controller: None,
            waiting: Arc::default(),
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
        if let Some(controller) = self.controller.take() {
            drop(controller);
            crate::log!(
                self.platform,
                "wasm: reset {} as its driver went",
                self.device.name
            );
        }
        // A driver that is gone cannot handle its interrupt any more.
        self.device.interrupt.mask();
        self.device.irq.take();
        self.device.claimed.store(false, Ordering::Release);
    }
}

/// The most values `write32-each`, `read-bytes` and `write-bytes` move in one
/// call. They run without a break (no other task runs meanwhile), so they
/// have to be short.
pub const MAX_EACH: usize = 4096;

/// Fail unless the driver may read the register at `offset` of `device`.
fn check_read(device: &Device, offset: u32) -> Result<()> {
    if !device.register(offset)?.read {
        bail!(
            "{}'s driver may not read its register at {offset:#x}",
            device.name
        );
    }
    Ok(())
}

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

/// Fail unless `len` bytes are what one call of `read-bytes` or `write-bytes`
/// moves: whole registers, and not too many.
fn check_len(device: &Device, len: usize) -> Result<()> {
    if !len.is_multiple_of(4) || len > 4 * MAX_EACH {
        bail!(
            "{}'s driver moved {len} bytes at once (whole registers of 4, and at most {})",
            device.name,
            4 * MAX_EACH
        );
    }
    Ok(())
}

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
        check_read(device, offset)?;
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

    fn read_bytes(&mut self, registers: Resource<Registers>, offset: u32, len: u32) -> Result<Vec<u8>> {
        let device = self.device(Slot(registers.rep()))?;
        check_read(device, offset)?;
        check_len(device, len as usize)?;
        let io = device.io()?;
        let mut data = Vec::with_capacity(len as usize);
        for _ in 0..len / 4 {
            data.extend(io.read32(offset).to_le_bytes());
        }
        Ok(data)
    }

    fn write_bytes(&mut self, registers: Resource<Registers>, offset: u32, data: Vec<u8>) -> Result<()> {
        let device = self.device(Slot(registers.rep()))?;
        let register = device.register(offset)?;
        check_len(device, data.len())?;
        let (words, _) = data.as_chunks::<4>();
        for word in words {
            check_write(device, register, u32::from_le_bytes(*word))?;
        }
        let io = device.io()?;
        for word in words {
            io.write32(offset, u32::from_le_bytes(*word));
        }
        Ok(())
    }

    fn drop(&mut self, _: Resource<Registers>) -> Result<()> {
        Ok(())
    }
}

impl irq::Host for Guest {}

impl irq::HostLine for Guest {
    /// Unmask the line and wait for the platform's interrupt handler to
    /// raise its signal, or for the time to pass. If the driver is gone meanwhile, the claim masks
    /// the line again.
    async fn wait_up_to(&mut self, line: Resource<Line>, timeout_ns: u64) -> Result<bool> {
        let device = self.device(Slot(line.rep()))?;
        let deadline = self.scheduler.now_ns().saturating_add(timeout_ns);
        Ok(device.interrupted_by(&self.scheduler, deadline).await)
    }

    fn drop(&mut self, _: Resource<Line>) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Claim, Device, DeviceIo, Interrupt, Kind, MAX_EACH, Register, check_len};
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
    fn data_moves_in_whole_registers_and_not_too_much_at_once() {
        for len in [0, 4, 512, 4 * MAX_EACH] {
            assert!(check_len(&DEVICE, len).is_ok(), "{len}");
        }
        for len in [1, 511, 4 * MAX_EACH + 4] {
            assert!(check_len(&DEVICE, len).is_err(), "{len}");
        }
    }

    #[test]
    fn only_listed_registers_are_there() {
        assert!(DEVICE.register(4).is_ok());
        assert!(DEVICE.register(0).is_err());
        assert!(DEVICE.register(8).is_err());
    }
}
