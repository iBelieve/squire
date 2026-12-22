//! PL011 UART driver for the serial console.
//!
//! The kernel only sends, what it prints (`output.rs`); input belongs to a
//! driver component (`devices.rs`, milestone 7). The device tree says where
//! the UART is.

use core::fmt::{self, Write};
use core::ptr::{read_volatile, write_volatile};
use squire_kernel::machine::Uart;

// Register offsets.
const DR: usize = 0x00;
const FR: usize = 0x18;
const LCR_H: usize = 0x2c;
const CR: usize = 0x30;
const IMSC: usize = 0x38;

const FR_TXFF: u32 = 1 << 5;
const LCR_H_FEN: u32 = 1 << 4;
const LCR_H_WLEN_8: u32 = 0b11 << 5;
const CR_UARTEN: u32 = 1 << 0;
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;

/// The PL011 whose registers, identity mapped, start here.
pub struct Pl011(usize);

impl Pl011 {
    /// Set the line up: 8 bits, no parity, with FIFOs. Its speed stays what
    /// the firmware set: only the firmware knows the clock the speed is
    /// divided from. (QEMU's has none.)
    pub fn new(uart: &Uart) -> Pl011 {
        let base = uart.registers.start;
        let reg = |offset| (base + offset) as *mut u32;
        // SAFETY: `base` is the PL011's MMIO region; these are its registers.
        unsafe {
            write_volatile(reg(CR), 0);
            write_volatile(reg(IMSC), 0);
            write_volatile(reg(LCR_H), LCR_H_FEN | LCR_H_WLEN_8);
            write_volatile(reg(CR), CR_UARTEN | CR_TXE | CR_RXE);
        }
        Pl011(base)
    }

    /// The PL011 at `base`, as it is.
    ///
    /// # Safety
    ///
    /// `base` must be the registers of one that [`Pl011::new`] set up.
    pub unsafe fn at(base: usize) -> Pl011 {
        Pl011(base)
    }

    pub fn put_byte(&mut self, byte: u8) {
        // SAFETY: the PL011's registers.
        unsafe {
            while read_volatile((self.0 + FR) as *const u32) & FR_TXFF != 0 {
                core::hint::spin_loop();
            }
            write_volatile((self.0 + DR) as *mut u32, byte as u32);
        }
    }
}

impl Write for Pl011 {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            if byte == b'\n' {
                self.put_byte(b'\r');
            }
            self.put_byte(byte);
        }
        Ok(())
    }
}
