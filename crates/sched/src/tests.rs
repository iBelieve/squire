extern crate std;

use super::{Clock, Handle, Mutex, Signal, yield_now};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::ops::Deref;
use core::pin::pin;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};

/// A scheduler while no other test has one: they count their passes together,
/// so another's would end the turns of tasks that wait for a mutex too early.
struct Scheduler {
    scheduler: super::Scheduler,
    _alone: std::sync::MutexGuard<'static, ()>,
}

impl Scheduler {
    fn new(clock: &'static dyn Clock) -> Self {
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        Scheduler {
            // A test that failed leaves nothing behind that matters here.
            _alone: ALONE.lock().unwrap_or_else(|failed| failed.into_inner()),
            scheduler: super::Scheduler::new(clock),
        }
    }
}

impl Deref for Scheduler {
    type Target = super::Scheduler;

    fn deref(&self) -> &super::Scheduler {
        &self.scheduler
    }
}

/// A clock that only moves when the scheduler idles, straight to the next
/// deadline (or by a millisecond), so tests are exact.
struct FakeClock {
    now: AtomicU64,
    idles: AtomicU64,
}

impl Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        self.now.load(Ordering::Relaxed)
    }

    fn idle(&self, _core: usize, until: Option<u64>, _woken: &dyn Fn() -> bool) {
        self.idles.fetch_add(1, Ordering::Relaxed);
        let now = self.now_ns();
        self.now
            .store(until.unwrap_or(now + 1_000_000).max(now), Ordering::Relaxed);
    }
}

/// A scheduler with a fake clock of its own (a static, so that Miri does
/// not count it as leaked).
macro_rules! scheduler {
    () => {{
        static CLOCK: FakeClock = FakeClock {
            now: AtomicU64::new(0),
            idles: AtomicU64::new(0),
        };
        (Scheduler::new(&CLOCK), &CLOCK)
    }};
}

/// A log that tasks append to.
#[derive(Clone, Default)]
struct Log(Arc<spin::Mutex<Vec<String>>>);

impl Log {
    fn push(&self, line: impl ToString) {
        self.0.lock().push(line.to_string());
    }

    fn take(&self) -> Vec<String> {
        core::mem::take(&mut *self.0.lock())
    }
}

#[test]
fn runs_nothing_without_tasks() {
    let (scheduler, clock) = scheduler!();
    scheduler.run(0);
    assert!(!scheduler.step(0));
    assert_eq!(clock.idles.load(Ordering::Relaxed), 0);
}

#[test]
fn tasks_that_yield_take_turns() {
    let (scheduler, clock) = scheduler!();
    let log = Log::default();
    for name in ["a", "b", "c"] {
        let log = log.clone();
        scheduler.handle().spawn(async move {
            for i in 0..3 {
                log.push(format_args!("{name}{i}"));
                yield_now().await;
            }
        });
    }
    assert_eq!(scheduler.tasks(), 3);
    scheduler.run(0);
    assert_eq!(log.take(), ["a0", "b0", "c0", "a1", "b1", "c1", "a2", "b2", "c2"]);
    assert_eq!(scheduler.tasks(), 0);
    // Someone was always ready.
    assert_eq!(clock.idles.load(Ordering::Relaxed), 0);
}

#[test]
fn tasks_can_spawn_tasks() {
    let (scheduler, _) = scheduler!();
    let log = Log::default();
    let handle = scheduler.handle();
    let inner = log.clone();
    scheduler.handle().spawn(async move {
        inner.push("parent");
        let child = inner.clone();
        handle.spawn(async move { child.push("child") });
        yield_now().await;
        inner.push("parent again");
    });
    scheduler.run(0);
    // The child was ready first.
    assert_eq!(log.take(), ["parent", "child", "parent again"]);
}

#[test]
fn sleepers_wake_in_deadline_order_and_the_clock_idles_until_then() {
    let (scheduler, clock) = scheduler!();
    let log = Log::default();
    for (name, ms) in [("slow", 30), ("fast", 10), ("middle", 20)] {
        let (log, handle) = (log.clone(), scheduler.handle());
        scheduler.handle().spawn(async move {
            handle.sleep(ms * 1_000_000).await;
            log.push(format_args!("{name} at {} ms", handle.now_ns() / 1_000_000));
        });
    }
    scheduler.run(0);
    assert_eq!(log.take(), ["fast at 10 ms", "middle at 20 ms", "slow at 30 ms"]);
    // Idled once per deadline, straight to it.
    assert_eq!(clock.idles.load(Ordering::Relaxed), 3);
}

#[test]
fn a_busy_task_does_not_keep_a_sleeper_waiting_past_its_turn() {
    let (scheduler, clock) = scheduler!();
    let log = Log::default();
    let handle = scheduler.handle();
    let busy_log = log.clone();
    let busy_clock = clock;
    scheduler.handle().spawn(async move {
        // Burns 4 ms per slice, like a guest preempted by the timer.
        for _ in 0..5 {
            busy_clock.now.fetch_add(4_000_000, Ordering::Relaxed);
            busy_log.push("busy");
            yield_now().await;
        }
    });
    let sleeper_log = log.clone();
    scheduler.handle().spawn(async move {
        handle.sleep_until(10_000_000).await;
        sleeper_log.push(format_args!("woke at {} ms", handle.now_ns() / 1_000_000));
    });
    scheduler.run(0);
    // Due at 10 ms (during the third slice), it runs in the very next pass,
    // right after the busy task's slice.
    assert_eq!(
        log.take(),
        ["busy", "busy", "busy", "busy", "woke at 16 ms", "busy"]
    );
}

#[test]
fn a_dropped_sleep_cancels_its_timer() {
    let (scheduler, _) = scheduler!();
    let handle = scheduler.handle();
    let mut sleep = Box::pin(handle.sleep(5));
    let waker = Waker::noop();
    assert!(sleep.as_mut().poll(&mut Context::from_waker(waker)).is_pending());
    // Polling again keeps one timer.
    assert!(sleep.as_mut().poll(&mut Context::from_waker(waker)).is_pending());
    assert_eq!(handle.0.timers.next_deadline(), Some(5));
    drop(sleep);
    // Forgotten when a core next looks.
    handle.0.timers.fire(5);
    assert_eq!(handle.0.timers.next_deadline(), None);
}

/// Poll `future` once with a waker that does nothing.
fn poll_once<F: Future>(future: core::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn the_mutex_hands_itself_on_in_order() {
    let (scheduler, _) = scheduler!();
    let mutex = Arc::new(Mutex::new(Vec::new()));
    for name in ["a", "b", "c"] {
        let mutex = mutex.clone();
        scheduler.handle().spawn(async move {
            let mut guard = mutex.lock().await;
            guard.push(format_args!("{name} locked").to_string());
            // Hold it across a yield: the others queue up meanwhile.
            yield_now().await;
            guard.push(format_args!("{name} unlocks").to_string());
        });
    }
    scheduler.run(0);
    let mutex = Arc::into_inner(mutex).unwrap();
    assert!(!mutex.is_locked());
    assert_eq!(
        mutex.into_inner(),
        [
            "a locked",
            "a unlocks",
            "b locked",
            "b unlocks",
            "c locked",
            "c unlocks"
        ]
    );
}

#[test]
fn try_lock_does_not_jump_the_queue() {
    let mutex = Mutex::new(0);
    let guard = mutex.try_lock().unwrap();
    assert!(mutex.try_lock().is_none());
    let mut waiting = pin!(mutex.lock());
    assert!(poll_once(waiting.as_mut()).is_pending());
    drop(guard);
    // Handed to the waiter, so still locked.
    assert!(mutex.is_locked());
    assert!(mutex.try_lock().is_none());
    let Poll::Ready(mut guard) = poll_once(waiting.as_mut()) else {
        panic!("the waiter did not get the lock")
    };
    *guard += 1;
    drop(guard);
    assert_eq!(*mutex.try_lock().unwrap(), 1);
}

#[test]
fn a_waiter_that_gives_up_passes_the_lock_on() {
    let mutex = Mutex::new(());
    let guard = mutex.try_lock().unwrap();
    let mut first = Box::pin(mutex.lock());
    let mut second = Box::pin(mutex.lock());
    let mut third = Box::pin(mutex.lock());
    for waiter in [&mut first, &mut second, &mut third] {
        assert!(poll_once(waiter.as_mut()).is_pending());
    }
    // `second` leaves the line before its turn ...
    drop(second);
    drop(guard);
    // ... and `first`, handed the lock, gives up before taking it: it goes
    // to `third`.
    drop(first);
    assert!(poll_once(third.as_mut()).is_ready());
    drop(third);
    assert!(!mutex.is_locked());
}

#[test]
fn a_waiter_that_never_comes_for_the_lock_loses_it() {
    let (scheduler, _) = scheduler!();
    let mutex = Arc::new(Mutex::new(Vec::new()));
    let guard = mutex.try_lock().unwrap();
    // A waiter that is polled once and then left pending, never dropped
    // (like a host call parked in a store nobody drives any more).
    let mut parked = pin!(mutex.lock());
    assert!(poll_once(parked.as_mut()).is_pending());
    let waiter = mutex.clone();
    scheduler.handle().spawn(async move {
        waiter.lock().await.push("got it");
    });
    // The task queues up behind `parked`. Unlocking hands the lock to
    // `parked`, which never takes it, so it goes to the task.
    scheduler.step(0);
    drop(guard);
    scheduler.run(0);
    assert_eq!(*mutex.try_lock().unwrap(), ["got it"]);
    // If `parked` is polled after all, it waits its turn again.
    let guard = mutex.try_lock().unwrap();
    assert!(poll_once(parked.as_mut()).is_pending());
    drop(guard);
    assert!(poll_once(parked.as_mut()).is_ready());
}

#[test]
fn a_waiter_that_comes_late_for_the_lock_gets_it_if_nobody_did() {
    let (scheduler, _) = scheduler!();
    let mutex = Mutex::new(());
    let guard = mutex.try_lock().unwrap();
    let mut late = pin!(mutex.lock());
    assert!(poll_once(late.as_mut()).is_pending());
    drop(guard);
    // Two passes go by before it is polled again.
    scheduler.handle().spawn(async {
        yield_now().await;
        yield_now().await;
    });
    scheduler.run(0);
    assert!(poll_once(late.as_mut()).is_ready());
    assert!(!mutex.is_locked());
}

#[test]
fn locking_an_arc_gives_an_owned_guard() {
    let (scheduler, _) = scheduler!();
    let mutex = Arc::new(Mutex::new(0));
    let guard = mutex.try_lock_owned().unwrap();
    for _ in 0..2 {
        let mutex = mutex.clone();
        scheduler.handle().spawn(async move {
            let mut guard = mutex.lock_owned().await;
            *guard += 1;
        });
    }
    scheduler.step(0);
    drop(guard);
    scheduler.run(0);
    assert_eq!(*mutex.try_lock().unwrap(), 2);
}

#[test]
fn handles_are_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Handle>();
    check::<Mutex<Vec<u8>>>();
    check::<super::OwnedMutexGuard<Vec<u8>>>();
    check::<super::Sleep>();
    check::<super::WaitSignal>();
}

#[test]
fn owned_guards_keep_the_mutex_and_unlock_it() {
    let mutex = Arc::new(Mutex::new(1));
    let mut guard = mutex.try_lock_owned().unwrap();
    assert!(mutex.try_lock_owned().is_none());
    let mut waiting = Box::pin(mutex.lock());
    assert!(poll_once(waiting.as_mut()).is_pending());
    *guard += 1;
    // The guard keeps the mutex alive by itself.
    assert_eq!(Arc::strong_count(&mutex), 2);
    drop(guard);
    let Poll::Ready(guard) = poll_once(waiting.as_mut()) else {
        panic!("the waiter did not get the lock")
    };
    assert_eq!(*guard, 2);
    drop(guard);
    drop(waiting);
    assert!(mutex.try_lock_owned().is_some());
}

#[test]
fn a_raised_signal_wakes_its_waiter_once() {
    static SIGNAL: Signal = Signal::new();
    let (scheduler, clock) = scheduler!();
    let log = Log::default();
    let handle = scheduler.handle();
    let l = log.clone();
    scheduler.handle().spawn(async move {
        for i in 1..=2 {
            handle.wait(&SIGNAL).await;
            l.push(format!("woken {i}"));
        }
    });
    // Nothing raised it: the task waits, and the scheduler idles.
    scheduler.step(0);
    scheduler.step(0);
    assert!(log.take().is_empty());
    let idles = clock.idles.load(Ordering::Relaxed);
    assert!(idles >= 1);
    // An interrupt handler would do this.
    SIGNAL.raise();
    scheduler.step(0);
    assert_eq!(log.take(), ["woken 1"]);
    // The waiter lowered it.
    assert!(!SIGNAL.is_raised());
    scheduler.step(0);
    assert!(log.take().is_empty());
    SIGNAL.raise();
    scheduler.run(0);
    assert_eq!(log.take(), ["woken 2"]);
    assert!(!SIGNAL.is_raised());
}

#[test]
fn a_signal_raised_before_waiting_is_not_lost() {
    static SIGNAL: Signal = Signal::new();
    let (scheduler, _) = scheduler!();
    SIGNAL.raise();
    let handle = scheduler.handle();
    let done = Arc::new(AtomicU64::new(0));
    let d = done.clone();
    scheduler.handle().spawn(async move {
        handle.wait(&SIGNAL).await;
        d.store(1, Ordering::Relaxed);
    });
    scheduler.run(0);
    assert_eq!(done.load(Ordering::Relaxed), 1);
    assert!(!SIGNAL.is_raised());
}

#[test]
fn dropping_a_wait_stops_waiting() {
    static SIGNAL: Signal = Signal::new();
    let (scheduler, _) = scheduler!();
    let mut wait = Box::pin(scheduler.handle().wait(&SIGNAL));
    assert!(poll_once(wait.as_mut()).is_pending());
    drop(wait);
    SIGNAL.raise();
    // Nobody waits, so nobody lowers it.
    assert!(!scheduler.step(0));
    assert!(SIGNAL.take());
}

/// Real time, for schedulers on several threads.
struct ThreadClock {
    start: std::sync::LazyLock<std::time::Instant>,
    /// How often a core was woken.
    wakes: AtomicU64,
}

impl ThreadClock {
    const fn new() -> Self {
        ThreadClock {
            start: std::sync::LazyLock::new(std::time::Instant::now),
            wakes: AtomicU64::new(0),
        }
    }
}

impl Clock for ThreadClock {
    fn now_ns(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    /// It does not return for a timer that is due, which another core has to
    /// see to, unless this is core 0.
    fn idle(&self, core: usize, until: Option<u64>, woken: &dyn Fn() -> bool) {
        while !woken() && (core != 0 || until.is_none_or(|until| self.now_ns() < until)) {
            std::thread::yield_now();
            if core == 0 && until.is_none() {
                return;
            }
        }
    }

    fn wake(&self, _core: usize) {
        self.wakes.fetch_add(1, Ordering::Relaxed);
    }
}

/// Run `scheduler` on `cores` threads until its tasks have finished.
fn run_on(scheduler: &Scheduler, cores: usize) {
    std::thread::scope(|scope| {
        for core in 0..cores {
            scope.spawn(move || scheduler.run(core));
        }
    });
}

const ROUNDS: usize = if cfg!(miri) { 20 } else { 2_000 };

#[test]
fn tasks_run_at_the_same_time_on_two_cores() {
    static CLOCK: ThreadClock = ThreadClock::new();
    let scheduler = Scheduler::new(&CLOCK);
    let arrived = Arc::new(AtomicU64::new(0));
    for _ in 0..2 {
        let arrived = arrived.clone();
        scheduler.handle().spawn(async move {
            // Neither gives its core back before both are here.
            arrived.fetch_add(1, Ordering::SeqCst);
            while arrived.load(Ordering::SeqCst) < 2 {
                std::thread::yield_now();
            }
        });
    }
    run_on(&scheduler, 2);
    assert_eq!(arrived.load(Ordering::SeqCst), 2);
}

#[test]
fn the_mutex_excludes_tasks_on_other_cores() {
    static CLOCK: ThreadClock = ThreadClock::new();
    let scheduler = Scheduler::new(&CLOCK);
    let mutex = Arc::new(Mutex::new(0));
    for _ in 0..6 {
        let mutex = mutex.clone();
        scheduler.handle().spawn(async move {
            for round in 0..ROUNDS {
                let mut count = mutex.lock().await;
                let before = *count;
                if round % 3 == 0 {
                    yield_now().await;
                }
                *count = before + 1;
            }
        });
    }
    run_on(&scheduler, 4);
    assert_eq!(*mutex.try_lock().unwrap(), 6 * ROUNDS);
}

#[test]
fn a_wake_from_another_core_is_never_lost() {
    static CLOCK: ThreadClock = ThreadClock::new();
    let scheduler = Scheduler::new(&CLOCK);
    // Two tasks hand a number back and forth. A lost wake would hang this.
    let state = Arc::new(spin::Mutex::new((0, None::<Waker>)));
    for me in 0..2 {
        let state = state.clone();
        scheduler.handle().spawn(async move {
            for round in 0..ROUNDS {
                core::future::poll_fn(|cx| {
                    let mut state = state.lock();
                    if state.0 != 2 * round + me {
                        state.1 = Some(cx.waker().clone());
                        return Poll::Pending;
                    }
                    state.0 += 1;
                    let other = state.1.take();
                    drop(state);
                    if let Some(other) = other {
                        other.wake();
                    }
                    Poll::Ready(())
                })
                .await;
            }
        });
    }
    run_on(&scheduler, 3);
    assert_eq!(state.lock().0, 2 * ROUNDS);
}

#[test]
fn a_raised_signal_wakes_a_core_that_idles() {
    static CLOCK: ThreadClock = ThreadClock::new();
    static SIGNAL: Signal = Signal::new();
    let scheduler = Scheduler::new(&CLOCK);
    let handle = scheduler.handle();
    let heard = Arc::new(AtomicU64::new(0));
    let (h, waiting) = (heard.clone(), scheduler.handle());
    handle.spawn(async move {
        for _ in 0..ROUNDS {
            waiting.wait(&SIGNAL).await;
            h.fetch_add(1, Ordering::SeqCst);
        }
    });
    std::thread::scope(|scope| {
        // Not core 0, which comes back by itself.
        scope.spawn(|| scheduler.run(1));
        for round in 0..ROUNDS as u64 {
            handle.raise(&SIGNAL);
            while heard.load(Ordering::SeqCst) == round {
                std::thread::yield_now();
            }
        }
    });
}

#[test]
fn tick_wakes_a_core_for_a_timer_set_later() {
    static CLOCK: ThreadClock = ThreadClock::new();
    let scheduler = Scheduler::new(&CLOCK);
    let handle = scheduler.handle();
    let sleeper = scheduler.handle();
    handle.spawn(async move { sleeper.sleep(1_000_000).await });
    std::thread::scope(|scope| {
        scope.spawn(|| scheduler.run(1));
        while scheduler.tasks() > 0 {
            handle.tick();
            std::thread::yield_now();
        }
    });
}

/// A task spawns `count` others and waits for one of them to have run, which
/// can only be on the other core, that idles. It calls `meanwhile` until then.
fn spawn_and_be_busy(clock: &'static ThreadClock, count: usize, meanwhile: fn(&Handle)) {
    let scheduler = Scheduler::new(clock);
    let handle = scheduler.handle();
    scheduler.handle().spawn(async move {
        let ran = Arc::new(AtomicU64::new(0));
        for _ in 0..count {
            let ran = ran.clone();
            handle.spawn(async move { ran.store(1, Ordering::SeqCst) });
        }
        while ran.load(Ordering::SeqCst) == 0 {
            meanwhile(&handle);
            std::thread::yield_now();
        }
    });
    std::thread::scope(|scope| {
        scope.spawn(|| scheduler.run(0));
        scope.spawn(|| scheduler.run(1));
    });
}

#[test]
fn a_core_that_idles_takes_the_second_task_that_is_woken() {
    static CLOCK: ThreadClock = ThreadClock::new();
    spawn_and_be_busy(&CLOCK, 2, |_| {});
}

#[test]
fn tick_has_a_core_that_idles_take_the_only_task_that_is_woken() {
    static CLOCK: ThreadClock = ThreadClock::new();
    spawn_and_be_busy(&CLOCK, 1, Handle::tick);
}

#[test]
fn a_long_poll_on_another_core_does_not_cost_a_waiter_its_turn() {
    static CLOCK: ThreadClock = ThreadClock::new();
    let scheduler = Scheduler::new(&CLOCK);
    let mutex = Arc::new(Mutex::new(Vec::new()));
    let guard = Arc::new(std::sync::Mutex::new(mutex.try_lock_owned()));
    let queued = Arc::new(AtomicU64::new(0));
    // The first in line is polled for long, on another core, just as it is
    // handed the lock.
    let (m, g, q) = (mutex.clone(), guard.clone(), queued.clone());
    scheduler.handle().spawn(async move {
        let mut lock = Box::pin(m.lock());
        let mut polls = 0;
        core::future::poll_fn(|cx| {
            if let Poll::Ready(mut order) = lock.as_mut().poll(cx) {
                order.push("first");
                return Poll::Ready(());
            }
            polls += 1;
            if polls == 1 {
                q.store(1, Ordering::SeqCst);
                while q.load(Ordering::SeqCst) < 2 {
                    std::thread::yield_now();
                }
                *g.lock().unwrap() = None;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Poll::Pending
        })
        .await;
    });
    let m = mutex.clone();
    scheduler.handle().spawn(async move {
        while queued.load(Ordering::SeqCst) < 1 {
            std::thread::yield_now();
        }
        let mut lock = pin!(m.lock());
        let mut order = core::future::poll_fn(|cx| {
            let poll = lock.as_mut().poll(cx);
            queued.store(2, Ordering::SeqCst);
            poll
        })
        .await;
        order.push("second");
    });
    std::thread::scope(|scope| {
        scope.spawn(|| scheduler.run(0));
        scope.spawn(|| scheduler.run(1));
    });
    assert_eq!(*mutex.try_lock().unwrap(), ["first", "second"]);
}

#[test]
fn dropping_the_scheduler_drops_its_tasks() {
    let (scheduler, _) = scheduler!();
    let held = Arc::new(());
    let (h, handle) = (held.clone(), scheduler.handle());
    scheduler.handle().spawn(async move {
        handle.sleep(1).await;
        drop(h);
    });
    let h = held.clone();
    scheduler.handle().spawn(async move { drop(h) });
    drop(scheduler);
    assert_eq!(Arc::strong_count(&held), 1);
}
