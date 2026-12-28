//! The tasks that are ready, and the scheduler's passes over them.

use crate::Task;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem::take;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::task::Waker;

/// The tasks that are ready, first come, first served.
///
/// A task gets ready for the pass after the current one, and a pass is over
/// once every task that was ready for it has been polled. With several cores,
/// some tasks of the next pass are polled before the current one is over: a
/// long poll on another core holds it up.
#[derive(Default)]
pub(crate) struct Queue {
    state: spin::Mutex<State>,
    /// How many tasks are in it.
    len: AtomicUsize,
}

#[derive(Default)]
struct State {
    tasks: VecDeque<(Arc<Task>, Turn)>,
    /// The current pass.
    pass: u64,
    /// Tasks of the current pass that were not polled to the end yet.
    left: usize,
    /// The same, of the next pass.
    left_next: usize,
    /// How many cores poll a task.
    polling: usize,
}

/// A task's place in a pass.
#[derive(Clone, Copy)]
pub(crate) struct Turn {
    pass: u64,
}

/// Scheduler passes begun so far, in every scheduler (the kernel has one). The
/// mutex uses it to notice a waiter that was handed the lock and never came
/// for it.
static PASSES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn pass() -> u64 {
    PASSES.load(Ordering::Acquire)
}

/// Whom to wake when the next pass begins.
static WATCHERS: spin::Mutex<Vec<Waker>> = spin::Mutex::new(Vec::new());

/// Whether there are any.
static WATCHED: AtomicBool = AtomicBool::new(false);

/// Wake `waker` when the next pass begins. Only for a task, while it is
/// polled: that it was polled ends the pass at the latest, if nothing else
/// does.
pub(crate) fn wake_next_pass(waker: &Waker) {
    let mut watchers = WATCHERS.lock();
    watchers.push(waker.clone());
    WATCHED.store(true, Ordering::SeqCst);
}

fn wake_watchers() {
    if WATCHED.load(Ordering::SeqCst) {
        let mut watchers = WATCHERS.lock();
        let woken = take(&mut *watchers);
        WATCHED.store(false, Ordering::SeqCst);
        drop(watchers);
        for waker in woken {
            waker.wake();
        }
    }
}

impl State {
    fn push(&mut self, task: Arc<Task>) {
        let turn = Turn { pass: self.pass + 1 };
        self.left_next += 1;
        self.tasks.push_back((task, turn));
    }

    /// Begin the next pass, if the current one is over.
    fn advance(&mut self) -> bool {
        if self.left > 0 {
            return false;
        }
        self.pass += 1;
        self.left = take(&mut self.left_next);
        PASSES.fetch_add(1, Ordering::AcqRel);
        true
    }
}

impl Queue {
    /// Add `task`. Returns whether a core that idles should take one: not if
    /// this is the only one, and a core that polls a task takes it next.
    pub(crate) fn push(&self, task: Arc<Task>) -> bool {
        let mut state = self.state.lock();
        state.push(task);
        self.set_len(&state);
        state.tasks.len() > 1 || state.polling == 0
    }

    fn set_len(&self, state: &State) {
        self.len.store(state.tasks.len(), Ordering::SeqCst);
    }

    /// The first task, for a core that polls it and then calls
    /// [`Queue::done`]; and whether there are more.
    pub(crate) fn take(&self) -> (Option<(Arc<Task>, Turn)>, bool) {
        let mut state = self.state.lock();
        let next = state.tasks.pop_front();
        state.polling += usize::from(next.is_some());
        self.set_len(&state);
        let more = !state.tasks.is_empty();
        let began = next.is_some() && state.advance();
        drop(state);
        if began {
            wake_watchers();
        }
        (next, more)
    }

    /// The task that had `turn` was polled. `again` is that task, if it is
    /// ready again.
    pub(crate) fn done(&self, turn: Turn, again: Option<Arc<Task>>) {
        let mut state = self.state.lock();
        state.polling -= 1;
        if turn.pass == state.pass {
            state.left -= 1;
        } else {
            state.left_next -= 1;
        }
        if let Some(task) = again {
            state.push(task);
            self.set_len(&state);
        }
        // The next pass begins with its first task, or now, if someone waits
        // for it: there may be no such task.
        let began = WATCHED.load(Ordering::SeqCst) && state.advance();
        drop(state);
        if began {
            wake_watchers();
        }
    }

    /// Whether no task is ready. Takes no lock.
    pub(crate) fn is_empty(&self) -> bool {
        self.len.load(Ordering::SeqCst) == 0
    }

    /// Forget the tasks that are ready.
    pub(crate) fn clear(&self) {
        let mut state = self.state.lock();
        let tasks = take(&mut state.tasks);
        self.set_len(&state);
        drop(state);
        drop(tasks);
    }
}
