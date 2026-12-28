//! The kernel's scheduler: an async executor on every core.
//!
//! Everything that runs in Squire is a task here: init, each instance that
//! init spawns, and the kernel's own bookkeeping. A task is a Rust future.
//! Running WebAssembly is a future too (Wasmtime's `call_async`), and it
//! gives its core back in two ways:
//!
//! - It waits: it calls an async host function, such as sleeping, or a
//!   component that is busy, and that future is not ready yet.
//! - It is preempted: the timer interrupt advances Wasmtime's epoch, and the
//!   guest yields: where it is, or for Winch's code at its next function entry
//!   or loop header (see `squire-engine`). A guest that loops forever
//!   without calling anything still shares the core.
//!
//! The tasks that are ready are in one queue. Each core that runs the
//! [`Scheduler`] takes the first, polls it once, and puts it at the end if it
//! is ready again, so that all get a time slice in turn (round robin). A task
//! runs on one core at a time, and on any: whichever takes it. A core that
//! finds the queue empty has its [`Clock`] idle, until another core has work
//! for it or an interrupt arrives.
//!
//! A task that wakes another is often about to wait for it, as when one
//! component calls another. So the first task that is woken is left to the
//! core that woke it, which takes it next, without the cost of getting
//! another core to. Should it be busy for longer after all, [`Handle::tick`]
//! has another core take the task.
//!
//! [`Mutex`] is an async lock that hands itself to waiters in the order they
//! came: a component instance runs one call at a time, and callers queue
//! for it.
//!
//! A [`Signal`] is how interrupts reach tasks: an interrupt handler raises
//! it ([`Handle::raise`]), and the next core that looks for work wakes the
//! task that waits for it. Nothing in an interrupt handler takes a lock.

#![no_std]

extern crate alloc;

mod mutex;
mod queue;
mod signal;
mod timer;

pub use mutex::{Lock, Mutex, MutexGuard, OwnedMutexGuard};
pub use signal::{Signal, WaitSignal};
pub use timer::Sleep;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::task::Wake;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering, fence};
use core::task::{Context, Poll, Waker};

/// The most cores that can run a scheduler.
pub const MAX_CORES: usize = u64::BITS as usize;

/// Time, and waiting for it, from wherever the scheduler runs.
pub trait Clock: Sync {
    /// Nanoseconds since some fixed point, the same on every core. Never goes
    /// backwards.
    fn now_ns(&self) -> u64;

    /// There is nothing to run for `core`, which calls this: wait until
    /// `until` (in [`Clock::now_ns`] time), if given, or until an interrupt,
    /// or [`Clock::wake`] for this core. That may have come already: then
    /// `woken` returns true, and this has to return. (`woken` takes no lock,
    /// so interrupts can be off.) Returning early is fine; the scheduler just
    /// checks again.
    ///
    /// Another core may set a timer for a time before `until`. So one core
    /// has to return, or call [`Handle::tick`], every so often: that is how
    /// late such a timer can be.
    fn idle(&self, core: usize, until: Option<u64>, woken: &dyn Fn() -> bool);

    /// This core has taken a task, which may have run on another so far, and
    /// polls it next. By default it does nothing.
    fn resume(&self) {}

    /// Have [`Clock::idle`] return on `core`. May be called from an interrupt
    /// handler. By default it does nothing, which is right with one core.
    fn wake(&self, _core: usize) {}
}

/// What tasks run on. Tasks reach it through a [`Handle`]. Dropping it drops
/// the tasks that are left.
pub struct Scheduler {
    shared: Arc<Shared>,
}

/// Spawns tasks, and makes timers. Cheap to clone, and it can go anywhere
/// (it is `Send`), such as into a Wasmtime store's data.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

/// What the scheduler shares with its handles and tasks.
struct Shared {
    clock: &'static dyn Clock,
    /// The tasks that are ready.
    ready: queue::Queue,
    /// Every task that has not finished, by number.
    tasks: spin::Mutex<Tasks>,
    /// How many those are.
    unfinished: AtomicUsize,
    timers: timer::Timers,
    signals: signal::Signals,
    /// The cores that idle, or are about to, a bit each. Whoever clears a
    /// core's bit wakes it.
    idle: AtomicU64,
    /// How many cores are waking tasks whose timers are due or whose signals
    /// are raised. Each takes a task next, so nobody needs to be woken for
    /// one that gets ready meanwhile (see [`Shared::take`]).
    looking: AtomicUsize,
}

#[derive(Default)]
struct Tasks {
    unfinished: BTreeMap<u64, Arc<Task>>,
    last: u64,
    /// Set once the scheduler is dropped: nothing runs any more.
    closed: bool,
}

type TaskFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

struct Task {
    number: u64,
    /// `None` once it has finished. Locked by the core that polls it, so
    /// never waited for.
    future: spin::Mutex<Option<TaskFuture>>,
    /// [`READY`] and [`RUNNING`].
    state: AtomicU8,
    shared: Arc<Shared>,
}

/// In a task's state: it was woken, and has not been polled since. It is in
/// the queue, or will be once it is not [`RUNNING`].
const READY: u8 = 1;
/// In a task's state: a core polls it.
const RUNNING: u8 = 2;

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // Always a write, so that whoever polls it next sees what the waker's
        // core did before.
        if self.state.fetch_or(READY, Ordering::AcqRel) == 0
            && self.shared.ready.push(self.clone())
            && self.shared.looking.load(Ordering::SeqCst) == 0
        {
            self.shared.wake_a_core();
        }
    }
}

impl Task {
    /// Poll it once, on this core, which took it from the queue.
    fn run(self: &Arc<Self>, turn: queue::Turn) {
        self.state.swap(RUNNING, Ordering::AcqRel);
        let waker = Waker::from(self.clone());
        let mut slot = self.future.lock();
        let finished = match slot.as_mut() {
            Some(future) => future.as_mut().poll(&mut Context::from_waker(&waker)).is_ready(),
            None => true,
        };
        if finished {
            // Ready for good, so that no waker queues it again.
            self.state.store(READY, Ordering::Release);
            let future = slot.take();
            drop(slot);
            // Dropping it may do anything, such as spawn tasks.
            drop(future);
            self.shared.ready.done(turn, None);
            self.shared.finished(self.number);
            return;
        }
        drop(slot);
        let before = self.state.fetch_and(!RUNNING, Ordering::AcqRel);
        let again = (before & READY != 0).then(|| self.clone());
        self.shared.ready.done(turn, again);
    }
}

impl Shared {
    /// Wake one of the cores that idle, if any does. Takes no lock.
    fn wake_a_core(&self) {
        // Whoever starts to idle sets its bit and then looks for work, and
        // this looks at the bits after there is some: one sees the other.
        fence(Ordering::SeqCst);
        loop {
            let idle = self.idle.load(Ordering::SeqCst);
            if idle == 0 {
                return;
            }
            let core = idle.trailing_zeros() as usize;
            if self.idle.fetch_and(!(1 << core), Ordering::SeqCst) & (1 << core) != 0 {
                self.clock.wake(core);
                return;
            }
        }
    }

    /// Wake the tasks whose timers are due or whose signals are raised, and
    /// take the next one that is ready.
    fn take(&self) -> Option<(Arc<Task>, queue::Turn)> {
        let now = self.clock.now_ns();
        if self.timers.is_due(now) || self.signals.any_raised() {
            self.looking.fetch_add(1, Ordering::SeqCst);
            self.timers.fire(now);
            self.signals.fire();
            self.looking.fetch_sub(1, Ordering::SeqCst);
        }
        let (next, more) = self.ready.take();
        if more {
            // For another core, which does the same.
            self.wake_a_core();
        }
        next
    }

    /// Whether there is something to do for a core.
    fn has_work(&self) -> bool {
        !self.ready.is_empty()
            || self.unfinished.load(Ordering::SeqCst) == 0
            || self.timers.is_due(self.clock.now_ns())
            || self.signals.any_raised()
    }

    /// The task `number` has finished.
    fn finished(&self, number: u64) {
        let task = self.tasks.lock().unfinished.remove(&number);
        drop(task);
        if self.unfinished.fetch_sub(1, Ordering::SeqCst) == 1 {
            // Nothing is left to run: tell the cores that wait for more.
            while self.idle.load(Ordering::SeqCst) != 0 {
                self.wake_a_core();
            }
        }
    }
}

impl Scheduler {
    /// A scheduler that keeps time with `clock`.
    pub fn new(clock: &'static dyn Clock) -> Self {
        Scheduler {
            shared: Arc::new(Shared {
                clock,
                ready: queue::Queue::default(),
                tasks: spin::Mutex::default(),
                unfinished: AtomicUsize::new(0),
                timers: timer::Timers::default(),
                signals: signal::Signals::default(),
                idle: AtomicU64::new(0),
                looking: AtomicUsize::new(0),
            }),
        }
    }

    /// A handle to spawn tasks with, and make timers.
    pub fn handle(&self) -> Handle {
        Handle(self.shared.clone())
    }

    /// Run tasks on this core, number `core` (below [`MAX_CORES`]), along
    /// with whichever others call this, each with a number of its own, until
    /// every task has finished. Returns at once if there are none.
    pub fn run(&self, core: usize) {
        while self.step(core) {}
    }

    /// Wake the tasks whose timers are due or whose signals are raised, and
    /// poll the first task that is ready, on this core (see
    /// [`Scheduler::run`]). If none is, idle. Returns whether any task is
    /// left.
    pub fn step(&self, core: usize) -> bool {
        assert!(core < MAX_CORES);
        let shared = &self.shared;
        if let Some((task, turn)) = shared.take() {
            shared.clock.resume();
            task.run(turn);
        } else if shared.unfinished.load(Ordering::SeqCst) > 0 {
            let bit = 1 << core;
            shared.idle.fetch_or(bit, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if !shared.has_work() {
                let woken = || shared.idle.load(Ordering::SeqCst) & bit == 0;
                shared.clock.idle(core, shared.timers.next_deadline(), &woken);
            }
            shared.idle.fetch_and(!bit, Ordering::SeqCst);
        }
        shared.unfinished.load(Ordering::SeqCst) > 0
    }

    /// How many tasks there are, finished ones not counted.
    pub fn tasks(&self) -> usize {
        self.shared.unfinished.load(Ordering::SeqCst)
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        // Tasks hold what the scheduler shares, which holds them.
        let mut tasks = self.shared.tasks.lock();
        tasks.closed = true;
        let left = core::mem::take(&mut tasks.unfinished);
        drop(tasks);
        for task in left.into_values() {
            let future = task.future.lock().take();
            drop(future);
        }
        self.shared.ready.clear();
    }
}

impl Handle {
    /// Run `future` as a task of its own. It starts once a core gets to it,
    /// after the tasks that are ready now.
    pub fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        let shared = &self.0;
        let mut tasks = shared.tasks.lock();
        if tasks.closed {
            drop(tasks);
            return;
        }
        tasks.last += 1;
        let task = Arc::new(Task {
            number: tasks.last,
            future: spin::Mutex::new(Some(Box::pin(future))),
            state: AtomicU8::new(0),
            shared: shared.clone(),
        });
        shared.unfinished.fetch_add(1, Ordering::SeqCst);
        tasks.unfinished.insert(task.number, task.clone());
        drop(tasks);
        task.wake();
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

    /// Raise `signal`, and have a core that idles, if there is one, wake the
    /// task that waits for it. For interrupt handlers: it takes no lock.
    pub fn raise(&self, signal: &Signal) {
        signal.raise();
        self.0.wake_a_core();
    }

    /// Time has passed: have a core that idles, if there is one, wake the
    /// tasks whose timers are due, if any are, or take a task that is still
    /// ready. For interrupt handlers: it takes no lock.
    pub fn tick(&self) {
        if !self.0.ready.is_empty() || self.0.timers.is_due(self.now_ns()) {
            self.0.wake_a_core();
        }
    }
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
