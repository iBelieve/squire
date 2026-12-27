//! The locks Wasmtime asks its embedder for (`custom-sync-primitives`), each
//! a word that starts as zero: a core that has to wait for one spins.
//!
//! Wasmtime holds them for a short while, never while a task waits. The kernel
//! preempts WebAssembly only, not Wasmtime, so whoever holds one is running.

use core::hint::spin_loop;
use core::sync::atomic::{AtomicUsize, Ordering};

const FREE: usize = 0;
/// One holder, who may write. Readers are counted from 1 on.
const WRITING: usize = usize::MAX;

/// Take `lock` alone.
pub fn write(lock: &AtomicUsize) {
    while lock
        .compare_exchange_weak(FREE, WRITING, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        while lock.load(Ordering::Relaxed) != FREE {
            spin_loop();
        }
    }
}

/// Give back what [`write()`] took.
pub fn write_release(lock: &AtomicUsize) {
    lock.store(FREE, Ordering::Release);
}

/// Take `lock` along with other readers. A reader never waits for a writer
/// that waits itself, so whoever reads already may do so again.
pub fn read(lock: &AtomicUsize) {
    let mut readers = lock.load(Ordering::Relaxed);
    loop {
        if readers == WRITING {
            spin_loop();
            readers = lock.load(Ordering::Relaxed);
            continue;
        }
        match lock.compare_exchange_weak(readers, readers + 1, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => return,
            Err(now) => readers = now,
        }
    }
}

/// Give back what [`read`] took.
pub fn read_release(lock: &AtomicUsize) {
    lock.fetch_sub(1, Ordering::Release);
}

/// Be done with `lock`, which is free: it holds nothing to give back.
pub fn free(lock: &AtomicUsize) {
    debug_assert_eq!(lock.load(Ordering::Relaxed), FREE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::thread;

    struct Shared {
        lock: AtomicUsize,
        pair: UnsafeCell<(u32, u32)>,
    }

    // SAFETY: the tests reach `pair` only with `lock` taken.
    unsafe impl Sync for Shared {}

    impl Shared {
        fn pair(&self) -> *mut (u32, u32) {
            self.pair.get()
        }
    }

    #[test]
    fn a_writer_is_alone_and_readers_are_not() {
        const TURNS: u32 = if cfg!(miri) { 30 } else { 10_000 };
        let shared = Shared {
            lock: AtomicUsize::new(0),
            pair: UnsafeCell::new((0, 0)),
        };
        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..TURNS {
                        write(&shared.lock);
                        // SAFETY: the lock is taken, to write.
                        let pair = unsafe { &mut *shared.pair() };
                        pair.0 += 1;
                        pair.1 += 1;
                        write_release(&shared.lock);
                    }
                });
                scope.spawn(|| {
                    for _ in 0..TURNS {
                        read(&shared.lock);
                        // Again, as a reader may.
                        read(&shared.lock);
                        // SAFETY: the lock is taken, to read.
                        let pair = unsafe { *shared.pair() };
                        assert_eq!(pair.0, pair.1);
                        read_release(&shared.lock);
                        read_release(&shared.lock);
                    }
                });
            }
        });
        assert_eq!(shared.lock.into_inner(), FREE);
        assert_eq!(shared.pair.into_inner(), (2 * TURNS, 2 * TURNS));
    }
}
