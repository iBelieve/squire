//! Restarting a Raspberry Pi 4, or turning it off, through its power
//! manager's watchdog: a timer that restarts the machine when it runs out.
//! Letting it run out at once is how to restart on purpose. The board cannot
//! cut its own power: off means that its firmware starts nothing.

use core::ops::Range;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicUsize, Ordering};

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
/// Every write has to have this in its highest byte.
const PASSWORD: u32 = 0x5a << 24;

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
    write(base, TIME, 10);
    let control = read(base, CONTROL) & 0x00ff_ffff & !CONTROL_ACTION;
    write(base, CONTROL, control | CONTROL_RESTART);
    crate::arch::halt();
}
