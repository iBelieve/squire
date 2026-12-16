//! Devices that drivers get (milestone 7): a device's registers and its
//! interrupt line, as `squire:hw/device` (`wit/hw.wit`) hands them to the
//! one component the composition graph links to the device.
//!
//! The platform says which devices there are ([`Platform::devices`]) and
//! does the actual register access and interrupt masking ([`DeviceIo`]).
//! This module checks what a driver asks for against the device's
//! [`Register`] list first: a driver can touch only those registers, and
//! write only the bits of them that the list allows. A driver that tries
//! more traps, and the kernel is none the worse.
//!
//! [`Platform::devices`]: crate::Platform::devices

use crate::Guest;
use crate::capabilities::squire::hw::{device, irq, mmio};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use squire_sched::Signal;
use wasmtime::component::Resource;
use wasmtime::{Result, bail, format_err};

/// Access to a device's hardware, which only the platform can do.
pub trait DeviceIo: Sync {
    /// Read the 32-bit register at byte `offset`. The offset is one of the
    /// device's [`Register`]s, and readable.
    fn read32(&self, offset: u32) -> u32;

    /// Write `value` to the 32-bit register at byte `offset`. The offset is
    /// one of the device's [`Register`]s, and `value` only has bits it may
    /// write.
    fn write32(&self, offset: u32, value: u32);

    /// Let the device's interrupt through. When it fires, the platform
    /// masks it again and raises the device's [`Device::irq`] signal.
    fn unmask_irq(&self);

    /// Keep the device's interrupt out.
    fn mask_irq(&self);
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

/// A device that a driver can be given.
pub struct Device {
    /// Its name, which the graph links a driver to (`uart`).
    pub name: &'static str,
    /// What it is, as the device tree says (`arm,pl011`).
    pub compatible: &'static str,
    /// The registers a driver may use. The rest are the kernel's, or
    /// nobody's.
    pub registers: &'static [Register],
    pub io: &'static dyn DeviceIo,
    /// Raised when its interrupt fires.
    pub irq: &'static Signal,
    /// Whether a driver has it.
    claimed: AtomicBool,
}

impl Device {
    pub const fn new(
        name: &'static str,
        compatible: &'static str,
        registers: &'static [Register],
        io: &'static dyn DeviceIo,
        irq: &'static Signal,
    ) -> Self {
        Device {
            name,
            compatible,
            registers,
            io,
            irq,
            claimed: AtomicBool::new(false),
        }
    }

    /// The register at `offset`, if the driver may use it.
    fn register(&self, offset: u32) -> Result<&Register> {
        self.registers
            .iter()
            .find(|r| r.offset == offset)
            .ok_or_else(|| format_err!("{} has no register at {offset:#x} for its driver", self.name))
    }
}

/// A device that an instance holds, from when it is linked to it until its
/// store is dropped. One instance at a time can hold a device.
pub struct Claim(&'static Device);

impl Claim {
    /// Take `device` for an instance, unless another one has it.
    pub fn new(device: &'static Device) -> Result<Claim, String> {
        if device
            .claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(alloc::format!("the device {} has a driver already", device.name));
        }
        // Whatever the last driver left behind.
        device.io.mask_irq();
        device.irq.take();
        Ok(Claim(device))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // A driver that is gone cannot handle its interrupt any more.
        self.0.io.mask_irq();
        self.0.irq.take();
        self.0.claimed.store(false, Ordering::Release);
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

/// A driver's handles to its device's registers and line all have this
/// representation: a driver has one device.
const REP: u32 = 0;

/// What `mmio.registers` handles stand for (in the guest's store data).
pub struct Registers;

/// What `irq.line` handles stand for.
pub struct Line;

impl Guest {
    fn device(&self) -> Result<&'static Device> {
        match &self.device {
            Some(Claim(device)) => Ok(device),
            None => bail!("{} has no device", self.name),
        }
    }
}

impl device::Host for Guest {
    fn compatible(&mut self) -> Result<String> {
        Ok(self.device()?.compatible.into())
    }

    fn mmio(&mut self) -> Result<Resource<Registers>> {
        self.device()?;
        Ok(Resource::new_own(REP))
    }

    fn interrupt(&mut self) -> Result<Resource<Line>> {
        self.device()?;
        Ok(Resource::new_own(REP))
    }
}

impl mmio::Host for Guest {}

impl mmio::HostRegisters for Guest {
    fn read32(&mut self, _: Resource<Registers>, offset: u32) -> Result<u32> {
        let device = self.device()?;
        if !device.register(offset)?.read {
            bail!(
                "{}'s driver may not read its register at {offset:#x}",
                device.name
            );
        }
        Ok(device.io.read32(offset))
    }

    fn write32(&mut self, _: Resource<Registers>, offset: u32, value: u32) -> Result<()> {
        let device = self.device()?;
        let register = device.register(offset)?;
        check_write(device, register, value)?;
        device.io.write32(offset, value);
        Ok(())
    }

    fn write32_each(&mut self, _: Resource<Registers>, offset: u32, values: Vec<u32>) -> Result<()> {
        let device = self.device()?;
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
        for value in values {
            device.io.write32(offset, value);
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
    /// raise its signal. If the driver is gone meanwhile, the claim masks
    /// the line again.
    async fn wait(&mut self, _: Resource<Line>) -> Result<()> {
        let device = self.device()?;
        let wait = self.scheduler.wait(device.irq);
        device.io.unmask_irq();
        wait.await;
        Ok(())
    }

    fn drop(&mut self, _: Resource<Line>) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Claim, Device, DeviceIo, Register};
    use core::sync::atomic::{AtomicU32, Ordering};
    use squire_sched::Signal;

    struct FakeIo {
        masked: AtomicU32,
    }

    impl DeviceIo for FakeIo {
        fn read32(&self, _: u32) -> u32 {
            0
        }
        fn write32(&self, _: u32, _: u32) {}
        fn unmask_irq(&self) {
            self.masked.store(0, Ordering::Relaxed);
        }
        fn mask_irq(&self) {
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
    static DEVICE: Device = Device::new("fake", "test,fake", &REGISTERS, &IO, &IRQ);

    #[test]
    fn a_device_has_one_driver_at_a_time() {
        let claim = Claim::new(&DEVICE).unwrap();
        assert_eq!(IO.masked.load(Ordering::Relaxed), 1);
        let Err(e) = Claim::new(&DEVICE) else {
            panic!("claimed twice");
        };
        assert_eq!(e, "the device fake has a driver already");
        // A driver that goes leaves its line masked and its signal down.
        IO.unmask_irq();
        IRQ.raise();
        drop(claim);
        assert_eq!(IO.masked.load(Ordering::Relaxed), 1);
        assert!(!IRQ.is_raised());
        drop(Claim::new(&DEVICE).unwrap());
    }

    #[test]
    fn only_listed_registers_are_there() {
        assert!(DEVICE.register(4).is_ok());
        assert!(DEVICE.register(0).is_err());
        assert!(DEVICE.register(8).is_err());
    }
}
