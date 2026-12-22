//! The real-time clock: a PL031, which QEMU's `virt` machine has, counting
//! seconds since 1970 (the network milestone, for checking certificates).
//! Read only: the kernel never sets it.

use core::ops::Range;
use core::ptr::read_volatile;
use core::sync::atomic::{AtomicUsize, Ordering};

/// The data register: the current time, in seconds since 1970.
const RTCDR: usize = 0x00;

/// Where the PL031's registers are, once found (0: none).
static BASE: AtomicUsize = AtomicUsize::new(0);

/// Use the PL031 with these registers, from the device tree.
pub fn init(registers: Option<&Range<usize>>) {
    if let Some(registers) = registers {
        BASE.store(registers.start, Ordering::Relaxed);
    }
}

/// Seconds since 1970-01-01 00:00 UTC, or 0 if the machine has no
/// real-time clock.
pub fn unix_time() -> u64 {
    match BASE.load(Ordering::Relaxed) {
        0 => 0,
        // SAFETY: `base` is the PL031's register window from the device
        // tree, identity mapped as device memory; reading RTCDR has no side effects.
        base => u64::from(unsafe { read_volatile((base + RTCDR) as *const u32) }),
    }
}
