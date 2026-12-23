//! The date and time: what a component set (`squire:clock/set-clock`), or
//! before that what the real-time clock says. That is a PL031, which QEMU's
//! `virt` machine has and a Raspberry Pi does not, counting seconds since
//! 1970. The kernel never sets the PL031.

use core::ops::Range;
use core::ptr::read_volatile;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// The data register: the current time, in seconds since 1970.
const RTCDR: usize = 0x00;

/// Where the PL031's registers are, once found (0: none).
static BASE: AtomicUsize = AtomicUsize::new(0);

/// The time that was set, as nanoseconds from 1970 to when the kernel's clock
/// was 0 (0: none was set).
static STARTED: AtomicU64 = AtomicU64::new(0);

/// Use the PL031 with these registers, from the device tree.
pub fn init(registers: Option<&Range<usize>>) {
    if let Some(registers) = registers {
        BASE.store(registers.start, Ordering::Relaxed);
    }
}

/// It is `unix_ns` nanoseconds after 1970-01-01 00:00 UTC, now that the
/// kernel's clock is at `now_ns`.
pub fn set(unix_ns: u64, now_ns: u64) {
    STARTED.store(unix_ns.saturating_sub(now_ns), Ordering::Relaxed);
}

/// Seconds since 1970-01-01 00:00 UTC, now that the kernel's clock is at
/// `now_ns`, or 0 if no time was set and the machine has no real-time clock.
pub fn unix_time(now_ns: u64) -> u64 {
    let started = STARTED.load(Ordering::Relaxed);
    if started != 0 {
        return started.saturating_add(now_ns) / 1_000_000_000;
    }
    match BASE.load(Ordering::Relaxed) {
        0 => 0,
        // SAFETY: `base` is the PL031's register window from the device
        // tree, identity mapped as device memory; reading RTCDR has no side effects.
        base => u64::from(unsafe { read_volatile((base + RTCDR) as *const u32) }),
    }
}
