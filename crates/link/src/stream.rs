//! Streams over kernel links: `stream<u8>`, and the `future` that says how
//! one ended.
//!
//! A stream belongs to one store, and the two sides of a link have a store
//! each. So a stream that crosses a link is two: its writer's, which the
//! kernel reads, and one of the kernel's own in the reader's store. A
//! [`Relay`] is between them, and holds a part of it at a time:
//!
//! - It takes bytes only once the reader asked for some, and never more than
//!   that, so a writer is never ahead of its reader by more than the part it
//!   is writing. A stream that nobody reads takes no memory for bytes.
//! - When the reader drops its end, the writer's next write says so.
//! - When the writer's instance is gone before the stream ended, the reader
//!   must not take that for the end. The usual shape of a stream that can
//!   fail is `tuple<stream<u8>, future<result<_, string>>>` (as in WASI
//!   0.3): the bytes stop there, and the future says what happened. A
//!   stream that a function returns otherwise fails its reader instead, as a
//!   call does whose function has no error to return. One that a function
//!   takes must not: a caller could fail the component that others use too.
//!   So those are only linked in such a tuple.
//!
//! A stream that a component passes on as it got it does not go through that
//! component: its relay moves. The future beside it does, since Wasmtime
//! has no way to take its relay back (as `try_into` does for streams). So a
//! component that goes before the future was read fails that, though all the
//! bytes may arrive.
//!
//! Bytes only move while Wasmtime runs the event loops of both stores. A
//! caller runs its own. For a callee, the ends of streams in its store are
//! counted ([`Streams`]), and its session (see `serve.rs`) lasts while there
//! are any, though the calls that passed them returned long ago.

use crate::for_each_handle;
use crate::shared::{Loan, Shared, SharedBuffer, SharedBuffers};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::{Any, TypeId};
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use wasmtime::component::{
    Destination, FutureAny, FutureConsumer, FutureProducer, FutureReader, Lift, Lower, Source, StreamAny,
    StreamConsumer, StreamProducer, StreamReader, StreamResult, Val,
};
use wasmtime::{AsContextMut, Result, StoreContextMut, bail, format_err};

/// The most streams and futures a caller may have open through its links at
/// a time.
pub const MAX_STREAMS: usize = 1024;

/// The most bytes a relay takes at a time.
const MAX_PART: usize = 64 << 10;

/// The most bytes a relay takes of the message that a stream ended with: the
/// rest is cut off.
const MAX_MESSAGE: usize = 16 << 10;

/// The ends of streams (and futures) that are open in one store: those that
/// its links hold there for the other side.
#[derive(Clone, Default)]
pub(crate) struct Streams(Arc<spin::Mutex<Ends>>);

#[derive(Default)]
struct Ends {
    last: u64,
    /// By number; with the relay, if it is the writer that is in this store.
    open: BTreeMap<u64, Option<Weak<dyn Relayed>>>,
    /// How many of them count for [`MAX_STREAMS`].
    counted: usize,
    /// Wakes whoever waits for the last to close.
    waker: Option<Waker>,
    /// Has the store's event loop run while there are any.
    run: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// An end of a stream that is open in a store, until dropped.
struct End {
    streams: Streams,
    number: u64,
    counted: bool,
}

impl Drop for End {
    fn drop(&mut self) {
        let mut ends = self.streams.0.lock();
        let relay = ends.open.remove(&self.number);
        ends.counted -= usize::from(self.counted);
        let waker = ends.open.is_empty().then(|| ends.waker.take()).flatten();
        drop(ends);
        drop(relay);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Which side of a link a store is on, for a call that passes streams.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    /// Its streams count for [`MAX_STREAMS`].
    Caller,
    Callee,
}

impl Streams {
    fn open(&self, side: Side, writer: Option<Weak<dyn Relayed>>) -> Result<End> {
        let counted = side == Side::Caller;
        let mut ends = self.0.lock();
        if counted && ends.counted >= MAX_STREAMS {
            bail!("too many streams open at once (at most {MAX_STREAMS})");
        }
        ends.last += 1;
        let number = ends.last;
        ends.open.insert(number, writer);
        ends.counted += usize::from(counted);
        let run = ends.run.clone();
        drop(ends);
        if let Some(run) = run {
            run();
        }
        Ok(End {
            streams: self.clone(),
            number,
            counted,
        })
    }

    /// Have `run` called when a stream opens (and now, if one is): it has to
    /// see to it that the store's event loop runs until all are closed.
    pub(crate) fn on_open(&self, run: Arc<dyn Fn() + Send + Sync>) {
        let mut ends = self.0.lock();
        ends.run = Some(run.clone());
        let any = !ends.open.is_empty();
        drop(ends);
        if any {
            run();
        }
    }

    pub(crate) fn any_open(&self) -> bool {
        !self.0.lock().open.is_empty()
    }

    /// Whether any is open; if so, `waker` is woken when none is left.
    pub(crate) fn wait(&self, waker: &Waker) -> bool {
        let mut ends = self.0.lock();
        let any = !ends.open.is_empty();
        ends.waker = any.then(|| waker.clone());
        any
    }

    /// The store is about to go, as `message` says: so do the streams that
    /// are written there, in the middle.
    pub(crate) fn fail(&self, message: &str) {
        let ends = self.0.lock();
        let relays: Vec<_> = ends.open.values().flatten().filter_map(Weak::upgrade).collect();
        drop(ends);
        for relay in relays {
            relay.fail(message);
        }
    }
}

/// Between a writer in one store and a reader in another.
pub(crate) struct Relay<T>(spin::Mutex<State<T>>);

/// `T` is what is on its way: [`Bytes`], or a future's value.
pub(crate) struct State<T> {
    item: T,
    /// The writer dropped its end, or is gone.
    writer_gone: bool,
    /// Why the writer is gone, if that was not its choice.
    failed: Option<String>,
    reader_gone: bool,
    /// Wakes the reader, if it waits.
    reader: Option<Waker>,
    /// Wakes the writer, if it waits.
    writer: Option<Waker>,
}

/// A part of a stream on its way.
#[derive(Default)]
pub(crate) struct Bytes {
    part: Vec<u8>,
    /// How many the reader waits for.
    wanted: usize,
}

/// A future's value on its way.
pub(crate) struct Value<T> {
    value: Option<T>,
    /// Whether the reader waits for it. It stays with the writer until then,
    /// so that it counts for [`MAX_STREAMS`].
    wanted: bool,
}

impl<T> Default for Value<T> {
    fn default() -> Self {
        Value {
            value: None,
            wanted: false,
        }
    }
}

/// A [`Relay`] of anything.
trait Relayed: Send + Sync {
    fn fail(&self, message: &str);
}

impl<T: Default> Relay<T> {
    fn new() -> Arc<Self> {
        Arc::new(Relay(spin::Mutex::new(State {
            item: T::default(),
            writer_gone: false,
            failed: None,
            reader_gone: false,
            reader: None,
            writer: None,
        })))
    }
}

impl<T> Relay<T> {
    /// Change its state, then wake the side that `wake` picks.
    fn change(&self, change: impl FnOnce(&mut State<T>), wake: fn(&mut State<T>) -> &mut Option<Waker>) {
        let mut state = self.0.lock();
        change(&mut state);
        let waker = wake(&mut state).take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T: Send> Relayed for Relay<T> {
    fn fail(&self, message: &str) {
        self.change(
            |state| {
                if !state.writer_gone {
                    state.writer_gone = true;
                    state.failed = Some(message.into());
                }
            },
            |state| &mut state.reader,
        );
    }
}

/// The kernel's end in the writer's store.
struct FromWriter<T> {
    relay: Arc<Relay<T>>,
    _end: End,
}

impl<T> Drop for FromWriter<T> {
    fn drop(&mut self) {
        self.relay
            .change(|state| state.writer_gone = true, |state| &mut state.reader);
    }
}

/// The right to read from a relay, wherever it is.
pub(crate) struct Reading<T>(Arc<Relay<T>>);

impl<T> Drop for Reading<T> {
    fn drop(&mut self) {
        self.0
            .change(|state| state.reader_gone = true, |state| &mut state.writer);
    }
}

/// The kernel's end in the reader's store.
struct ToReader<T> {
    reading: Reading<T>,
    /// Whether a future comes with it, which says how it ended.
    has_future: bool,
    _end: End,
}

impl<D: 'static> StreamConsumer<D> for FromWriter<Bytes> {
    type Item = u8;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        source: Source<'_, u8>,
        finish: bool,
    ) -> Poll<Result<StreamResult>> {
        let mut state = self.relay.0.lock();
        if state.reader_gone {
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        if state.item.wanted == 0 || !state.item.part.is_empty() {
            if finish {
                return Poll::Ready(Ok(StreamResult::Cancelled));
            }
            state.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let mut source = source.as_direct(store);
        let bytes = source.remaining()?;
        let count = bytes.len().min(state.item.wanted);
        // (None if the writer only asks whether the reader is ready.)
        if count > 0 {
            state.item.part = bytes[..count].to_vec();
            state.item.wanted = 0;
            source.mark_read(count);
        }
        let waker = (count > 0).then(|| state.reader.take()).flatten();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

impl<D: 'static> StreamProducer<D> for ToReader<Bytes> {
    type Item = u8;
    type Buffer = Option<u8>;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        destination: Destination<'a, u8, Option<u8>>,
        finish: bool,
    ) -> Poll<Result<StreamResult>> {
        let mut state = self.reading.0.0.lock();
        // (None: the reader is the kernel, which takes any.)
        let room = destination.remaining(&mut store)?.unwrap_or(MAX_PART);
        if !state.item.part.is_empty() {
            // It may have cancelled the read that asked for these, and ask
            // for fewer now.
            let count = state.item.part.len().min(room);
            let mut destination = destination.as_direct(store, count);
            destination.remaining()?[..count].copy_from_slice(&state.item.part[..count]);
            destination.mark_written(count);
            if count == state.item.part.len() {
                state.item.part = Vec::new();
            } else {
                state.item.part.drain(..count);
            }
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        if state.writer_gone {
            return Poll::Ready(match &state.failed {
                Some(message) if !self.has_future => Err(format_err!("a stream stopped: {message}")),
                _ => Ok(StreamResult::Dropped),
            });
        }
        if finish {
            state.item.wanted = 0;
            return Poll::Ready(Ok(StreamResult::Cancelled));
        }
        if room == 0 {
            // It asks whether there is something to read, which its next
            // read finds out.
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        state.item.wanted = room.min(MAX_PART);
        state.reader = Some(cx.waker().clone());
        let waker = state.writer.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        Poll::Pending
    }

    /// Hands out the [`Reading`], for a stream that is passed on.
    fn try_into(
        me: Pin<Box<Self>>,
        buffer: Option<u8>,
        ty: TypeId,
    ) -> Result<Box<dyn Any>, (Pin<Box<Self>>, Option<u8>)> {
        if ty != TypeId::of::<Reading<Bytes>>() || buffer.is_some() {
            return Err((me, buffer));
        }
        Ok(Box::new(Pin::into_inner(me).reading))
    }
}

/// The value of a future that says how a stream ended.
trait Ending: Lift + Lower + Send + Sync + 'static {
    /// The writer is gone without one.
    fn failed(message: &str) -> Self;

    /// The value, with no message longer than [`MAX_MESSAGE`].
    fn cut(self) -> Self;
}

impl Ending for Result<(), String> {
    fn failed(message: &str) -> Self {
        Err(message.into())
    }

    fn cut(self) -> Self {
        self.map_err(|mut message| {
            if message.len() > MAX_MESSAGE {
                message.truncate(message.floor_char_boundary(MAX_MESSAGE));
                message.shrink_to_fit();
            }
            message
        })
    }
}

impl Ending for Result<(), ()> {
    fn failed(_: &str) -> Self {
        Err(())
    }

    fn cut(self) -> Self {
        self
    }
}

impl<D: 'static, T: Ending> FutureConsumer<D> for FromWriter<Value<T>> {
    type Item = T;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        mut source: Source<'_, T>,
        finish: bool,
    ) -> Poll<Result<()>> {
        let mut state = self.relay.0.lock();
        // (With the reader gone, it is taken for nobody.)
        if !state.item.wanted && !state.reader_gone {
            if finish {
                return Poll::Ready(Ok(()));
            }
            state.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        drop(state);
        let mut value = None;
        source.read(store, &mut value)?;
        self.relay.change(
            |state| state.item.value = value.map(T::cut),
            |state| &mut state.reader,
        );
        Poll::Ready(Ok(()))
    }
}

impl<D: 'static, T: Ending> FutureProducer<D> for ToReader<Value<T>> {
    type Item = T;

    fn poll_produce(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        _: StoreContextMut<D>,
        finish: bool,
    ) -> Poll<Result<Option<T>>> {
        let mut state = self.reading.0.0.lock();
        if let Some(value) = state.item.value.take() {
            return Poll::Ready(Ok(Some(value)));
        }
        if state.writer_gone {
            let message = state.failed.as_deref().unwrap_or("the writer is gone");
            return Poll::Ready(Ok(Some(T::failed(message))));
        }
        if finish {
            state.item.wanted = false;
            return Poll::Ready(Ok(None));
        }
        state.item.wanted = true;
        state.reader = Some(cx.waker().clone());
        let waker = state.writer.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        Poll::Pending
    }
}

/// A stream, a future or a shared buffer (see `shared.rs`) on its way from one
/// store to another. A stream's writer finds its reader gone if it is dropped.
pub(crate) enum Passing {
    Buffer(Shared),
    Bytes(Reading<Bytes>),
    Ending(Reading<Value<Result<(), String>>>),
    EmptyEnding(Reading<Value<Result<(), ()>>>),
}

/// Take the streams, futures and shared buffers in `values`, in order, out of
/// the `store` that passes them, on the `side` of the link that it is. What is left of them in
/// `values` means nothing, until [`give`] replaces it.
pub(crate) fn take_out<T: 'static>(
    mut store: StoreContextMut<'_, T>,
    values: &mut [Val],
    streams: &Streams,
    buffers: &SharedBuffers,
    side: Side,
) -> Result<Vec<Passing>> {
    let mut passing = Vec::new();
    let mut result = Ok(());
    // After an error, the rest is closed.
    for_each_handle(values, &mut |value, _| {
        match value {
            Val::Stream(stream) if result.is_ok() => match take_stream(&mut store, stream, streams, side) {
                Ok(stream) => passing.push(stream),
                Err(e) => {
                    let _ = stream.close(&mut store);
                    result = Err(e);
                }
            },
            Val::Future(future) if result.is_ok() => match take_future(&mut store, future, streams, side) {
                Ok(future) => passing.push(future),
                Err(e) => {
                    let _ = future.close(&mut store);
                    result = Err(e);
                }
            },
            Val::Resource(resource) if SharedBuffer::is(resource) => {
                match buffers.take_out(&mut store, *resource) {
                    Ok(buffer) => passing.push(Passing::Buffer(buffer)),
                    Err(e) => result = Err(e),
                }
            }
            Val::Stream(stream) => {
                let _ = stream.close(&mut store);
            }
            Val::Future(future) => {
                let _ = future.close(&mut store);
            }
            _ => {}
        }
        Ok(())
    })?;
    result.map(|()| passing)
}

fn take_stream<T: 'static>(
    store: &mut StoreContextMut<'_, T>,
    stream: &StreamAny,
    streams: &Streams,
    side: Side,
) -> Result<Passing> {
    let Ok(reader) = stream.clone().try_into_stream_reader::<u8>() else {
        bail!("kernel links pass no streams but stream<u8> yet");
    };
    let reader = match reader.try_into::<Reading<Bytes>>(&mut *store) {
        Ok(reading) => return Ok(Passing::Bytes(reading)),
        Err(reader) => reader,
    };
    let (reading, from) = connect(streams, side)?;
    reader.pipe(store, from)?;
    Ok(Passing::Bytes(reading))
}

fn take_future<T: 'static>(
    store: &mut StoreContextMut<'_, T>,
    future: &FutureAny,
    streams: &Streams,
    side: Side,
) -> Result<Passing> {
    if let Ok(reader) = future.clone().try_into_future_reader::<Result<(), String>>() {
        let (reading, from) = connect(streams, side)?;
        reader.pipe(store, from)?;
        return Ok(Passing::Ending(reading));
    }
    let Ok(reader) = future.clone().try_into_future_reader::<Result<(), ()>>() else {
        bail!("kernel links pass no futures but future<result<_, string>> and future<result> yet");
    };
    let (reading, from) = connect(streams, side)?;
    reader.pipe(store, from)?;
    Ok(Passing::EmptyEnding(reading))
}

/// A relay with its writer in the store of `streams`.
fn connect<T: Default + Send + 'static>(
    streams: &Streams,
    side: Side,
) -> Result<(Reading<T>, FromWriter<T>)> {
    let relay = Relay::new();
    let weak: Weak<dyn Relayed> = Arc::<Relay<T>>::downgrade(&relay);
    let end = streams.open(side, Some(weak))?;
    let from = FromWriter {
        relay: relay.clone(),
        _end: end,
    };
    Ok((Reading(relay), from))
}

/// Give what is `passing` to the `store` it goes to, on the `side` of the link
/// that it is, as the streams, futures and shared buffers in `values`. The
/// buffers that are only lent are for as long as the caller keeps the loans.
pub(crate) fn give<T: 'static>(
    mut store: StoreContextMut<'_, T>,
    values: &mut [Val],
    passing: Vec<Passing>,
    streams: &Streams,
    buffers: &SharedBuffers,
    side: Side,
) -> Result<Vec<Loan>> {
    let mut passing = passing.into_iter();
    let mut given: Vec<Val> = Vec::new();
    let mut loans = Vec::new();
    let result = for_each_handle(values, &mut |value, has_future| {
        let is_passed = match value {
            Val::Resource(resource) => SharedBuffer::is(resource),
            _ => matches!(value, Val::Stream(_) | Val::Future(_)),
        };
        if !is_passed {
            return Ok(());
        }
        *value = match passing.next().expect("one for each") {
            Passing::Buffer(buffer) => {
                let (handle, loan) = buffers.give(&mut store, buffer)?;
                loans.extend(loan);
                Val::Resource(handle)
            }
            passing => give_one(&mut store, passing, has_future, streams, side)?,
        };
        given.push(value.clone());
        Ok(())
    });
    if result.is_err() {
        for value in &mut given {
            let _ = match value {
                Val::Stream(stream) => stream.close(&mut store),
                Val::Future(future) => future.close(&mut store),
                // (Not a loan, which ends by itself.)
                Val::Resource(resource) if resource.owned() => {
                    buffers.take_out(&mut store, *resource).map(drop)
                }
                _ => Ok(()),
            };
        }
    }
    result.map(|()| loans)
}

fn give_one<T: 'static>(
    store: &mut StoreContextMut<'_, T>,
    passing: Passing,
    has_future: bool,
    streams: &Streams,
    side: Side,
) -> Result<Val> {
    let end = streams.open(side, None)?;
    match passing {
        Passing::Bytes(reading) => {
            let reader = StreamReader::new(
                store.as_context_mut(),
                ToReader {
                    reading,
                    has_future,
                    _end: end,
                },
            )?;
            Ok(Val::Stream(StreamAny::try_from_stream_reader(store, reader)?))
        }
        Passing::Ending(reading) => give_future(store, reading, end),
        Passing::Buffer(_) => unreachable!("not a stream"),
        Passing::EmptyEnding(reading) => give_future(store, reading, end),
    }
}

fn give_future<T: 'static, E: Ending>(
    store: &mut StoreContextMut<'_, T>,
    reading: Reading<Value<E>>,
    end: End,
) -> Result<Val> {
    let reader = FutureReader::new(
        store.as_context_mut(),
        ToReader {
            reading,
            has_future: false,
            _end: end,
        },
    )?;
    Ok(Val::Future(FutureAny::try_from_future_reader(store, reader)?))
}
