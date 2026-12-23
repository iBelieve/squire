//! Power State Coordination Interface: asking the firmware (here, QEMU) to
//! power the machine off or restart it.

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};
use squire_kernel::machine::Conduit;

const SYSTEM_OFF: u64 = 0x8400_0008;
const SYSTEM_RESET: u64 = 0x8400_0009;

static CONDUIT: AtomicU8 = AtomicU8::new(0);

pub fn init(conduit: Option<Conduit>) {
    CONDUIT.store(conduit.map_or(0, |c| c as u8), Ordering::Relaxed);
}

pub fn available() -> bool {
    CONDUIT.load(Ordering::Relaxed) != 0
}

/// Power off the machine. Returns if that failed.
pub fn system_off() {
    call(SYSTEM_OFF);
}

/// Restart the machine. Returns if that failed.
pub fn system_reset() {
    call(SYSTEM_RESET);
}

/// Make the PSCI call `function`, which takes no arguments, if there is PSCI.
fn call(function: u64) {
    // SAFETY: the two functions above do not return on success; on failure
    // the registers they clobber are declared.
    unsafe {
        match CONDUIT.load(Ordering::Relaxed) {
            1 => asm!("hvc #0", inout("x0") function => _, out("x1") _, out("x2") _, out("x3") _),
            2 => asm!("smc #0", inout("x0") function => _, out("x1") _, out("x2") _, out("x3") _),
            _ => {}
        }
    }
}
