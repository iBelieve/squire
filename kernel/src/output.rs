//! What the kernel prints: [`print!`] and [`println!`], to the serial
//! console and to the screen, whichever there are. What the UART's driver
//! sends, such as the shell's text, shows on both too.

use crate::framebuffer::Framebuffer;
use crate::uart::Pl011;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;
use squire_kernel::{machine::Machine, terminal::Terminal};

struct Console {
    uart: Option<Pl011>,
    screen: Option<Terminal<Framebuffer>>,
    /// Whether the UART's driver left the terminal in the middle of a line
    /// (such as at the shell's prompt). The kernel's next line then starts
    /// on a line of its own.
    driver_mid_line: bool,
}

static CONSOLE: Mutex<Console> = Mutex::new(Console {
    uart: None,
    screen: None,
    driver_mid_line: false,
});

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if let Some(uart) = &mut self.uart {
            uart.write_str(s)?;
        }
        if let Some(screen) = &mut self.screen {
            s.chars().for_each(|c| screen.put(c));
        }
        Ok(())
    }
}

/// Print to the serial console and the screen from now on; what was printed
/// before went nowhere. Call with the MMU on, as nothing can take a lock
/// before: on a Raspberry Pi, the atomic instructions only work on memory
/// that is cached.
pub fn init(machine: &Machine, framebuffer: Option<Framebuffer>) {
    let mut console = CONSOLE.lock();
    console.uart = machine.uart.as_ref().map(Pl011::new);
    console.screen = framebuffer.and_then(Terminal::new);
}

/// The screen's size in characters: columns and rows.
pub fn screen_size() -> Option<(usize, usize)> {
    let console = CONSOLE.lock();
    console.screen.as_ref().map(|s| (s.columns(), s.rows()))
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let mut console = CONSOLE.lock();
    if core::mem::take(&mut console.driver_mid_line) {
        console.write_str("\n").ok();
    }
    console.write_fmt(args).ok();
}

/// Send `byte`, an ASCII character, for the UART's driver (`devices.rs`):
/// through the console, so it waits for room as the kernel's own output does.
pub fn send_for_driver(byte: u8) {
    let mut console = CONSOLE.lock();
    if let Some(uart) = &mut console.uart {
        uart.put_byte(byte);
    }
    if let Some(screen) = &mut console.screen {
        screen.put(byte as char);
    }
    console.driver_mid_line = byte != b'\n';
}

/// Print even if the code that panicked, or that the panic interrupted, has
/// the console locked.
///
/// # Safety
///
/// Only for a panic: that code must never run again.
pub unsafe fn emergency_print(args: fmt::Arguments) {
    static PANICKED: AtomicBool = AtomicBool::new(false);
    if CONSOLE.is_locked() {
        // SAFETY: whatever has the lock never runs again, says the caller.
        unsafe { CONSOLE.force_unlock() };
    }
    let mut console = CONSOLE.lock();
    if PANICKED.swap(true, Ordering::Relaxed) {
        // Showing the first panic panicked. The screen does more to go wrong.
        console.screen = None;
    }
    console.write_fmt(args).ok();
}

macro_rules! print {
    ($($arg:tt)*) => ($crate::output::_print(format_args!($($arg)*)));
}

macro_rules! println {
    () => (print!("\n"));
    ($($arg:tt)*) => (print!("{}\n", format_args!($($arg)*)));
}
