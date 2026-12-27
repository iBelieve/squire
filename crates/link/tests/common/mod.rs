//! What the tests run on: a scheduler with several threads, as the kernel has
//! one on every core.

use squire_sched::{Clock, Handle, Scheduler};
use std::cell::Cell;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Thread;
use std::time::{Duration, Instant};
use wasmtime::Result;

/// How many threads run each test's scheduler.
const CORES: usize = 4;

/// The host's clock, and the threads that wait by it.
struct Host {
    start: Instant,
    threads: [OnceLock<Thread>; CORES],
    /// How many of them have nothing to do.
    idle: AtomicUsize,
}

impl Clock for Host {
    fn now_ns(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn idle(&self, core: usize, _until: Option<u64>, woken: &dyn Fn() -> bool) {
        self.threads[core].get_or_init(std::thread::current);
        self.idle.fetch_add(1, Ordering::SeqCst);
        if !woken() {
            std::thread::park_timeout(Duration::from_millis(1));
        }
        self.idle.fetch_sub(1, Ordering::SeqCst);
    }

    fn wake(&self, core: usize) {
        if let Some(thread) = self.threads[core].get() {
            thread.unpark();
        }
    }
}

thread_local! {
    /// The clock of the test that this thread runs.
    static HOST: Cell<Option<&'static Host>> = const { Cell::new(None) };
}

/// Run `test` as a task on a scheduler of its own, with other tasks that it
/// spawns, on several threads, until it is done, or for half a minute at
/// most: what nobody wakes would wait forever.
pub fn run<F: Future<Output = Result<()>> + Send + 'static>(test: impl FnOnce(Handle) -> F) -> Result<()> {
    let host: &'static Host = Box::leak(Box::new(Host {
        start: Instant::now(),
        threads: Default::default(),
        idle: AtomicUsize::new(0),
    }));
    let scheduler = Scheduler::new(host);
    let result = Arc::new(Mutex::new(None));
    let (done, test) = (result.clone(), test(scheduler.handle()));
    scheduler
        .handle()
        .spawn(async move { *done.lock().unwrap() = Some(test.await) });
    let panicked = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for core in 0..CORES {
            let (scheduler, result, panicked) = (&scheduler, &result, &panicked);
            scope.spawn(move || {
                let _tells = Tells(panicked);
                HOST.set(Some(host));
                while result.lock().unwrap().is_none() && !panicked.load(Ordering::Relaxed) {
                    scheduler.step(core);
                    assert!(host.start.elapsed().as_secs() < 30, "the test hangs");
                }
            });
        }
    });
    result.lock().unwrap().take().expect("the test is done")
}

/// Sets it if the thread that has this panics, so that the others stop too.
struct Tells<'a>(&'a AtomicBool);

impl Drop for Tells<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

/// Let the other tasks run, until all of them wait for something, or for a
/// while if one never does.
#[allow(dead_code, reason = "not every test needs it")]
pub async fn a_while() {
    let host = HOST.get().expect("in a test's task");
    let start = host.now_ns();
    let mut nothing_ran = 0;
    while nothing_ran < 20 && host.now_ns() - start < 100_000_000 {
        // Any other task that is ready is ahead of this one.
        squire_sched::yield_now().await;
        if host.idle.load(Ordering::SeqCst) == CORES - 1 {
            nothing_ran += 1;
        }
    }
}

/// Let the other tasks run until `done` says true.
#[allow(dead_code, reason = "not every test needs it")]
pub async fn until(mut done: impl FnMut() -> bool) {
    while !done() {
        squire_sched::yield_now().await;
    }
}
