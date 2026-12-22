//! What the kernel prints: [`print!`] and [`println!`], to the serial
//! console, to the screen and to the network (`network.rs`), whichever there
//! are. What the UART's driver
//! sends, such as the shell's text, shows on both too.

use crate::framebuffer::Framebuffer;
use crate::network;
use crate::uart::Pl011;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::Mutex;
use squire_kernel::{machine::Uart, terminal::Terminal};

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
        network::log(s);
        Ok(())
    }
}

/// Where the serial console's registers are, once it is set up (0: none).
static UART: AtomicUsize = AtomicUsize::new(0);

/// Whether [`init`] ran.
static READY: AtomicBool = AtomicBool::new(false);

/// The serial console, if it is set up.
fn uart() -> Option<Pl011> {
    let base = UART.load(Ordering::Relaxed);
    // SAFETY: `init_uart` set up the PL011 there.
    (base != 0).then(|| unsafe { Pl011::at(base) })
}

/// Set up the serial console. Until [`init`], only a panic prints.
pub fn init_uart(uart: &Uart) {
    Pl011::new(uart);
    UART.store(uart.registers.start, Ordering::Relaxed);
}

/// Print to the serial console and the screen from now on. Call with the MMU
/// on, as nothing can take a lock before: on a Raspberry Pi, the atomic
/// instructions that takes only work on memory that is cached.
pub fn init(framebuffer: Option<Framebuffer>) {
    let mut console = CONSOLE.lock();
    console.uart = uart();
    console.screen = framebuffer.and_then(Terminal::new);
    READY.store(true, Ordering::Relaxed);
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
    network::log((byte as char).encode_utf8(&mut [0; 4]));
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
    if !READY.load(Ordering::Relaxed) {
        // Too early for locks, and for the screen.
        if let Some(mut uart) = uart() {
            uart.write_fmt(args).ok();
        }
        return;
    }
    if CONSOLE.is_locked() {
        // SAFETY: whatever has the lock never runs again, says the caller.
        unsafe { CONSOLE.force_unlock() };
    }
    // SAFETY: as above.
    unsafe { network::free_log() };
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
