//! Restarting a Raspberry Pi 4, or turning it off, through its power
//! manager's watchdog: a timer that restarts the machine when it runs out.
//! Letting it run out at once is how to restart on purpose. The board cannot
//! cut its own power: off means that its firmware starts nothing.
//!
//! With `watchdog` on the kernel's command line, it runs all the time, and a task on the scheduler starts it
//! over every second: a kernel that panicked, or that hangs, so that its
//! tasks do not run, does not get to it.

use core::ops::Range;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicUsize, Ordering};
use squire_sched::Handle;

const CONTROL: usize = 0x1c;
/// What to do when the time is up, and the value for restarting all of the
/// chip.
const CONTROL_ACTION: u32 = 0b11 << 4;
const CONTROL_RESTART: u32 = 0b10 << 4;
const STATUS: usize = 0x20;
/// In [`STATUS`]: the partition the firmware starts from next, in every
/// other bit; 0 has it choose, and 63 means to stay off.
const STATUS_PARTITION: u32 = 0b0101_0101_0101;
/// The time left, in 1/65536 s, up to 16 s.
const TIME: usize = 0x24;
const TICKS_PER_SECOND: u32 = 1 << 16;
/// Every write has to have this in its highest byte.
const PASSWORD: u32 = 0x5a << 24;

/// The longest the watchdog can wait, and how long it does by default.
pub const MAX_SECONDS: u32 = 15;

/// Where the power manager's registers are (0: there is none).
static BASE: AtomicUsize = AtomicUsize::new(0);

pub fn init(power_manager: Option<&Range<usize>>) {
    if let Some(registers) = power_manager {
        BASE.store(registers.start, Ordering::Relaxed);
    }
}

pub fn available() -> bool {
    BASE.load(Ordering::Relaxed) != 0
}

fn read(base: usize, offset: usize) -> u32 {
    // SAFETY: one of the power manager's registers above, which `init` got
    // from the device tree.
    unsafe { read_volatile((base + offset) as *const u32) }
}

fn write(base: usize, offset: usize, value: u32) {
    // SAFETY: as in `read`.
    unsafe { write_volatile((base + offset) as *mut u32, PASSWORD | value) }
}

/// Restart when `ticks` have passed, unless this is called again by then.
/// Returns whether the machine can.
fn restart_in(ticks: u32) -> bool {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return false;
    }
    write(base, TIME, ticks);
    let control = read(base, CONTROL) & 0x00ff_ffff & !CONTROL_ACTION;
    write(base, CONTROL, control | CONTROL_RESTART);
    true
}

/// Start the watchdog, or start it over: the machine restarts in `seconds`
/// (at most [`MAX_SECONDS`]). Returns whether it can.
pub fn start_watchdog(seconds: u32) -> bool {
    restart_in(seconds * TICKS_PER_SECOND)
}

/// Start the watchdog over every second, as long as tasks run.
pub async fn keep_from_restarting(scheduler: Handle, seconds: u32) {
    while start_watchdog(seconds) {
        scheduler.sleep(1_000_000_000).await;
    }
}

/// Restart the machine now, if it can.
pub fn restart() {
    restart_from(0);
}

/// Turn the machine off now, if it can.
pub fn power_off() {
    restart_from(STATUS_PARTITION);
}

/// Restart, with `partition` for [`STATUS_PARTITION`].
fn restart_from(partition: u32) {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return;
    }
    let status = read(base, STATUS) & 0x00ff_ffff & !STATUS_PARTITION;
    write(base, STATUS, status | partition);
    restart_in(10);
    crate::arch::halt();
}
