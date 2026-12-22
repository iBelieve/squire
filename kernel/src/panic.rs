use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

static POWER_OFF: AtomicBool = AtomicBool::new(false);

/// Power the machine off on panic instead of halting, so automated test runs
/// end right away. Interactive runs halt, which leaves the state for a
/// debugger to inspect, or go on sending the log over the network, until the
/// watchdog restarts the machine if it is on.
pub fn power_off_on_panic(enabled: bool) {
    POWER_OFF.store(enabled, Ordering::Relaxed);
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crate::arch::disable_irqs();
    // SAFETY: this never returns, and IRQs are off.
    unsafe { crate::output::emergency_print(format_args!("\nkernel panic: {info}\n")) };
    if POWER_OFF.load(Ordering::Relaxed) {
        crate::power::apply(squire_runtime::PowerChange::Off);
    }
    // SAFETY: as above.
    unsafe { crate::network::run_after_panic() };
    crate::arch::halt()
}
