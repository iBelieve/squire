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
pub struct Mutex<T> {
    state: spin::Mutex<State>,
    value: UnsafeCell<T>,
}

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
    /// The ticket that was handed the lock and has not taken it yet.
    granted: Option<u64>,
    next_ticket: u64,
}

impl State {
    /// Unlock, or hand the lock to the first in line. Returns whom to wake.
    fn release(&mut self) -> Option<Waker> {
        match self.queue.pop_front() {
            Some((ticket, waker)) => {
                self.granted = Some(ticket);
                Some(waker)
            }
            None => {
                self.locked = false;
                None
            }
        }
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

    /// The lock, if nobody holds it or waits for it.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let mut state = self.state.lock();
        if state.locked {
            return None;
        }
        state.locked = true;
        Some(MutexGuard { mutex: self })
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
        match self.ticket {
            None if !state.locked => {
                state.locked = true;
                Poll::Ready(MutexGuard { mutex })
            }
            None => {
                let ticket = state.next_ticket;
                state.next_ticket += 1;
                state.queue.push_back((ticket, cx.waker().clone()));
                drop(state);
                self.ticket = Some(ticket);
                Poll::Pending
            }
            Some(ticket) if state.granted == Some(ticket) => {
                state.granted = None;
                drop(state);
                self.ticket = None;
                Poll::Ready(MutexGuard { mutex })
            }
            Some(ticket) => {
                if let Some((_, waker)) = state.queue.iter_mut().find(|(t, _)| *t == ticket) {
                    waker.clone_from(cx.waker());
                }
                Poll::Pending
            }
        }
    }
}

impl<T> Drop for Lock<'_, T> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket else { return };
        let mut state = self.mutex.state.lock();
        if state.granted == Some(ticket) {
            // It was handed the lock but never took it: pass it on.
            state.granted = None;
            let next = state.release();
            drop(state);
            if let Some(waker) = next {
                waker.wake();
            }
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
        if let Some(waker) = next {
            waker.wake();
        }
    }
}

/// Holding the lock of a mutex in an [`Arc`] ([`Mutex::try_lock_owned`]).
/// Dropping it unlocks, as [`MutexGuard`] does.
pub struct OwnedMutexGuard<T> {
    mutex: Arc<Mutex<T>>,
}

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
        if let Some(waker) = next {
            waker.wake();
        }
    }
}
