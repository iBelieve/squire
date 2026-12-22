//! The power button: QEMU's `virt` machine wires one to pin 3 of its PL061
//! GPIO controller (a `gpio-keys` key with Linux's KEY_POWER code, in the
//! device tree). QEMU presses it for `system_powerdown` (its monitor, or
//! QMP), and the kernel powers off once the work in the background is done
//! (see `main.rs`). The end-to-end test presses it when its typing is
//! through, rather than waiting out a fixed time.
//!
//! The kernel polls the controller's raw interrupt status, which latches
//! the press (a pulse of 100 ms in QEMU) until it is cleared: no interrupt
//! is needed.

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicUsize, Ordering};
use squire_kernel::machine::PowerButton;

/// Which pins' edges are rising (1) rather than falling ones.
const GPIOIEV: usize = 0x40c;
/// The raw interrupt status: an edge seen on each pin, latched.
const GPIORIS: usize = 0x414;
/// Write 1 to clear a pin's latched edge.
const GPIOIC: usize = 0x41c;

/// The PL061's registers and the button's pin, once found (0: none).
static BASE: AtomicUsize = AtomicUsize::new(0);
static PIN: AtomicUsize = AtomicUsize::new(0);

/// Use `button`, from the device tree: count a press when its pin rises,
/// and forget any press before now.
pub fn init(button: Option<&PowerButton>) {
    let Some(&PowerButton { ref registers, pin }) = button else {
        return;
    };
    let base = registers.start;
    if pin >= 8 {
        return;
    }
    let mask = 1u32 << pin;
    // SAFETY: `base` is the PL061's register window from the device tree,
    // identity mapped as device memory;
    // these registers only configure and clear edge detection.
    unsafe {
        let iev = read_volatile((base + GPIOIEV) as *const u32);
        write_volatile((base + GPIOIEV) as *mut u32, iev | mask);
        write_volatile((base + GPIOIC) as *mut u32, mask);
    }
    PIN.store(pin as usize, Ordering::Relaxed);
    BASE.store(base, Ordering::Relaxed);
}

/// Whether the machine has a power button the kernel found.
pub fn present() -> bool {
    BASE.load(Ordering::Relaxed) != 0
}

/// Whether the button was pressed since this last returned true.
pub fn pressed() -> bool {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return false;
    }
    let mask = 1u32 << PIN.load(Ordering::Relaxed);
    // SAFETY: as in `init`; reading the raw status has no side effects,
    // and clearing the pin's edge touches only that pin.
    unsafe {
        if read_volatile((base + GPIORIS) as *const u32) & mask == 0 {
            return false;
        }
        write_volatile((base + GPIOIC) as *mut u32, mask);
    }
    true
}
