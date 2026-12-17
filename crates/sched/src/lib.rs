//! The kernel's scheduler (milestone 6): a single-core async executor.
//!
//! Everything that runs in Squire is a task here: init, each instance that
//! init spawns, and the kernel's own bookkeeping. A task is a Rust future.
//! Running WebAssembly is a future too (Wasmtime's `call_async`), and it
//! gives the CPU back in two ways:
//!
//! - It waits: it calls an async host function, such as sleeping, or a
//!   component that is busy, and that future is not ready yet.
//! - It is preempted: the timer interrupt advances Wasmtime's epoch, and at
//!   its next function entry or loop header the guest yields (see
//!   `squire-engine`). A guest that loops forever without calling anything
//!   still shares the CPU.
//!
//! The [`Scheduler`] polls the tasks that are ready in turn, one pass over
//! all of them at a time, so each gets a time slice per pass (round robin).
//! When none is ready it asks its [`Clock`] to idle until the next timer is
//! due or an interrupt arrives. Tasks are woken only by other tasks and by
//! timers, both inside the scheduler loop, never from an interrupt handler,
//! so idling cannot miss a wakeup.
//!
//! [`Mutex`] is an async lock that hands itself to waiters in the order they
//! came: a component instance runs one call at a time, and callers queue
//! for it.
//!
//! A [`Signal`] is how interrupts reach tasks (milestone 8): an interrupt
//! handler raises it, and the scheduler wakes the task that waits for it on
//! its next pass.

#![no_std]

extern crate alloc;

mod mutex;
mod signal;
mod timer;

pub use mutex::{Lock, Mutex, MutexGuard, OwnedMutexGuard};
pub use signal::{Signal, WaitSignal};
pub use timer::Sleep;

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::task::Wake;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};

/// Time, and waiting for it, from wherever the scheduler runs.
pub trait Clock: Sync {
    /// Nanoseconds since some fixed point. Never goes backwards.
    fn now_ns(&self) -> u64;

    /// Nothing is ready to run: wait until `until` (in [`Clock::now_ns`]
    /// time), if given, or until an interrupt. Returning early is fine; the
    /// scheduler just checks again.
    fn idle(&self, until: Option<u64>);
}

/// What tasks run. Lives in the scheduler loop; tasks reach it through a
/// [`Handle`].
pub struct Scheduler {
    shared: Arc<Shared>,
    tasks: Vec<Option<Task>>,
}

/// Spawns tasks, and makes timers. Cheap to clone, and it can go anywhere
/// (it is `Send`), such as into a Wasmtime store's data.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

/// What the scheduler shares with its handles.
struct Shared {
    clock: &'static dyn Clock,
    /// Tasks spawned since the scheduler last looked.
    spawned: spin::Mutex<Vec<Task>>,
    timers: timer::Timers,
    signals: signal::Signals,
}

/// A task: its future, and whether it is ready to be polled.
struct Task {
    future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ready: Arc<Ready>,
}

/// Set by the task's waker.
struct Ready(AtomicBool);

impl Wake for Ready {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

impl Scheduler {
    /// A scheduler that keeps time with `clock`.
    pub fn new(clock: &'static dyn Clock) -> Self {
        Scheduler {
            shared: Arc::new(Shared {
                clock,
                spawned: spin::Mutex::new(Vec::new()),
                timers: timer::Timers::default(),
                signals: signal::Signals::default(),
            }),
            tasks: Vec::new(),
        }
    }

    /// A handle to spawn tasks with, and make timers.
    pub fn handle(&self) -> Handle {
        Handle(self.shared.clone())
    }

    /// Run tasks until every task has finished. Returns at once if there
    /// are none.
    pub fn run(&mut self) {
        while self.step() {}
    }

    /// One pass: start new tasks, wake those whose timers are due or whose
    /// signals are raised, and poll each ready task once. If none was
    /// ready, idle. Returns whether any task is left.
    pub fn step(&mut self) -> bool {
        self.adopt_spawned();
        if self.tasks.iter().all(Option::is_none) {
            return false;
        }
        PASSES.fetch_add(1, Ordering::Relaxed);
        let clock = self.shared.clock;
        self.shared.timers.fire(clock.now_ns());
        self.shared.signals.fire();
        let mut polled = false;
        for slot in &mut self.tasks {
            let Some(task) = slot else { continue };
            if !task.ready.0.swap(false, Ordering::Acquire) {
                continue;
            }
            polled = true;
            let waker = Waker::from(task.ready.clone());
            if task
                .future
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_ready()
            {
                *slot = None;
            }
        }
        // A signal raised during the pass is seen on the next one, without
        // idling. (One raised after this check waits for the interrupt
        // that raised it to end the idling, or for the next tick.)
        if !polled && self.shared.spawned.lock().is_empty() && !self.shared.signals.any_raised() {
            clock.idle(self.shared.timers.next_deadline());
        }
        true
    }

    /// How many tasks there are, finished ones not counted.
    pub fn tasks(&self) -> usize {
        self.tasks.iter().flatten().count() + self.shared.spawned.lock().len()
    }

    /// Move newly spawned tasks into free slots.
    fn adopt_spawned(&mut self) {
        let spawned = core::mem::take(&mut *self.shared.spawned.lock());
        for task in spawned {
            match self.tasks.iter_mut().find(|slot| slot.is_none()) {
                Some(slot) => *slot = Some(task),
                None => self.tasks.push(Some(task)),
            }
        }
    }
}

impl Handle {
    /// Run `future` as a task of its own. It starts on the scheduler's next
    /// pass.
    pub fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.0.spawned.lock().push(Task {
            future: Box::pin(future),
            ready: Arc::new(Ready(AtomicBool::new(true))),
        });
    }

    /// The clock's time, in nanoseconds.
    pub fn now_ns(&self) -> u64 {
        self.0.clock.now_ns()
    }

    /// A future that is ready once the clock reads `deadline` or later.
    pub fn sleep_until(&self, deadline: u64) -> Sleep {
        Sleep::new(self.0.clone(), deadline)
    }

    /// A future that is ready `ns` nanoseconds from now.
    pub fn sleep(&self, ns: u64) -> Sleep {
        self.sleep_until(self.now_ns().saturating_add(ns))
    }

    /// A future that is ready once `signal` is raised, and lowers it. At
    /// once if it is raised already.
    pub fn wait(&self, signal: &'static Signal) -> WaitSignal {
        WaitSignal::new(self.0.clone(), signal)
    }
}

/// Scheduler passes so far, in every scheduler (the kernel has one). The
/// mutex uses it to notice a waiter that was handed the lock and never came
/// for it.
static PASSES: AtomicU64 = AtomicU64::new(0);

fn pass() -> u64 {
    PASSES.load(Ordering::Relaxed)
}

/// A future that is not ready the first time it is polled, but wakes its
/// task at once: the task gives other tasks a turn and carries on.
pub fn yield_now() -> impl Future<Output = ()> {
    let mut yielded = false;
    core::future::poll_fn(move |cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
}

#[cfg(test)]
mod tests;
