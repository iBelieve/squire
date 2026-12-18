//! Signals: what an interrupt handler raises, and a task waits for.

use crate::Shared;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, Waker};

/// A flag that an interrupt handler raises and a task waits for, such as a
/// device's interrupt line (milestone 8).
///
/// Raising it is one atomic store, so it is safe anywhere, an interrupt
/// handler included. Nothing is woken there: the scheduler looks at the
/// signals its tasks wait for on each pass, and wakes those that are
/// raised. So the scheduler's rule holds that tasks are woken only inside
/// its loop. A signal raised while the scheduler idles is noticed when the
/// interrupt that raised it ends the idling (on the kernel, `wfi` returns),
/// or at the latest on the next timer tick.
pub struct Signal(AtomicBool);

impl Signal {
    /// A signal that is not raised.
    pub const fn new() -> Self {
        Signal(AtomicBool::new(false))
    }

    /// Raise it, and keep it raised until a task waiting for it (see
    /// [`Handle::wait`](crate::Handle::wait)) lowers it.
    pub fn raise(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Lower it, and say whether it was raised.
    pub fn take(&self) -> bool {
        self.0.swap(false, Ordering::AcqRel)
    }

    /// Whether it is raised.
    pub fn is_raised(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Default for Signal {
    fn default() -> Self {
        Signal::new()
    }
}

/// The signals tasks wait for.
#[derive(Default)]
pub(crate) struct Signals(spin::Mutex<Vec<Arc<Waiter>>>);

/// One waiting [`WaitSignal`].
struct Waiter {
    signal: &'static Signal,
    /// Who to wake. `None` once woken.
    waker: spin::Mutex<Option<Waker>>,
}

impl Signals {
    /// Wake every task whose signal is raised, and forget those and the
    /// waits that are gone.
    pub(crate) fn fire(&self) {
        let mut raised = Vec::new();
        self.0.lock().retain(|waiter| {
            if Arc::strong_count(waiter) == 1 {
                return false;
            }
            if !waiter.signal.is_raised() {
                return true;
            }
            raised.push(waiter.clone());
            false
        });
        // Wake outside the list's lock: a waker may do anything.
        for waiter in raised {
            if let Some(waker) = waiter.waker.lock().take() {
                waker.wake();
            }
        }
    }

    /// Whether a signal that a task waits for is raised.
    pub(crate) fn any_raised(&self) -> bool {
        self.0
            .lock()
            .iter()
            .any(|waiter| Arc::strong_count(waiter) > 1 && waiter.signal.is_raised())
    }
}

/// A future that is ready once its signal is raised, and lowers it (see
/// [`Handle::wait`](crate::Handle::wait)). Dropping it stops waiting.
pub struct WaitSignal {
    shared: Arc<Shared>,
    signal: &'static Signal,
    /// Its place in the list of waiters, once it has waited.
    waiter: Option<Arc<Waiter>>,
}

impl WaitSignal {
    pub(crate) fn new(shared: Arc<Shared>, signal: &'static Signal) -> Self {
        WaitSignal {
            shared,
            signal,
            waiter: None,
        }
    }
}

impl Future for WaitSignal {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.signal.take() {
            self.waiter = None;
            return Poll::Ready(());
        }
        // Polled again while waiting: keep the one entry, with the latest
        // waker.
        if let Some(waiter) = &self.waiter {
            let mut waker = waiter.waker.lock();
            if waker.is_some() {
                *waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        let waiter = Arc::new(Waiter {
            signal: self.signal,
            waker: spin::Mutex::new(Some(cx.waker().clone())),
        });
        self.shared.signals.0.lock().push(waiter.clone());
        self.waiter = Some(waiter);
        Poll::Pending
    }
}
