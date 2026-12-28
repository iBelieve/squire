use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

static POWER_OFF: AtomicBool = AtomicBool::new(false);

/// Power the machine off on panic instead of halting, so automated test runs
/// end right away. Interactive runs halt, which leaves the state for a
/// debugger to inspect.
pub fn power_off_on_panic(enabled: bool) {
    POWER_OFF.store(enabled, Ordering::Relaxed);
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crate::arch::disable_irqs();
    crate::cores::halt_others();
    // SAFETY: this never returns, IRQs are off, and so are the other cores.
    unsafe { crate::output::emergency_print(format_args!("\nkernel panic: {info}\n")) };
    if POWER_OFF.load(Ordering::Relaxed) {
        crate::power::apply(squire_runtime::PowerChange::Off);
    }
    crate::arch::halt()
}
