//! Powering the machine off and starting it again: through PSCI if the
//! firmware has it (`psci.rs`), else through a Raspberry Pi's power manager
//! (`restart.rs`). A component linked to `squire:power/power` asks for it
//! with [`request`], and the kernel's own task (`main.rs`) does it once
//! compiled code is saved.

use crate::{arch, cores, psci, restart};
use core::sync::atomic::{AtomicU8, Ordering};
use squire_kernel::machine::Machine;
use squire_runtime::PowerChange;

/// The change asked for last: 0 for none, 1 for off, 2 for a restart.
static REQUESTED: AtomicU8 = AtomicU8::new(0);

pub fn init(machine: &Machine) {
    psci::init(machine.psci);
    restart::init(machine.power_manager.as_ref());
}

/// Whether the kernel can power this machine off and restart it.
pub fn available() -> bool {
    psci::available() || restart::available()
}

/// Have the kernel's own task make `change`.
pub fn request(change: PowerChange) {
    let change = match change {
        PowerChange::Off => 1,
        PowerChange::Restart => 2,
    };
    REQUESTED.store(change, Ordering::Relaxed);
}

/// The change asked for last, if any was.
pub fn requested() -> Option<PowerChange> {
    match REQUESTED.load(Ordering::Relaxed) {
        1 => Some(PowerChange::Off),
        2 => Some(PowerChange::Restart),
        _ => None,
    }
}

/// Make `change` now, with whatever other cores do cut off. Halts if the machine cannot.
pub fn apply(change: PowerChange) -> ! {
    arch::disable_irqs();
    cores::halt_others();
    match change {
        PowerChange::Off => {
            psci::system_off();
            restart::power_off();
        }
        PowerChange::Restart => {
            psci::system_reset();
            restart::restart();
        }
    }
    arch::halt()
}
