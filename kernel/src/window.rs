//! A device's registers, for the crates that drive the device
//! (`squire-usb`, `squire-genet`).

use crate::{arch, timer};
use core::ops::Range;
use core::ptr::{read_volatile, write_volatile};

/// Where a device's registers are, mapped as device memory.
pub struct Window(Range<usize>);

impl Window {
    /// # Safety
    ///
    /// These must be a device's registers, mapped, and nothing else may use
    /// them.
    pub unsafe fn new(registers: Range<usize>) -> Window {
        Window(registers)
    }

    fn at(&self, offset: usize) -> usize {
        assert!(
            offset.is_multiple_of(4) && offset < self.0.len(),
            "register {offset:#x} is outside the device's window"
        );
        self.0.start + offset
    }

    /// Read a register, before any memory that is read after.
    fn read(&self, offset: usize) -> u32 {
        // SAFETY: a register in the device's window (checked by `at`), which
        // is ours to use (see `new`).
        let value = unsafe { read_volatile(self.at(offset) as *const u32) };
        arch::data_sync_barrier();
        value
    }

    /// Write a register, after any memory that was written before.
    fn write(&self, offset: usize, value: u32) {
        arch::data_sync_barrier();
        // SAFETY: as in `read`.
        unsafe { write_volatile(self.at(offset) as *mut u32, value) }
    }
}

impl squire_usb::Registers for Window {
    fn read32(&self, offset: usize) -> u32 {
        self.read(offset)
    }

    fn write32(&self, offset: usize, value: u32) {
        self.write(offset, value);
    }
}

impl squire_genet::Registers for Window {
    fn read32(&self, offset: usize) -> u32 {
        self.read(offset)
    }

    fn write32(&self, offset: usize, value: u32) {
        self.write(offset, value);
    }

    fn delay_us(&self, us: u64) {
        timer::delay_us(us);
    }
}
