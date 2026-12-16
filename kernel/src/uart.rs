//! PL011 UART driver for the serial console.
//!
//! QEMU's `virt` machine has a PL011 at 0x0900_0000. This is the kernel's
//! own console, used before any components exist. The kernel only sends;
//! input belongs to a driver component (`devices.rs`, milestone 7).

use core::fmt::{self, Write};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

/// Where the PL011's registers are.
pub const PL011_BASE: usize = 0x0900_0000;

// Register offsets.
const DR: usize = 0x00;
const FR: usize = 0x18;
const IBRD: usize = 0x24;
const FBRD: usize = 0x28;
const LCR_H: usize = 0x2c;
const CR: usize = 0x30;
const IMSC: usize = 0x38;

const FR_TXFF: u32 = 1 << 5;
const LCR_H_FEN: u32 = 1 << 4;
const LCR_H_WLEN_8: u32 = 0b11 << 5;
const CR_UARTEN: u32 = 1 << 0;
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;

pub struct Pl011 {
    base: usize,
}

impl Pl011 {
    const fn new(base: usize) -> Self {
        Self { base }
    }

    fn reg(&self, offset: usize) -> *mut u32 {
        (self.base + offset) as *mut u32
    }

    fn init(&mut self) {
        // SAFETY: `base` is the PL011's MMIO region; these are its registers.
        unsafe {
            write_volatile(self.reg(CR), 0);
            write_volatile(self.reg(IMSC), 0);
            // 115200 baud from a 24 MHz clock. QEMU ignores this, real
            // hardware does not.
            write_volatile(self.reg(IBRD), 13);
            write_volatile(self.reg(FBRD), 1);
            write_volatile(self.reg(LCR_H), LCR_H_FEN | LCR_H_WLEN_8);
            write_volatile(self.reg(CR), CR_UARTEN | CR_TXE | CR_RXE);
        }
    }

    fn put_byte(&mut self, byte: u8) {
        // SAFETY: `base` is the PL011's MMIO region; these are its registers.
        unsafe {
            while read_volatile(self.reg(FR)) & FR_TXFF != 0 {
                core::hint::spin_loop();
            }
            write_volatile(self.reg(DR), byte as u32);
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

static CONSOLE: Mutex<Pl011> = Mutex::new(Pl011::new(PL011_BASE));

/// Whether the UART's driver left the terminal in the middle of a line
/// (such as at the shell's prompt). The kernel's next line then starts on
/// a line of its own.
static DRIVER_MID_LINE: AtomicBool = AtomicBool::new(false);

pub fn init() {
    CONSOLE.lock().init();
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let mut console = CONSOLE.lock();
    if DRIVER_MID_LINE.swap(false, Ordering::Relaxed) {
        console.write_str("\n").ok();
    }
    console.write_fmt(args).ok();
}

/// Send `byte` for the UART's driver (`devices.rs`): through the console,
/// so it waits for room as the kernel's own output does.
pub fn send_for_driver(byte: u8) {
    CONSOLE.lock().put_byte(byte);
    DRIVER_MID_LINE.store(byte != b'\n', Ordering::Relaxed);
}

/// Print without taking the console lock. Only for panics, where the lock
/// may be held by the code that panicked or that the panic interrupted.
pub fn emergency_print(args: fmt::Arguments) {
    Pl011::new(PL011_BASE).write_fmt(args).ok();
}

macro_rules! print {
    ($($arg:tt)*) => ($crate::uart::_print(format_args!($($arg)*)));
}

macro_rules! println {
    () => (print!("\n"));
    ($($arg:tt)*) => (print!("{}\n", format_args!($($arg)*)));
}
