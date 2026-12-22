extern crate std;

use super::{Clock, Handle, Mutex, Scheduler, Signal, yield_now};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};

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

    fn idle(&self, until: Option<u64>) {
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
    let (mut scheduler, clock) = scheduler!();
    scheduler.run();
    assert!(!scheduler.step());
    assert_eq!(clock.idles.load(Ordering::Relaxed), 0);
}

#[test]
fn tasks_that_yield_take_turns() {
    let (mut scheduler, clock) = scheduler!();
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
    scheduler.run();
    assert_eq!(log.take(), ["a0", "b0", "c0", "a1", "b1", "c1", "a2", "b2", "c2"]);
    assert_eq!(scheduler.tasks(), 0);
    // Someone was always ready.
    assert_eq!(clock.idles.load(Ordering::Relaxed), 0);
}

#[test]
fn tasks_can_spawn_tasks() {
    let (mut scheduler, _) = scheduler!();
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
    scheduler.run();
    // The child starts on the next pass, in the slot after its parent's.
    assert_eq!(log.take(), ["parent", "parent again", "child"]);
}

#[test]
fn sleepers_wake_in_deadline_order_and_the_clock_idles_until_then() {
    let (mut scheduler, clock) = scheduler!();
    let log = Log::default();
    for (name, ms) in [("slow", 30), ("fast", 10), ("middle", 20)] {
        let (log, handle) = (log.clone(), scheduler.handle());
        scheduler.handle().spawn(async move {
            handle.sleep(ms * 1_000_000).await;
            log.push(format_args!("{name} at {} ms", handle.now_ns() / 1_000_000));
        });
    }
    scheduler.run();
    assert_eq!(log.take(), ["fast at 10 ms", "middle at 20 ms", "slow at 30 ms"]);
    // Idled once per deadline, straight to it.
    assert_eq!(clock.idles.load(Ordering::Relaxed), 3);
}

#[test]
fn a_busy_task_does_not_keep_a_sleeper_waiting_past_its_turn() {
    let (mut scheduler, clock) = scheduler!();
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
    scheduler.run();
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
    assert_eq!(handle.0.timers.next_deadline(), None);
}

/// Poll `future` once with a waker that does nothing.
fn poll_once<F: Future>(future: core::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn the_mutex_hands_itself_on_in_order() {
    let (mut scheduler, _) = scheduler!();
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
    scheduler.run();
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
    let (mut scheduler, _) = scheduler!();
    let mutex = Arc::new(Mutex::new(Vec::new()));
    let guard = mutex.try_lock().unwrap();
    // A waiter that is polled once and then left pending, never dropped
    // (like a host call parked in a store nobody drives any more).
    let mut parked = Box::pin(mutex.lock());
    assert!(poll_once(parked.as_mut()).is_pending());
    let waiter = mutex.clone();
    scheduler.handle().spawn(async move {
        waiter.lock().await.push("got it");
    });
    // The task queues up behind `parked`. Unlocking hands the lock to
    // `parked`, which never takes it, so it goes to the task.
    scheduler.step();
    drop(guard);
    scheduler.run();
    assert_eq!(*mutex.try_lock().unwrap(), ["got it"]);
    // If `parked` is polled after all, it waits its turn again.
    let guard = mutex.try_lock().unwrap();
    assert!(poll_once(parked.as_mut()).is_pending());
    drop(guard);
    assert!(poll_once(parked.as_mut()).is_ready());
}

#[test]
fn a_waiter_that_comes_late_for_the_lock_gets_it_if_nobody_did() {
    let (mut scheduler, _) = scheduler!();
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
    scheduler.run();
    assert!(poll_once(late.as_mut()).is_ready());
    assert!(!mutex.is_locked());
}

#[test]
fn locking_an_arc_gives_an_owned_guard() {
    let (mut scheduler, _) = scheduler!();
    let mutex = Arc::new(Mutex::new(0));
    let guard = mutex.try_lock_owned().unwrap();
    for _ in 0..2 {
        let mutex = mutex.clone();
        scheduler.handle().spawn(async move {
            let mut guard = mutex.lock_owned().await;
            *guard += 1;
        });
    }
    scheduler.step();
    drop(guard);
    scheduler.run();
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
    let (mut scheduler, clock) = scheduler!();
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
    scheduler.step();
    scheduler.step();
    assert!(log.take().is_empty());
    let idles = clock.idles.load(Ordering::Relaxed);
    assert!(idles >= 1);
    // An interrupt handler would do this.
    SIGNAL.raise();
    scheduler.step();
    assert_eq!(log.take(), ["woken 1"]);
    // The waiter lowered it.
    assert!(!SIGNAL.is_raised());
    scheduler.step();
    assert!(log.take().is_empty());
    SIGNAL.raise();
    scheduler.run();
    assert_eq!(log.take(), ["woken 2"]);
    assert!(!SIGNAL.is_raised());
}

#[test]
fn a_signal_raised_before_waiting_is_not_lost() {
    static SIGNAL: Signal = Signal::new();
    let (mut scheduler, _) = scheduler!();
    SIGNAL.raise();
    let handle = scheduler.handle();
    let done = Arc::new(AtomicU64::new(0));
    let d = done.clone();
    scheduler.handle().spawn(async move {
        handle.wait(&SIGNAL).await;
        d.store(1, Ordering::Relaxed);
    });
    scheduler.run();
    assert_eq!(done.load(Ordering::Relaxed), 1);
    assert!(!SIGNAL.is_raised());
}

#[test]
fn dropping_a_wait_stops_waiting() {
    static SIGNAL: Signal = Signal::new();
    let (mut scheduler, _) = scheduler!();
    let mut wait = Box::pin(scheduler.handle().wait(&SIGNAL));
    assert!(poll_once(wait.as_mut()).is_pending());
    drop(wait);
    SIGNAL.raise();
    // Nobody waits, so nobody lowers it.
    assert!(!scheduler.step());
    assert!(SIGNAL.take());
}
