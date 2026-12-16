//! Power State Coordination Interface: asking the firmware (here, QEMU) to
//! power the machine off.

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

const SYSTEM_OFF: u64 = 0x8400_0008;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Conduit {
    Hvc = 1,
    Smc = 2,
}

static CONDUIT: AtomicU8 = AtomicU8::new(0);

pub fn init(conduit: Option<Conduit>) {
    CONDUIT.store(conduit.map_or(0, |c| c as u8), Ordering::Relaxed);
}

pub fn available() -> bool {
    CONDUIT.load(Ordering::Relaxed) != 0
}

/// Power off the machine. Halts instead if PSCI is not available.
pub fn system_off() -> ! {
    // SAFETY: SYSTEM_OFF does not return on success; on failure the
    // registers it clobbers are declared.
    unsafe {
        match CONDUIT.load(Ordering::Relaxed) {
            1 => asm!("hvc #0", inout("x0") SYSTEM_OFF => _, out("x1") _, out("x2") _, out("x3") _),
            2 => asm!("smc #0", inout("x0") SYSTEM_OFF => _, out("x1") _, out("x2") _, out("x3") _),
            _ => {}
        }
    }
    crate::arch::halt()
}
