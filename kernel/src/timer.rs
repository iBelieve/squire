//! ARM generic timer, using the EL1 virtual timer.
//!
//! Each tick re-arms the comparator one interval later, bumps a counter and
//! advances Wasmtime's epoch, which is how running WebAssembly notices that
//! time has passed (see `wasm.rs`).

use crate::arch::{read_sysreg, write_sysreg};
use core::sync::atomic::{AtomicU64, Ordering};

/// The virtual timer's private peripheral interrupt (PPI 11).
pub const IRQ: u32 = 27;

static TICKS: AtomicU64 = AtomicU64::new(0);
static INTERVAL: AtomicU64 = AtomicU64::new(0);
static DEADLINE: AtomicU64 = AtomicU64::new(0);

const CTL_ENABLE: u64 = 1;

pub fn counter_freq() -> u64 {
    read_sysreg!(cntfrq_el0)
}

/// The virtual counter, ticking at [`counter_freq`] Hz.
pub fn counter() -> u64 {
    read_sysreg!(cntvct_el0)
}

/// Do nothing for `us` microseconds.
pub fn delay_us(us: u64) {
    let ticks = counter_freq() * us / 1_000_000;
    let start = counter();
    while counter() - start <= ticks {
        core::hint::spin_loop();
    }
}

/// Start ticking `hz` times a second.
pub fn init(hz: u64) {
    let interval = counter_freq() / hz;
    INTERVAL.store(interval, Ordering::Relaxed);
    let deadline = counter() + interval;
    DEADLINE.store(deadline, Ordering::Relaxed);
    write_sysreg!(cntv_cval_el0, deadline);
    write_sysreg!(cntv_ctl_el0, CTL_ENABLE);
    crate::gic::enable(IRQ);
}

/// Timer interrupts taken since boot.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

pub fn handle_irq() {
    // Re-arm relative to the previous deadline so ticks do not drift.
    let deadline = DEADLINE.load(Ordering::Relaxed) + INTERVAL.load(Ordering::Relaxed);
    DEADLINE.store(deadline, Ordering::Relaxed);
    write_sysreg!(cntv_cval_el0, deadline);
    TICKS.fetch_add(1, Ordering::Relaxed);
    crate::wasm::tick();
    crate::network::tick();
}
