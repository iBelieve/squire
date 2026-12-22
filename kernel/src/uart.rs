//! PL011 UART driver for the serial console.
//!
//! This is the kernel's own console, used before any components exist. The
//! kernel only sends; input belongs to a driver component (`devices.rs`,
//! milestone 7). The device tree says where the UART is; on a machine
//! without one, what the kernel prints goes nowhere.

use core::fmt::{self, Write};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::Mutex;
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

/// Where the PL011's registers are, once found (0: none).
static BASE: AtomicUsize = AtomicUsize::new(0);

/// The PL011's registers, identity mapped, at [`BASE`].
struct Pl011;

impl Pl011 {
    /// Set the line up: 8 bits, no parity, with FIFOs. Its speed stays what
    /// the firmware set: only the firmware knows the clock the speed is
    /// divided from. (QEMU's has none.)
    fn init(&mut self, base: usize) {
        let reg = |offset| (base + offset) as *mut u32;
        // SAFETY: `base` is the PL011's MMIO region; these are its registers.
        unsafe {
            write_volatile(reg(CR), 0);
            write_volatile(reg(IMSC), 0);
            write_volatile(reg(LCR_H), LCR_H_FEN | LCR_H_WLEN_8);
            write_volatile(reg(CR), CR_UARTEN | CR_TXE | CR_RXE);
        }
        BASE.store(base, Ordering::Relaxed);
    }

    fn put_byte(&mut self, byte: u8) {
        let base = BASE.load(Ordering::Relaxed);
        if base == 0 {
            return;
        }
        // SAFETY: `base` is the PL011's MMIO region; these are its registers.
        unsafe {
            while read_volatile((base + FR) as *const u32) & FR_TXFF != 0 {
                core::hint::spin_loop();
            }
            write_volatile((base + DR) as *mut u32, byte as u32);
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

static CONSOLE: Mutex<Pl011> = Mutex::new(Pl011);

/// Whether the UART's driver left the terminal in the middle of a line
/// (such as at the shell's prompt). The kernel's next line then starts on
/// a line of its own.
static DRIVER_MID_LINE: AtomicBool = AtomicBool::new(false);

/// Use this UART, from the device tree.
pub fn init(uart: &Uart) {
    CONSOLE.lock().init(uart.registers.start);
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
    Pl011.write_fmt(args).ok();
}

macro_rules! print {
    ($($arg:tt)*) => ($crate::uart::_print(format_args!($($arg)*)));
}

macro_rules! println {
    () => (print!("\n"));
    ($($arg:tt)*) => (print!("{}\n", format_args!($($arg)*)));
}
