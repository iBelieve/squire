//! Serving many calls at once, for a callee that exports async functions.
//!
//! What callers ask of it goes in its [`Queue`]. While anything is there, a
//! task of the kernel's scheduler (a session) has the instance locked, and
//! runs all of it in one event loop of Wasmtime's: a request starts as soon
//! as it is in the queue, and goes on while others wait. An async function
//! lets others run whenever it waits, and between, as the component model
//! says; one that is not async runs from start to finish.
//!
//! Nothing bounds how much runs at once here, since a call may wait for one
//! that comes after it: each caller has a bound ([`crate::MAX_CALLS`]).
//!
//! A trap ends the instance, and so every call it was serving: each fails
//! with the trap's message. Requests that had not started go to the
//! instance that takes its place.
//!
//! A call whose caller is gone goes on to its end, for the component model
//! has no way to stop it that a guest must follow. The resources it returns
//! are dropped then.

use crate::{Callee, Given, Live, Returned, Running, for_each_resource};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::mem::take;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use futures::StreamExt;
use futures::channel::oneshot;
use futures::stream::FuturesUnordered;
use squire_sched::Handle;
use wasmtime::component::{Accessor, ResourceAny, Val};
use wasmtime::{Error, Result, format_err};

/// What a callee is asked to do.
pub(crate) struct Queue<U: Send + 'static>(spin::Mutex<State<U>>);

struct State<U: Send + 'static> {
    requests: VecDeque<Request<U>>,
    /// Whether a session is running.
    session: bool,
    /// Wakes the session, if it waits for requests.
    waker: Option<Waker>,
}

impl<U: Send> Default for Queue<U> {
    fn default() -> Self {
        Queue(spin::Mutex::new(State {
            requests: VecDeque::new(),
            session: false,
            waker: None,
        }))
    }
}

enum Request<U: Send + 'static> {
    Call(Call<U>),
    Drop(Dropping),
}

struct Call<U: Send + 'static> {
    /// Its number (see [`crate::Export::Func`]).
    func: usize,
    params: Vec<Val>,
    /// The resources in `params`.
    given: Vec<Given>,
    results: usize,
    reply: oneshot::Sender<Result<Unclaimed<U>, String>>,
}

/// A resource to drop, of the instance `generation`.
struct Dropping {
    resource: ResourceAny,
    generation: u64,
    /// Dropped when it is done.
    _done: oneshot::Sender<()>,
}

/// What a call returned, until its caller has it: if it is gone, the
/// resources drop.
struct Unclaimed<U: Send + 'static> {
    returned: Option<Returned>,
    callee: Arc<Callee<U>>,
    scheduler: Handle,
}

impl<U: Send + 'static> Drop for Unclaimed<U> {
    fn drop(&mut self) {
        let (Some(mut returned), Some(queue)) = (self.returned.take(), &self.callee.queue) else {
            return;
        };
        let mut resources = Vec::new();
        // (It fails for no resource.)
        let _ = for_each_resource(&mut returned.values, &mut |resource| {
            resources.push(*resource);
            Ok(())
        });
        for resource in resources {
            drop(queue.drop_resource(&self.callee, &self.scheduler, resource, returned.generation));
        }
    }
}

impl<U: Send + 'static> Queue<U> {
    /// Call the function `func` of `callee`, whose queue this is, with
    /// `params`, which hold the resources `given`: what it returns, or a
    /// message saying why it failed. The call is made now, whether or not
    /// the future is awaited.
    pub(crate) fn call(
        &self,
        callee: &Arc<Callee<U>>,
        scheduler: &Handle,
        func: usize,
        params: Vec<Val>,
        given: Vec<Given>,
        results: usize,
    ) -> impl Future<Output = Result<Returned, String>> + Send + use<U> {
        let (reply, answer) = oneshot::channel();
        let call = Call {
            func,
            params,
            given,
            results,
            reply,
        };
        self.push(callee, scheduler, Request::Call(call));
        async move {
            let mut unclaimed = answer.await.expect("a session answers each call")?;
            Ok(unclaimed.returned.take().expect("not claimed yet"))
        }
    }

    /// Drop `resource`, of the instance `generation` of `callee`, whose
    /// queue this is; done once it is, or that instance is gone. That
    /// happens whether or not the future is awaited.
    pub(crate) fn drop_resource(
        &self,
        callee: &Arc<Callee<U>>,
        scheduler: &Handle,
        resource: ResourceAny,
        generation: u64,
    ) -> impl Future<Output = ()> + Send + use<U> {
        let (done, dropped) = oneshot::channel();
        let dropping = Dropping {
            resource,
            generation,
            _done: done,
        };
        self.push(callee, scheduler, Request::Drop(dropping));
        async move {
            let _ = dropped.await;
        }
    }

    /// Put a request in the queue, and start a session if none is running.
    fn push(&self, callee: &Arc<Callee<U>>, scheduler: &Handle, request: Request<U>) {
        let mut state = self.0.lock();
        state.requests.push_back(request);
        let waker = state.waker.take();
        let running = core::mem::replace(&mut state.session, true);
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        if !running {
            scheduler.spawn(session(callee.clone(), scheduler.clone()));
        }
    }

    /// The next request, or else wake `waker` when there is one.
    fn next(&self, waker: &Waker) -> Option<Request<U>> {
        let mut state = self.0.lock();
        let request = state.requests.pop_front();
        state.waker = request.is_none().then(|| waker.clone());
        request
    }

    /// End the session, unless there are requests.
    fn end(&self) -> bool {
        let mut state = self.0.lock();
        state.session = !state.requests.is_empty();
        state.waker = None;
        !state.session
    }
}

/// Do what is in the queue of `callee`, until it is empty.
async fn session<U: Send + 'static>(callee: Arc<Callee<U>>, scheduler: Handle) {
    let queue = callee.queue.as_ref().expect("a callee with a queue");
    loop {
        // Unlocked between, for those who wait to call it directly.
        let mut live = callee.live.lock().await;
        let mut open = BTreeMap::new();
        if let Err(trap) = run(&callee, queue, &scheduler, &mut live, &mut open).await {
            let message = live.trapped(trap).await;
            for reply in open.into_values() {
                let _ = reply.send(Err(message.clone()));
            }
        }
        drop(live);
        if queue.end() {
            return;
        }
    }
}

/// The calls that are open, by number, and where each one's result goes.
type Open<U> = BTreeMap<u64, oneshot::Sender<Result<Unclaimed<U>, String>>>;

/// A request under way: gives its number and results as it is done, or the
/// error that it trapped with.
type Work<'a> = Pin<alloc::boxed::Box<dyn Future<Output = Result<(u64, Vec<Val>)>> + Send + 'a>>;

/// Do what is in `queue` with the instance running now, until nothing is
/// left to do, or it traps. The calls that were `open` then stay there.
async fn run<U: Send + 'static>(
    callee: &Arc<Callee<U>>,
    queue: &Queue<U>,
    scheduler: &Handle,
    live: &mut Live<U>,
    open: &mut Open<U>,
) -> Result<()> {
    let gone = live.gone();
    let generation = live.generation;
    let Some(running) = &mut live.running else {
        while let Some(request) = queue.next(Waker::noop()) {
            if let Request::Call(call) = request {
                let _ = call.reply.send(Err(gone.clone()));
            }
        }
        return Ok(());
    };
    let Running {
        store,
        instance,
        resources: types,
    } = running;
    let (instance, funcs) = (*instance, &live.funcs);
    store
        .run_concurrent(async |accessor| {
            let mut work = FuturesUnordered::<Work<'_>>::new();
            // The resources lent to each open call; and those to drop that
            // are, once it is done. (A caller that is gone drops what it
            // held, while its calls go on.)
            let mut lent: BTreeMap<u64, Vec<ResourceAny>> = BTreeMap::new();
            let mut later: Vec<Dropping> = Vec::new();
            let mut last = 0;
            let mut step = |cx: &mut Context<'_>| loop {
                while let Some(request) = queue.next(cx.waker()) {
                    last += 1;
                    match request {
                        Request::Drop(dropping) if dropping.generation != generation => {}
                        Request::Drop(dropping) if is_lent(&lent, dropping.resource) => later.push(dropping),
                        Request::Drop(dropping) => {
                            work.push(alloc::boxed::Box::pin(drop_now(accessor, last, dropping)));
                        }
                        Request::Call(call) => {
                            let Call {
                                func,
                                params,
                                given,
                                results,
                                reply,
                            } = call;
                            if given.iter().any(|given| given.generation != generation) {
                                // Those that are still here go now, as the
                                // caller gave them up.
                                for given in given {
                                    if given.owned {
                                        let (done, _) = oneshot::channel();
                                        queue.0.lock().requests.push_back(Request::Drop(Dropping {
                                            resource: given.resource,
                                            generation: given.generation,
                                            _done: done,
                                        }));
                                    }
                                }
                                let _ = reply.send(Err(gone.clone()));
                                continue;
                            }
                            let borrowed = given.iter().filter(|given| !given.owned);
                            lent.insert(last, borrowed.map(|given| given.resource).collect());
                            open.insert(last, reply);
                            let index = &funcs[func];
                            let number = last;
                            work.push(alloc::boxed::Box::pin(async move {
                                let func = accessor
                                    .with(|mut access| instance.get_func(&mut access, index))
                                    // The supervisor broke its promise of the
                                    // same component.
                                    .ok_or_else(|| format_err!("it has no such function"))?;
                                let mut values = vec![Val::Bool(false); results];
                                func.call_concurrent(accessor, &params, &mut values).await?;
                                Ok((number, values))
                            }));
                        }
                    }
                }
                match work.poll_next_unpin(cx) {
                    Poll::Ready(Some(Ok((number, values)))) => {
                        lent.remove(&number);
                        for dropping in take(&mut later) {
                            match is_lent(&lent, dropping.resource) {
                                true => later.push(dropping),
                                false => {
                                    last += 1;
                                    work.push(alloc::boxed::Box::pin(drop_now(accessor, last, dropping)));
                                }
                            }
                        }
                        if let Some(reply) = open.remove(&number) {
                            // If the caller is gone, what it returned drops.
                            let _ = reply.send(Ok(Unclaimed {
                                returned: Some(Returned {
                                    values,
                                    generation,
                                    types: types.clone(),
                                }),
                                callee: callee.clone(),
                                scheduler: scheduler.clone(),
                            }));
                        }
                    }
                    Poll::Ready(Some(Err(trap))) => return Poll::Ready(Err(trap)),
                    Poll::Ready(None) => return Poll::Ready(Ok(())),
                    Poll::Pending => return Poll::Pending,
                }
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
) -> Result<(u64, Vec<Val>), Error> {
    dropping.resource.resource_drop_concurrent(accessor).await?;
    Ok((number, Vec::new()))
}
