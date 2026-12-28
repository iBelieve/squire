//! Power State Coordination Interface: asking the firmware (here, QEMU) to
//! power the machine off, restart it, or start its other cores.

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};
use squire_kernel::machine::Conduit;

const SYSTEM_OFF: u64 = 0x8400_0008;
const SYSTEM_RESET: u64 = 0x8400_0009;
const CPU_ON: u64 = 0xc400_0003;

static CONDUIT: AtomicU8 = AtomicU8::new(0);

pub fn init(conduit: Option<Conduit>) {
    CONDUIT.store(conduit.map_or(0, |c| c as u8), Ordering::Relaxed);
}

pub fn available() -> bool {
    CONDUIT.load(Ordering::Relaxed) != 0
}

/// Power off the machine. Returns if that failed.
pub fn system_off() {
    // SAFETY: nothing runs any more if this works, and nothing changes if not.
    unsafe { call(SYSTEM_OFF, [0; 3]) };
}

/// Restart the machine. Returns if that failed.
pub fn system_reset() {
    // SAFETY: as above.
    unsafe { call(SYSTEM_RESET, [0; 3]) };
}

/// Start the core whose `MPIDR_EL1` is `mpidr` at the physical address
/// `entry`, with `context` in x0. On an error, PSCI's code for it.
///
/// # Safety
///
/// `entry` must be code for a core that has just started, with the MMU off,
/// and that `context` is right for.
pub unsafe fn cpu_on(mpidr: u64, entry: usize, context: usize) -> Result<(), i64> {
    // SAFETY: says the caller.
    match unsafe { call(CPU_ON, [mpidr, entry as u64, context as u64]) } {
        0 => Ok(()),
        error => Err(error),
    }
}

/// PSCI's answer if there is no such function.
const NOT_SUPPORTED: i64 = -1;

/// Make the PSCI call `function`, if there is PSCI.
///
/// # Safety
///
/// What `function` does with `args` must be sound.
unsafe fn call(function: u64, args: [u64; 3]) -> i64 {
    macro_rules! call {
        ($instruction:literal) => {{
            let result;
            // SAFETY: the firmware changes no memory of the kernel's, and
            // only the registers that calling a C function may.
            unsafe {
                asm!(
                    $instruction,
                    inout("x0") function => result,
                    inout("x1") args[0] => _,
                    inout("x2") args[1] => _,
                    inout("x3") args[2] => _,
                    clobber_abi("C"),
                    options(nostack),
                )
            };
            result
        }};
    }
    match CONDUIT.load(Ordering::Relaxed) {
        1 => call!("hvc #0"),
        2 => call!("smc #0"),
        _ => NOT_SUPPORTED,
    }
}
