//! Serving many calls at once, for a callee that exports async functions, and
//! running what goes on in any callee between calls.
//!
//! What callers ask of it goes in its [`Queue`]. While anything is there, a
//! task of the kernel's scheduler (a session) has the instance locked, and
//! runs all of it in one event loop of Wasmtime's: a request starts as soon
//! as it is in the queue, and goes on while others wait. An async function
//! lets others run whenever it waits, and between, as the component model
//! says; one that is not async runs from start to finish.
//!
//! Nothing bounds how much runs at once here, since a call may wait for one
//! that comes after it: each caller has a bound ([`Counts`]).
//!
//! A trap ends the instance, and so every call it was serving: each fails
//! with the trap's message. Requests that had not started go to the
//! instance that takes its place.
//!
//! A call whose caller cancelled it, or is gone, goes on to its end, for the
//! component model has no way to stop it that a guest must follow. The
//! resources it returns are dropped then.
//!
//! A session also lasts while a stream has an end in the instance's store
//! (see `stream.rs`), since what is at that end may be a task that goes on
//! after its call returned; and while any task of the instance is left, or its
//! `run` goes on in the background (see `background.rs`). So does
//! the session of a callee that has no async functions, whose calls are all
//! direct. With nothing else to do, it lets those have the
//! instance who wait to call it directly: they run its event loop too.
//!
//! Once nobody holds the callee, the session ends, whatever it is serving,
//! and the instance with it.

use crate::passed::{self, Passed};
use crate::shared::Loan;
use crate::stream::{self, Passing, Side, Streams};
use crate::{Cleanup, Cleanups, Given, Live, Returned, Running, size};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::mem::take;
use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};
use futures::StreamExt;
use futures::channel::oneshot;
use futures::stream::FuturesUnordered;
use squire_sched::Handle;
use wasmtime::component::{Accessor, ResourceAny, Val};
use wasmtime::{AsContextMut, Result, format_err};

/// The most calls of async functions a caller may have under way through
/// its links at a time: it can start them without waiting for any, and the
/// kernel keeps the arguments of each in its heap.
pub const MAX_CALLS: usize = 256;

/// The most bytes those arguments may take, if there is more than one call.
pub const MAX_ARGUMENT_BYTES: usize = 16 << 20;

/// The most bytes of results that may wait for a caller to take them, if
/// there is more than one.
pub const MAX_RESULT_BYTES: usize = 64 << 20;

/// What a caller's calls of async functions take in the kernel, until each
/// is over: that is when the callee is done with it, even if the caller
/// cancelled it, and the caller has its result.
#[derive(Default)]
pub(crate) struct Counts {
    calls: AtomicUsize,
    arguments: AtomicUsize,
    results: AtomicUsize,
}

/// A call that counts in its caller's [`Counts`], until dropped.
pub(crate) struct Counted {
    counts: Arc<Counts>,
    arguments: usize,
    results: usize,
}

impl Counted {
    /// Count a call with `params`, or say why there are too many.
    pub(crate) fn new(counts: &Arc<Counts>, params: &[Val]) -> Result<Counted, String> {
        // (Dropped if it is one too many.)
        let counted = Counted {
            counts: counts.clone(),
            arguments: size(params),
            results: 0,
        };
        let calls = counts.calls.fetch_add(1, Ordering::Relaxed);
        let bytes = counts.arguments.fetch_add(counted.arguments, Ordering::Relaxed);
        if calls >= MAX_CALLS {
            return Err(format!("too many calls at once (at most {MAX_CALLS})"));
        }
        if calls > 0 && bytes + counted.arguments > MAX_ARGUMENT_BYTES {
            return Err(format!(
                "the arguments of the calls under way take more than {MAX_ARGUMENT_BYTES} bytes"
            ));
        }
        Ok(counted)
    }

    /// The call gave `values`, which wait for the caller.
    fn returned(&mut self, values: &[Val]) -> Result<(), String> {
        self.results = size(values);
        let before = self.counts.results.fetch_add(self.results, Ordering::Relaxed);
        if before > 0 && before + self.results > MAX_RESULT_BYTES {
            return Err(format!(
                "the results of calls that wait to be taken take more than {MAX_RESULT_BYTES} bytes"
            ));
        }
        Ok(())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.counts.calls.fetch_sub(1, Ordering::Relaxed);
        self.counts.arguments.fetch_sub(self.arguments, Ordering::Relaxed);
        self.counts.results.fetch_sub(self.results, Ordering::Relaxed);
    }
}

/// What a callee is asked to do.
pub(crate) struct Queue<U: Send + 'static> {
    live: Arc<squire_sched::Mutex<Live<U>>>,
    state: spin::Mutex<State<U>>,
}

struct State<U: Send + 'static> {
    requests: VecDeque<Request<U>>,
    /// Whether a session is running.
    session: bool,
    /// Whether nobody holds the callee.
    closed: bool,
    /// How many wait to call it directly (see [`Queue::wait_for_lock`]).
    waiting: usize,
    /// Wakes the session, if it waits for requests.
    waker: Option<Waker>,
    /// Counts the instance, from when nobody holds the callee until
    /// whoever still has the queue has let go of it. (Dropped after `live`.)
    closing: Option<Cleanup>,
}

enum Request<U: Send + 'static> {
    Call(Call<U>),
    Drop(Dropping),
}

/// What a call passes.
pub(crate) struct Arguments<U: Send + 'static> {
    pub(crate) values: Vec<Val>,
    /// The callee's resources in `values`.
    pub(crate) given: Vec<Given>,
    /// The streams and shared buffers in `values`.
    pub(crate) passing: Vec<Passing>,
    /// The resources in `values` that the callee has from others.
    pub(crate) passed: Vec<Passed<U>>,
}

/// One who waits to call the callee directly, until dropped.
pub(crate) struct WaitsForLock<'a, U: Send + 'static>(&'a Queue<U>);

impl<U: Send + 'static> Drop for WaitsForLock<'_, U> {
    fn drop(&mut self) {
        self.0.state.lock().waiting -= 1;
    }
}

struct Call<U: Send + 'static> {
    /// Its number (see [`crate::Export::Func`]).
    func: usize,
    arguments: Arguments<U>,
    results: usize,
    /// For an async function.
    counted: Option<Counted>,
    reply: Reply<U>,
}

/// A resource to drop, of the instance `generation`.
struct Dropping {
    resource: ResourceAny,
    generation: u64,
    /// Whoever waits for it, until it is done, or has to wait for a call:
    /// dropped then.
    done: Option<oneshot::Sender<()>>,
}

/// What a call returned, until its caller has it: if it is gone, the
/// resources drop.
struct Unclaimed<U: Send + 'static> {
    returned: Option<Returned<U>>,
    queue: Arc<Queue<U>>,
    scheduler: Handle,
    _counted: Option<Counted>,
}

impl<U: Send + 'static> Drop for Unclaimed<U> {
    fn drop(&mut self) {
        let Some(mut returned) = self.returned.take() else {
            return;
        };
        let mut resources = Vec::new();
        // (It fails for no resource.)
        let _ = passed::for_each_own(&mut returned.values, &returned.passed, &mut |resource| {
            resources.push(*resource);
            Ok(())
        });
        for resource in resources {
            drop(
                self.queue
                    .drop_resource(&self.scheduler, resource, returned.generation),
            );
        }
    }
}

impl<U: Send + 'static> Queue<U> {
    /// The queue of the callee that `live` makes, given the queue.
    pub(crate) fn new(live: impl FnOnce(Weak<Self>) -> Arc<squire_sched::Mutex<Live<U>>>) -> Arc<Self> {
        Arc::new_cyclic(|queue| Queue {
            live: live(queue.clone()),
            state: spin::Mutex::new(State {
                requests: VecDeque::new(),
                session: false,
                closed: false,
                waiting: 0,
                waker: None,
                closing: None,
            }),
        })
    }

    pub(crate) fn live(&self) -> Arc<squire_sched::Mutex<Live<U>>> {
        self.live.clone()
    }

    /// Someone waits to call the callee directly, until this is dropped: a
    /// session that only has streams or tasks to run gives way.
    pub(crate) fn wait_for_lock(self: &Arc<Self>) -> WaitsForLock<'_, U> {
        let mut state = self.state.lock();
        state.waiting += 1;
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        WaitsForLock(self)
    }

    /// Call the function `func` with `arguments`: what it returns, or a
    /// message saying why it failed. The call is made now, whether or not the
    /// future is awaited.
    pub(crate) fn call(
        self: &Arc<Self>,
        scheduler: &Handle,
        func: usize,
        arguments: Arguments<U>,
        results: usize,
        counted: Option<Counted>,
    ) -> impl Future<Output = Result<Returned<U>, String>> + Send + use<U> {
        let (reply, answer) = oneshot::channel();
        let call = Call {
            func,
            arguments,
            results,
            counted,
            reply,
        };
        self.push(scheduler, Request::Call(call));
        async move {
            let mut unclaimed = answer
                .await
                .expect("a session answers each call while its callee is held")?;
            Ok(unclaimed.returned.take().expect("not claimed yet"))
        }
    }

    /// Drop `resource`, of the instance `generation`; done once it is, or
    /// that instance is gone, or it has to wait for a call that the resource
    /// is lent to. It drops whether or not the future is awaited.
    pub(crate) fn drop_resource(
        self: &Arc<Self>,
        scheduler: &Handle,
        resource: ResourceAny,
        generation: u64,
    ) -> impl Future<Output = ()> + Send + use<U> {
        let (done, dropped) = oneshot::channel();
        let dropping = Dropping {
            resource,
            generation,
            done: Some(done),
        };
        self.push(scheduler, Request::Drop(dropping));
        async move {
            let _ = dropped.await;
        }
    }

    /// Put a request in the queue, and start a session if none is running.
    fn push(self: &Arc<Self>, scheduler: &Handle, request: Request<U>) {
        let mut state = self.state.lock();
        if state.closed {
            // (Dropped once unlocked: it may hold what pushes again.)
            drop(state);
            return;
        }
        state.requests.push_back(request);
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        self.start_session(scheduler);
    }

    /// Start a session if none is running.
    pub(crate) fn start_session(self: &Arc<Self>, scheduler: &Handle) {
        let mut state = self.state.lock();
        let running = state.closed || core::mem::replace(&mut state.session, true);
        drop(state);
        if !running {
            scheduler.spawn(session(self.clone(), scheduler.clone()));
        }
    }

    /// Nobody holds the callee any more: end the session, counted in
    /// `cleanups` until the instance is gone.
    pub(crate) fn close(&self, cleanups: Option<&Cleanups>) {
        let mut state = self.state.lock();
        state.closed = true;
        // (Also without a session: one that just ended may still have the
        // queue, and so may a task that restarts the instance.)
        state.closing = cleanups.map(Cleanup::new);
        let waker = state.waker.take();
        let requests = take(&mut state.requests);
        drop(state);
        drop(requests);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) fn closed(&self) -> bool {
        self.state.lock().closed
    }

    /// Whether someone waits to call the callee directly.
    fn is_waited_for(&self) -> bool {
        self.state.lock().waiting > 0
    }

    /// The next request, or else wake `waker` when there is one.
    fn next(&self, waker: &Waker) -> Option<Request<U>> {
        let mut state = self.state.lock();
        let request = state.requests.pop_front();
        state.waker = request.is_none().then(|| waker.clone());
        request
    }

    /// End the session, unless there are requests, or tasks (`has_tasks`), or
    /// any of `streams` is open. (One that opens later starts another.)
    fn end(&self, has_tasks: bool, streams: Option<&Streams>) -> bool {
        let mut state = self.state.lock();
        let goes_on = has_tasks || streams.is_some_and(Streams::any_open);
        state.session = !state.closed && (goes_on || !state.requests.is_empty());
        state.waker = None;
        !state.session
    }
}

/// Do what is in `queue`, until it is empty, and the instance has nothing
/// left to do.
async fn session<U: Send + 'static>(queue: Arc<Queue<U>>, scheduler: Handle) {
    loop {
        // Unlocked between, for those who wait to call it directly.
        let mut live = queue.live.lock().await;
        let mut open = BTreeMap::new();
        let has_tasks = match run(&queue, &scheduler, &mut live, &mut open).await {
            Ok(has_tasks) => has_tasks,
            Err(trap) => {
                let message = live.trapped(trap).await;
                for reply in open.into_values() {
                    let _ = reply.send(Err(message.clone()));
                }
                // The one that takes its place may have started some.
                live.running.is_some()
            }
        };
        // (Still locked, so that an instance that another call starts later
        // gets a session of its own.)
        let ended = queue.end(has_tasks, live.running.as_ref().map(|running| &running.streams));
        drop(live);
        if ended {
            return;
        }
        // Whoever waits for the lock may be in a task that does not ask for
        // it right now, and lose its turn to this one. It has to get the
        // chance to ask, or this goes round forever.
        squire_sched::yield_now().await;
    }
}

/// The calls that are open, by number, and where each one's result goes.
type Open<U> = BTreeMap<u64, Reply<U>>;
type Reply<U> = oneshot::Sender<Result<Unclaimed<U>, String>>;

/// A request under way: gives its number and results as it is done, or the
/// error that it trapped with.
type Work<'a> = Pin<Box<dyn Future<Output = Result<(u64, Vec<Val>)>> + Send + 'a>>;

/// Do what is in `queue` with the instance running now, until nothing is
/// left to do, someone waits to call it directly, nobody holds the callee, or
/// it traps. The calls that were `open` then stay there. Gives whether the
/// instance has tasks left, its `run` in the background included.
async fn run<U: Send + 'static>(
    queue: &Arc<Queue<U>>,
    scheduler: &Handle,
    live: &mut Live<U>,
    open: &mut Open<U>,
) -> Result<bool> {
    let gone = live.gone();
    let generation = live.generation;
    let Live {
        running,
        funcs,
        links,
        supervisor,
        background,
        ..
    } = live;
    let Some(running) = running else {
        while let Some(request) = queue.next(Waker::noop()) {
            if let Request::Call(call) = request {
                let _ = call.reply.send(Err(gone.clone()));
            }
        }
        return Ok(false);
    };
    let Running {
        store,
        instance,
        resources: types,
        streams,
        buffers,
        run,
    } = running;
    let (instance, links) = (*instance, *links);
    store
        .run_concurrent(async |accessor| {
            let mut work = FuturesUnordered::<Work<'_>>::new();
            // The resources lent to each open call; and those to drop that
            // are, once it is done. (A caller that is gone drops what it
            // held, while its calls go on.)
            let mut lent: BTreeMap<u64, Vec<ResourceAny>> = BTreeMap::new();
            let mut later: Vec<Dropping> = Vec::new();
            // The shared buffers lent to each.
            let mut loans: BTreeMap<u64, Vec<Loan>> = BTreeMap::new();
            let mut counts: BTreeMap<u64, Counted> = BTreeMap::new();
            let mut last = 0;
            let mut step = |cx: &mut Context<'_>| loop {
                if let Some(end) = run.ended(cx.waker()) {
                    // (This may let go of the callee.)
                    *background = None;
                    if let Some(supervisor) = supervisor {
                        supervisor.ran(end);
                    }
                }
                while let Some(request) = queue.next(cx.waker()) {
                    last += 1;
                    let number = last;
                    let mut call = match request {
                        Request::Call(call) => call,
                        Request::Drop(mut dropping) => {
                            if is_lent(&lent, dropping.resource) {
                                // Its holder may be the one the call waits
                                // for.
                                dropping.done = None;
                                later.push(dropping);
                            } else if dropping.generation == generation {
                                work.push(Box::pin(drop_now(accessor, number, dropping)));
                            }
                            continue;
                        }
                    };
                    // A caller can give away what a call it cancelled still
                    // borrows.
                    let mut lent_buffers = Vec::new();
                    let refused = if call.reply.is_canceled() {
                        Some("cancelled".into())
                    } else if call
                        .arguments
                        .given
                        .iter()
                        .any(|given| given.generation != generation)
                    {
                        Some(gone.clone())
                    } else if call
                        .arguments
                        .given
                        .iter()
                        .any(|given| given.owned && is_lent(&lent, given.resource))
                    {
                        Some("the resource is still lent to a call that was cancelled".into())
                    } else {
                        let passing = take(&mut call.arguments.passing);
                        let passed = take(&mut call.arguments.passed);
                        let values = &mut call.arguments.values;
                        let passed = accessor.with(|mut access| {
                            let store = access.as_context_mut();
                            passed::give_callee(store, links, types, values, passed)?;
                            let store = access.as_context_mut();
                            stream::give(store, values, passing, streams, buffers, Side::Callee)
                        });
                        match passed {
                            Ok(loans) => {
                                lent_buffers = loans;
                                None
                            }
                            Err(e) => Some(format!("{}", e.root_cause())),
                        }
                    };
                    if let Some(message) = refused {
                        // Those that are still here go, as the caller gave
                        // them up.
                        for given in call.arguments.given.iter().filter(|given| given.owned) {
                            drop(queue.drop_resource(scheduler, given.resource, given.generation));
                        }
                        let _ = call.reply.send(Err(message));
                        continue;
                    }
                    let borrowed = call.arguments.given.iter().filter(|given| !given.owned);
                    lent.insert(number, borrowed.map(|given| given.resource).collect());
                    loans.insert(number, lent_buffers);
                    open.insert(number, call.reply);
                    if let Some(counted) = call.counted {
                        counts.insert(number, counted);
                    }
                    let (index, params) = (&funcs[call.func], call.arguments.values);
                    let mut values = vec![Val::Bool(false); call.results];
                    work.push(Box::pin(async move {
                        let func = accessor
                            .with(|mut access| instance.get_func(&mut access, index))
                            // The supervisor broke its promise of the same
                            // component.
                            .ok_or_else(|| format_err!("it has no such function"))?;
                        func.call_concurrent(accessor, &params, &mut values).await?;
                        Ok((number, values))
                    }));
                }
                // (Asked once there is a waker for it.)
                if queue.closed() {
                    return Poll::Ready(Ok(false));
                }
                let (number, mut values) = match work.poll_next_unpin(cx) {
                    Poll::Ready(Some(Ok(done))) => done,
                    Poll::Ready(Some(Err(trap))) => return Poll::Ready(Err(trap)),
                    Poll::Ready(None) => {
                        let has_open = streams.wait(cx.waker());
                        let has_tasks = accessor.poll_no_interesting_tasks(cx).is_pending() || run.is_going();
                        // (Asked once there are wakers for all four.)
                        return match (has_open || has_tasks) && !queue.is_waited_for() {
                            true => Poll::Pending,
                            false => Poll::Ready(Ok(has_tasks)),
                        };
                    }
                    Poll::Pending => return Poll::Pending,
                };
                // Of a resource, dropped: nobody waits for more.
                let Some(reply) = open.remove(&number) else {
                    continue;
                };
                let passing: Result<_> = accessor.with(|mut access| {
                    let store = access.as_context_mut();
                    let passed = passed::take_out(store, links, types, &mut values)?;
                    let store = access.as_context_mut();
                    let passing = stream::take_out(store, &mut values, streams, buffers, Side::Callee)?;
                    Ok((passing, passed))
                });
                lent.remove(&number);
                loans.remove(&number);
                for dropping in take(&mut later) {
                    match is_lent(&lent, dropping.resource) {
                        true => later.push(dropping),
                        false => {
                            last += 1;
                            work.push(Box::pin(drop_now(accessor, last, dropping)));
                        }
                    }
                }
                let mut counted = counts.remove(&number);
                let (passing, passed, refused) = match passing {
                    Ok((passing, passed)) => {
                        let refused = counted.as_mut().and_then(|c| c.returned(&values).err());
                        (passing, passed, refused)
                    }
                    Err(e) => (Vec::new(), Vec::new(), Some(format!("{}", e.root_cause()))),
                };
                let unclaimed = Unclaimed {
                    returned: Some(Returned {
                        values,
                        generation,
                        types: types.clone(),
                        passing,
                        passed,
                    }),
                    queue: queue.clone(),
                    scheduler: scheduler.clone(),
                    _counted: counted,
                };
                // If the caller is gone, what it returned drops.
                let _ = reply.send(match refused {
                    Some(message) => Err(message),
                    None => Ok(unclaimed),
                });
            };
            core::future::poll_fn(|cx| step(cx)).await
        })
        .await
        .flatten()
}

fn is_lent(lent: &BTreeMap<u64, Vec<ResourceAny>>, resource: ResourceAny) -> bool {
    lent.values().any(|lent| lent.contains(&resource))
}

async fn drop_now<U: Send + 'static>(
    accessor: &Accessor<U>,
    number: u64,
    dropping: Dropping,
) -> Result<(u64, Vec<Val>)> {
    dropping.resource.resource_drop_concurrent(accessor).await?;
    Ok((number, Vec::new()))
}
