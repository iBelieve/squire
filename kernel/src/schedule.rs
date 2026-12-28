//! The scheduler (`squire-sched`) that every core runs, and the clock it
//! keeps time with.

use crate::cores::{self, MAX_CORES};
use crate::{arch, timer};
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Once;
use squire_sched::{Clock, Handle, Scheduler, Signal};

/// The scheduler, and a handle to it for interrupt handlers.
static SCHEDULER: Once<(Scheduler, Handle)> = Once::new();

/// Make the scheduler. Returns a handle to spawn tasks with.
pub fn init() -> Handle {
    let (_, handle) = SCHEDULER.call_once(|| {
        let scheduler = Scheduler::new(&Timer);
        let handle = scheduler.handle();
        (scheduler, handle)
    });
    handle.clone()
}

/// Run tasks on this core, number `core`, for good.
pub fn run(core: usize) -> ! {
    let (scheduler, _) = SCHEDULER.get().expect("schedule::init not called");
    scheduler.run(core);
    unreachable!("the kernel's own task never finishes");
}

/// Nanoseconds since the machine started.
pub fn now_ns() -> u64 {
    let ns = u128::from(timer::counter()) * 1_000_000_000 / u128::from(timer::counter_freq());
    ns as u64
}

/// For how long each core has waited for something to do, in nanoseconds,
/// but for the wait it is in.
static WAITED: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

/// Since when each core has waited, or 0 if it does not.
static WAITS_SINCE: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

/// For how long each core has waited for something to do so far, in
/// nanoseconds.
pub fn waited() -> [u64; MAX_CORES] {
    core::array::from_fn(|core| {
        let now = match WAITS_SINCE[core].load(Ordering::Relaxed) {
            0 => 0,
            since => now_ns().saturating_sub(since),
        };
        WAITED[core].load(Ordering::Relaxed) + now
    })
}

/// Whether this core waits for something to do.
pub fn is_waiting(core: usize) -> bool {
    WAITS_SINCE[core].load(Ordering::Relaxed) != 0
}

/// Called from the timer interrupt: have tasks go on whose time has come.
pub fn tick() {
    if let Some((_, handle)) = SCHEDULER.get() {
        handle.tick();
    }
}

/// Called from a device's interrupt: raise its signal, so that its driver
/// goes on.
pub fn raise(signal: &Signal) {
    match SCHEDULER.get() {
        Some((_, handle)) => handle.raise(signal),
        None => signal.raise(),
    }
}

/// The generic timer.
struct Timer;

impl Clock for Timer {
    fn now_ns(&self) -> u64 {
        now_ns()
    }

    /// Wait for the next interrupt. Core 0's timer ticks 100 times a second,
    /// and wakes a core if a task's time has come ([`tick`]), which is as
    /// precise as timers get.
    fn idle(&self, core: usize, _until: Option<u64>, woken: &dyn Fn() -> bool) {
        let start = now_ns();
        WAITS_SINCE[core].store(start, Ordering::Relaxed);
        // With interrupts masked, one that arrives after the check stays
        // pending, and so ends the wait at once.
        let daif = arch::mask_irqs();
        if !woken() {
            arch::wait_for_interrupt();
        }
        arch::restore_irqs(daif);
        WAITS_SINCE[core].store(0, Ordering::Relaxed);
        WAITED[core].fetch_add(now_ns() - start, Ordering::Relaxed);
    }

    /// The task may use memory that another core just mapped for it. This one
    /// may have looked there ahead of time, when nothing was mapped yet, and
    /// has to look again.
    fn resume(&self) {
        arch::instruction_sync_barrier();
    }

    fn wake(&self, core: usize) {
        cores::wake(core);
    }
}
