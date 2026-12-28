//! Small wrappers around aarch64 instructions.

use core::arch::asm;

/// Unmask IRQs at EL1.
pub fn enable_irqs() {
    // SAFETY: only changes the IRQ mask; handlers are installed at boot.
    unsafe { asm!("msr daifclr, #2", options(nomem, nostack)) };
}

/// Mask IRQs at EL1.
pub fn disable_irqs() {
    // SAFETY: only changes the IRQ mask.
    unsafe { asm!("msr daifset, #2", options(nomem, nostack)) };
}

/// Mask IRQs at EL1, returning the mask as it was for [`restore_irqs`].
pub fn mask_irqs() -> u64 {
    let daif: u64;
    // SAFETY: reads the interrupt masks, then masks IRQs; nothing else.
    unsafe { asm!("mrs {}, daif", "msr daifset, #2", out(reg) daif, options(nomem, nostack)) };
    daif
}

/// Put back the IRQ mask that [`mask_irqs`] returned.
pub fn restore_irqs(daif: u64) {
    // SAFETY: only changes the interrupt masks, to what they were.
    unsafe { asm!("msr daif, {}", in(reg) daif, options(nomem, nostack)) };
}

/// Finish every memory access so far before any that follows.
pub fn data_sync_barrier() {
    // SAFETY: a barrier only.
    unsafe { asm!("dsb sy", options(nostack)) };
}

/// Have what changed about code and system registers take effect before
/// anything that follows.
pub fn instruction_sync_barrier() {
    // SAFETY: a barrier only.
    unsafe { asm!("isb", options(nostack)) };
}

/// Sleep until the next interrupt, also if interrupts are masked.
pub fn wait_for_interrupt() {
    // SAFETY: wfi has no effect beyond pausing the core.
    unsafe { asm!("wfi", options(nomem, nostack)) };
}

/// Stop this core for good.
pub fn halt() -> ! {
    disable_irqs();
    loop {
        // SAFETY: wfe has no effect beyond pausing the core.
        unsafe { asm!("wfe", options(nomem, nostack)) };
    }
}

/// Read a system register by name, e.g. `read_sysreg!(esr_el1)`.
macro_rules! read_sysreg {
    ($reg:ident) => {{
        let value: u64;
        // SAFETY: reading a system register has no side effects on memory.
        unsafe {
            core::arch::asm!(
                concat!("mrs {}, ", stringify!($reg)),
                out(reg) value,
                options(nomem, nostack),
            )
        };
        value
    }};
}

/// Write a system register by name, e.g. `write_sysreg!(cntv_ctl_el0, 1)`.
macro_rules! write_sysreg {
    ($reg:ident, $value:expr) => {{
        let value: u64 = $value;
        // SAFETY: callers only write registers that do not affect memory
        // safety (timers and the like).
        unsafe {
            core::arch::asm!(
                concat!("msr ", stringify!($reg), ", {}"),
                in(reg) value,
                options(nomem, nostack),
            )
        };
    }};
}

pub(crate) use {read_sysreg, write_sysreg};
