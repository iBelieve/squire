//! Timers: futures that are ready at a deadline.

use crate::Shared;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};

/// The timers that tasks wait on. A core fires those that are due whenever it
/// looks for work, and idles until the earliest.
pub(crate) struct Timers {
    entries: spin::Mutex<Vec<Arc<Entry>>>,
    /// No timer is due before this: the earliest deadline, or that of a timer
    /// that is gone. Changed only with `entries` locked.
    earliest: AtomicU64,
}

/// [`Timers::earliest`] when there are none.
const NEVER: u64 = u64::MAX;

impl Default for Timers {
    fn default() -> Self {
        Timers {
            entries: spin::Mutex::default(),
            earliest: AtomicU64::new(NEVER),
        }
    }
}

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
        if !self.is_due(now) {
            return;
        }
        let mut due = Vec::new();
        let mut earliest = NEVER;
        let mut entries = self.entries.lock();
        entries.retain(|entry| {
            if Arc::strong_count(entry) == 1 {
                return false;
            }
            if entry.deadline > now {
                earliest = earliest.min(entry.deadline);
                return true;
            }
            due.push(entry.clone());
            false
        });
        self.earliest.store(earliest, Ordering::SeqCst);
        drop(entries);
        // Wake outside the list's lock: a waker may do anything.
        for entry in due {
            if let Some(waker) = entry.waker.lock().take() {
                waker.wake();
            }
        }
    }

    /// Wait for `entry`.
    fn add(&self, entry: Arc<Entry>) {
        let mut entries = self.entries.lock();
        self.earliest.fetch_min(entry.deadline, Ordering::SeqCst);
        entries.push(entry);
    }

    /// Whether a timer may be due at `now`. Takes no lock.
    pub(crate) fn is_due(&self, now: u64) -> bool {
        self.earliest.load(Ordering::SeqCst) <= now
    }

    /// When to look at the timers next, if there are any. Takes no lock.
    pub(crate) fn next_deadline(&self) -> Option<u64> {
        let earliest = self.earliest.load(Ordering::SeqCst);
        (earliest != NEVER).then_some(earliest)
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
        self.shared.timers.add(entry.clone());
        self.entry = Some(entry);
        Poll::Pending
    }
}
