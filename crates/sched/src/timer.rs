//! Timers: futures that are ready at a deadline.

use crate::Shared;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

/// The timers that tasks wait on. The scheduler fires those that are due on
/// each pass, and idles until the earliest.
#[derive(Default)]
pub(crate) struct Timers(spin::Mutex<Vec<Arc<Entry>>>);

/// One waiting [`Sleep`].
struct Entry {
    deadline: u64,
    /// Who to wake. `None` once fired.
    waker: spin::Mutex<Option<Waker>>,
}

impl Timers {
    /// Wake every timer due at `now`, and forget them and those whose
    /// [`Sleep`] is gone.
    pub(crate) fn fire(&self, now: u64) {
        let mut due = Vec::new();
        self.0.lock().retain(|entry| {
            if Arc::strong_count(entry) == 1 {
                return false;
            }
            if entry.deadline > now {
                return true;
            }
            due.push(entry.clone());
            false
        });
        // Wake outside the list's lock: a waker may do anything.
        for entry in due {
            if let Some(waker) = entry.waker.lock().take() {
                waker.wake();
            }
        }
    }

    /// When the earliest timer is due, if any is waiting.
    pub(crate) fn next_deadline(&self) -> Option<u64> {
        self.0
            .lock()
            .iter()
            .filter(|entry| Arc::strong_count(entry) > 1)
            .map(|entry| entry.deadline)
            .min()
    }
}

/// A future that is ready once the clock reads its deadline (see
/// [`Handle::sleep_until`](crate::Handle::sleep_until)). Dropping it cancels
/// the timer.
pub struct Sleep {
    shared: Arc<Shared>,
    deadline: u64,
    /// Its place in the timer list, once it has waited.
    entry: Option<Arc<Entry>>,
}

impl Sleep {
    pub(crate) fn new(shared: Arc<Shared>, deadline: u64) -> Self {
        Sleep {
            shared,
            deadline,
            entry: None,
        }
    }

    /// When it is ready.
    pub fn deadline(&self) -> u64 {
        self.deadline
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.shared.clock.now_ns() >= self.deadline {
            self.entry = None;
            return Poll::Ready(());
        }
        // Polled again while waiting: keep the one entry, with the latest
        // waker.
        if let Some(entry) = &self.entry {
            let mut waker = entry.waker.lock();
            if waker.is_some() {
                *waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        // Not waiting yet (or fired early, which a clock that is behind the
        // scheduler's could do): wait.
        let entry = Arc::new(Entry {
            deadline: self.deadline,
            waker: spin::Mutex::new(Some(cx.waker().clone())),
        });
        self.shared.timers.0.lock().push(entry.clone());
        self.entry = Some(entry);
        Poll::Pending
    }
}
