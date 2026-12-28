//! An async mutex that hands itself to waiters in the order they came.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::future::Future;
use core::ops::{Deref, DerefMut};
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

/// A lock whose holder may wait (`.await`) while holding it. Tasks that
/// [`lock`](Mutex::lock) it while it is held queue up, and get it in that
/// order: unlocking hands it straight to the first in line, so no task can
/// take it out of turn.
///
/// A [`Lock`] future that is handed the lock has to take it the next time its
/// task is polled. One that is left pending and never polled again (a future
/// parked in a guest's store, say) would otherwise keep the mutex locked
/// forever. So the next in line keeps an eye on it, polling again each
/// scheduler pass until the lock is taken, and after [`TAKE_WITHIN`] passes
/// the lock goes to it instead. The future that let it go waits again at the
/// back of the line if it is ever polled.
pub struct Mutex<T> {
    state: spin::Mutex<State>,
    value: UnsafeCell<T>,
}

/// How many scheduler passes a [`Lock`] future has to take the lock in that it
/// was handed. In a pass, every task that was ready at its start is polled to
/// the end. The one before the last polls the future's task: it is ready from
/// the pass after the one it was woken in, or, if it was being polled then, on
/// another core, from the pass after that.
pub(crate) const TAKE_WITHIN: u64 = 3;

// SAFETY: the value is only reached through a `MutexGuard`, and the state
// lets at most one guard exist at a time, so sharing the mutex shares the
// value with one task at a time: `T: Send` is enough, as for
// `std::sync::Mutex`.
unsafe impl<T: Send> Sync for Mutex<T> {}

/// Who holds the lock and who waits for it.
#[derive(Default)]
struct State {
    locked: bool,
    /// Waiting [`Lock`] futures, by ticket, first in line first.
    queue: VecDeque<(u64, Waker)>,
    /// The ticket that was handed the lock and has not taken it yet, and
    /// the scheduler pass it was handed over in.
    granted: Option<(u64, u64)>,
    next_ticket: u64,
}

impl State {
    /// Unlock, or hand the lock to the first in line. Returns whom to wake:
    /// the one handed the lock, and the next in line, who watches that it
    /// takes it.
    fn release(&mut self) -> Wakers {
        match self.queue.pop_front() {
            Some((ticket, waker)) => {
                self.granted = Some((ticket, crate::queue::pass()));
                Wakers([Some(waker), self.queue.front().map(|(_, waker)| waker.clone())])
            }
            None => {
                self.locked = false;
                Wakers::default()
            }
        }
    }

    /// Take the lock back from a waiter that was handed it [`TAKE_WITHIN`]
    /// passes ago and has not taken it, and hand it on. Returns whom to wake.
    fn expire(&mut self) -> Wakers {
        match self.granted {
            Some((_, pass)) if crate::queue::pass().wrapping_sub(pass) >= TAKE_WITHIN => {
                self.granted = None;
                self.release()
            }
            _ => Wakers::default(),
        }
    }

    /// Join the back of the line.
    fn enqueue(&mut self, waker: &Waker) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        self.queue.push_back((ticket, waker.clone()));
        ticket
    }
}

/// Wakers to wake once the state is unlocked.
#[derive(Default)]
struct Wakers([Option<Waker>; 2]);

fn wake(wakers: Wakers) {
    for waker in wakers.0.into_iter().flatten() {
        waker.wake();
    }
}

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Mutex {
            state: spin::Mutex::new(State::default()),
            value: UnsafeCell::new(value),
        }
    }

    /// Wait for the lock.
    pub fn lock(&self) -> Lock<'_, T> {
        Lock {
            mutex: self,
            ticket: None,
        }
    }

    /// Wait for the lock of a mutex in an [`Arc`]: the guard keeps the
    /// mutex alive, so it can move into a task of its own.
    pub fn lock_owned(self: &Arc<Self>) -> impl Future<Output = OwnedMutexGuard<T>> + use<T> {
        let mutex = self.clone();
        async move {
            core::mem::forget(mutex.lock().await);
            OwnedMutexGuard { mutex }
        }
    }

    /// The lock, if nobody holds it or waits for it.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let mut state = self.state.lock();
        let next = state.expire();
        let locked = state.locked;
        if !locked {
            state.locked = true;
        }
        drop(state);
        wake(next);
        (!locked).then(|| MutexGuard { mutex: self })
    }

    /// Like [`Mutex::try_lock`], for a mutex in an [`Arc`]: the guard keeps
    /// the mutex alive, so it can move into a task of its own.
    pub fn try_lock_owned(self: &Arc<Self>) -> Option<OwnedMutexGuard<T>> {
        core::mem::forget(self.try_lock()?);
        Some(OwnedMutexGuard { mutex: self.clone() })
    }

    /// Whether someone holds the lock.
    pub fn is_locked(&self) -> bool {
        self.state.lock().locked
    }

    /// The value, which `&mut self` proves nobody else can reach.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

/// A future for the lock ([`Mutex::lock`]). Dropping it gives up its place
/// in line.
pub struct Lock<'a, T> {
    mutex: &'a Mutex<T>,
    /// Its place in line, once it waits.
    ticket: Option<u64>,
}

impl<'a, T> Future for Lock<'a, T> {
    type Output = MutexGuard<'a, T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<MutexGuard<'a, T>> {
        let mutex = self.mutex;
        let mut state = mutex.state.lock();
        let next = state.expire();
        if let (Some(ticket), Some((granted, _))) = (self.ticket, state.granted)
            && ticket == granted
        {
            state.granted = None;
            drop(state);
            self.ticket = None;
            wake(next);
            return Poll::Ready(MutexGuard { mutex });
        }
        let poll = match self.ticket {
            // (With a ticket: it was handed the lock, let it go, and nobody
            // took it, so nobody would wake it.)
            _ if !state.locked => {
                state.locked = true;
                self.ticket = None;
                Poll::Ready(MutexGuard { mutex })
            }
            None => {
                self.ticket = Some(state.enqueue(cx.waker()));
                Poll::Pending
            }
            Some(ticket) => {
                match state.queue.iter_mut().find(|(t, _)| *t == ticket) {
                    Some((_, waker)) => waker.clone_from(cx.waker()),
                    // It was handed the lock and let it go (see `Mutex`).
                    None => self.ticket = Some(state.enqueue(cx.waker())),
                }
                Poll::Pending
            }
        };
        // The first in line watches a lock that was handed over and not
        // yet taken (see `Mutex`).
        let watches = poll.is_pending()
            && state.granted.is_some()
            && state.queue.front().map(|(t, _)| *t) == self.ticket;
        drop(state);
        if watches {
            crate::queue::wake_next_pass(cx.waker());
        }
        wake(next);
        poll
    }
}

impl<T> Drop for Lock<'_, T> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket else { return };
        let mut state = self.mutex.state.lock();
        if state.granted.is_some_and(|(granted, _)| granted == ticket) {
            // It was handed the lock but never took it: pass it on.
            state.granted = None;
            let next = state.release();
            drop(state);
            wake(next);
        } else {
            state.queue.retain(|(t, _)| *t != ticket);
        }
    }
}

/// Holding the lock. Dropping it unlocks, handing the lock to the first in
/// line.
pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
}

// SAFETY: a guard gives `&T` to whoever it is shared with, like
// `std::sync::MutexGuard`.
unsafe impl<T: Sync> Sync for MutexGuard<'_, T> {}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this guard is the only one (see `Mutex`), so nothing else
        // reaches the value while it lives.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`, and `&mut self` makes this the only
        // reference made through the guard.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        let next = self.mutex.state.lock().release();
        wake(next);
    }
}

/// Holding the lock of a mutex in an [`Arc`] ([`Mutex::try_lock_owned`]).
/// Dropping it unlocks, as [`MutexGuard`] does.
pub struct OwnedMutexGuard<T> {
    mutex: Arc<Mutex<T>>,
}

// SAFETY: as for `MutexGuard`: sharing the guard shares `&T`. (Without this,
// the guard would be `Sync` whenever `T: Send`, through its `Arc`.)
unsafe impl<T: Sync> Sync for OwnedMutexGuard<T> {}

impl<T> Deref for OwnedMutexGuard<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this guard holds the lock (see `Mutex`), so nothing else
        // reaches the value while it lives.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> DerefMut for OwnedMutexGuard<T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`, and `&mut self` makes this the only
        // reference made through the guard.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T> Drop for OwnedMutexGuard<T> {
    fn drop(&mut self) {
        let next = self.mutex.state.lock().release();
        wake(next);
    }
}
