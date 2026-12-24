//! Streams that cross a compiled component's boundary, `lang/worlds/
//! streams.sq`, with the test as its host: that reads what the component
//! gives, and gives it streams of its own.

use super::tests::{Wakers, engine, ready_with, world_dir, world_wit};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use wasmtime::component::{
    Accessor, Component, Destination, FutureAny, FutureReader, Linker, Source, StreamAny, StreamConsumer,
    StreamProducer, StreamReader, StreamResult, Val,
};
use wasmtime::{AsContextMut, Result, Store, StoreContextMut};

type Lines = Arc<Mutex<Vec<String>>>;
type End = Result<(), String>;

/// Bytes that come `part` at a time, not all at once.
struct Parts {
    left: Vec<u8>,
    part: usize,
    waited: bool,
}

impl<D> StreamProducer<D> for Parts {
    type Item = u8;
    type Buffer = Option<u8>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        destination: Destination<'a, u8, Option<u8>>,
        _: bool,
    ) -> Poll<Result<StreamResult>> {
        if self.left.is_empty() {
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        if !std::mem::replace(&mut self.waited, true) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.waited = false;
        let room = destination.remaining(&mut store)?.unwrap_or(usize::MAX);
        let count = self.left.len().min(self.part).min(room);
        let mut destination = destination.as_direct(store, count);
        destination.remaining()?[..count].copy_from_slice(&self.left[..count]);
        destination.mark_written(count);
        self.left.drain(..count);
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

/// A stream of `bytes`, `part` at a time, that ends with `end`: as the
/// component model passes it.
fn give(mut store: impl AsContextMut<Data = Lines>, bytes: Vec<u8>, part: usize, end: End) -> Result<Val> {
    let parts = Parts {
        left: bytes,
        part,
        waited: false,
    };
    let stream = StreamReader::new(&mut store, parts)?;
    let future = FutureReader::new(&mut store, async move { wasmtime::error::Ok(end) })?;
    Ok(Val::Tuple(vec![
        Val::Stream(stream.try_into_stream_any(&mut store)?),
        Val::Future(future.try_into_future_any(&mut store)?),
    ]))
}

/// Reads up to `most` bytes, `part` at a time, and then leaves.
struct Taking {
    got: Arc<Mutex<(Vec<u8>, bool)>>,
    part: usize,
    most: usize,
}

impl Drop for Taking {
    fn drop(&mut self) {
        self.got.lock().unwrap().1 = true;
    }
}

impl<D: 'static> StreamConsumer<D> for Taking {
    type Item = u8;

    fn poll_consume(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        store: StoreContextMut<D>,
        source: Source<'_, u8>,
        _: bool,
    ) -> Poll<Result<StreamResult>> {
        let mut got = self.got.lock().unwrap();
        let mut source = source.as_direct(store);
        let bytes = source.remaining()?;
        let count = bytes.len().min(self.part).min(self.most - got.0.len());
        got.0.extend(&bytes[..count]);
        source.mark_read(count);
        Poll::Ready(Ok(match got.0.len() == self.most {
            true => StreamResult::Dropped,
            false => StreamResult::Completed,
        }))
    }
}

/// Waits until `done` gives something.
async fn until<T>(mut done: impl FnMut() -> Option<T>) -> T {
    std::future::poll_fn(|cx| match done() {
        Some(value) => Poll::Ready(value),
        None => {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// Read the stream `val`, up to `most` bytes, `part` at a time: those, and
/// how it ended, if it did.
async fn take<E>(accessor: &Accessor<Lines>, val: &Val, part: usize, most: usize) -> (Vec<u8>, Option<E>)
where
    E: wasmtime::component::Lift + wasmtime::component::ComponentType + Send + Sync + 'static,
{
    let Val::Tuple(ends) = val else {
        panic!("a tuple, not {val:?}")
    };
    let [Val::Stream(stream), Val::Future(future)] = &ends[..] else {
        panic!("a stream and a future, not {ends:?}")
    };
    let (stream, future): (StreamAny, FutureAny) = (stream.clone(), future.clone());
    let got = Arc::new(Mutex::new((Vec::new(), false)));
    let taking = Taking {
        got: got.clone(),
        part,
        most,
    };
    accessor
        .with(|mut access| {
            let stream = stream.try_into_stream_reader::<u8>()?;
            stream.pipe(access.as_context_mut(), taking)
        })
        .expect("it is a stream<u8>");
    until(|| got.lock().unwrap().1.then_some(())).await;
    let bytes = std::mem::take(&mut got.lock().unwrap().0);
    if bytes.len() == most {
        accessor
            .with(|mut access| future.clone().close(access.as_context_mut()))
            .expect("it closes");
        return (bytes, None);
    }
    let end = Arc::new(Mutex::new(None));
    struct Ending<E>(Arc<Mutex<Option<E>>>);
    impl<D: 'static, E: wasmtime::component::Lift + Send + 'static> wasmtime::component::FutureConsumer<D>
        for Ending<E>
    {
        type Item = E;
        fn poll_consume(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            store: StoreContextMut<D>,
            mut source: Source<'_, E>,
            _: bool,
        ) -> Poll<Result<()>> {
            source.read(store, &mut *self.0.lock().unwrap())?;
            Poll::Ready(Ok(()))
        }
    }
    accessor
        .with(|mut access| {
            let future = future.try_into_future_reader::<E>()?;
            future.pipe(access.as_context_mut(), Ending(end.clone()))
        })
        .expect("it ends with an error of that type");
    let end = until(|| end.lock().unwrap().take()).await;
    (bytes, Some(end))
}

/// Run `test` with an instance of streams.sq: it calls the functions it
/// exports. Gives what the component printed.
fn with_flow(
    test: impl AsyncFnOnce(&Accessor<Lines>, &dyn Fn(&str) -> wasmtime::component::Func),
) -> Vec<String> {
    let source = std::fs::read_to_string(world_dir().join("streams.sq")).unwrap();
    let (resolve, packages) = world_wit();
    let wasm =
        crate::wit::component_in(source, resolve, &packages).unwrap_or_else(|e| panic!("it compiles: {e}"));
    let engine = engine();
    let component = Component::new(&engine, &wasm).expect("the component compiles");
    let mut linker = Linker::<Lines>::new(&engine);
    linker
        .instance("squire:console/console@0.1.0")
        .unwrap()
        .func_new("print", |store, _, params, _| {
            let Val::String(line) = &params[0] else {
                panic!("a string")
            };
            store.data().lock().unwrap().push(line.clone());
            Ok(())
        })
        .unwrap();
    let mut source = linker.instance("test:flow/source@0.1.0").unwrap();
    source
        .func_new_concurrent("open", |accessor, _, params, results| {
            Box::pin(async move {
                let (Val::U32(n), Val::Bool(fails)) = (&params[0], &params[1]) else {
                    panic!("open: {params:?}")
                };
                let bytes = (0..*n).map(|i| (i % 10) as u8).collect();
                let end = if *fails { Err("it broke".into()) } else { Ok(()) };
                results[0] = accessor.with(|mut access| give(access.as_context_mut(), bytes, 1000, end))?;
                Ok(())
            })
        })
        .unwrap();
    source
        .func_new_concurrent("take", |accessor, _, params, results| {
            Box::pin(async move {
                let (bytes, end) = take::<End>(accessor, &params[0], 4, usize::MAX).await;
                results[0] = Val::Result(match end.expect("it ended") {
                    Ok(()) => Ok(Some(Box::new(Val::U32(bytes.len() as u32)))),
                    Err(e) => Err(Some(Box::new(Val::String(e)))),
                });
                Ok(())
            })
        })
        .unwrap();
    source
        .func_new_concurrent("keep", |accessor, _, params, _| {
            let stream = params[0].clone();
            Box::pin(async move {
                accessor.spawn(async move |accessor: &Accessor<Lines>| {
                    later(accessor, stream).await;
                    Ok(())
                })?;
                Ok(())
            })
        })
        .unwrap();
    let lines = Lines::default();
    let mut store = Store::new(&engine, lines.clone());
    let wakers = Wakers::default();
    ready_with(&wakers, async {
        let instance = linker
            .instantiate_async(&mut store, &component)
            .await
            .expect("it instantiates");
        let mut funcs = std::collections::HashMap::new();
        for (interface, names) in [
            (
                "test:streams/flow@0.1.0",
                &[
                    "parts",
                    "halves",
                    "total",
                    "first",
                    "more",
                    "both",
                    "leave",
                    "send",
                    "stop-reading",
                ][..],
            ),
            ("test:flow/answers@0.1.0", &["reply", "ask"]),
        ] {
            let interface = instance
                .get_export_index(&mut store, None, interface)
                .expect("the interface");
            for name in names {
                let index = instance
                    .get_export_index(&mut store, Some(&interface), name)
                    .unwrap_or_else(|| panic!("it exports {name}"));
                funcs.insert(*name, instance.get_func(&mut store, index).expect("a function"));
            }
        }
        store
            .run_concurrent(async |accessor| test(accessor, &|name| funcs[name]).await)
            .await
            .expect("no trap");
    });
    drop(store);
    std::mem::take(&mut lines.lock().unwrap())
}

/// Read the stream `val`, a while after the call that gave it returned.
async fn later(accessor: &Accessor<Lines>, val: Val) {
    let mut waited = 0;
    until(|| {
        waited += 1;
        (waited > 100).then_some(())
    })
    .await;
    let (bytes, end) = take::<End>(accessor, &val, 100, usize::MAX).await;
    let line = format!("kept {}, {end:?}", String::from_utf8_lossy(&bytes));
    accessor.with(|mut access| access.get().lock().unwrap().push(line));
}

async fn call(accessor: &Accessor<Lines>, func: wasmtime::component::Func, params: &[Val]) -> Val {
    let mut results = [Val::Bool(false)];
    func.call_concurrent(accessor, params, &mut results)
        .await
        .expect("no trap");
    let [result] = results;
    result
}

#[test]
fn a_component_writes_streams() {
    let lines = with_flow(async |accessor, func| {
        for part in [1, 7, 1000] {
            let stream = call(accessor, func("parts"), &[Val::U32(3), Val::U32(10)]).await;
            let (bytes, end) = take::<End>(accessor, &stream, part, usize::MAX).await;
            assert_eq!((bytes, end), (vec![0; 30], Some(Ok(()))));
        }
        // More than goes at a time.
        let stream = call(accessor, func("parts"), &[Val::U32(2), Val::U32(200_000)]).await;
        let (bytes, end) = take::<End>(accessor, &stream, 90_000, usize::MAX).await;
        assert_eq!((bytes.len(), end), (400_000, Some(Ok(()))));
        // The reader leaves.
        let stream = call(accessor, func("parts"), &[Val::U32(9), Val::U32(10)]).await;
        let (bytes, _) = take::<End>(accessor, &stream, 5, 15).await;
        assert_eq!(bytes.len(), 15);
        // The component goes on, and works.
        let stream = call(accessor, func("parts"), &[Val::U32(0), Val::U32(0)]).await;
        assert_eq!(
            take::<End>(accessor, &stream, 5, usize::MAX).await,
            (Vec::new(), Some(Ok(())))
        );
    });
    let whole = ["part 0", "part 1", "part 2", "parts is done"];
    let mut expected = whole.repeat(3);
    expected.extend(["part 0", "part 1", "parts is done"]);
    expected.extend(["part 0", "part 1", "parts is done", "parts is done"]);
    assert_eq!(lines, expected);
}

#[test]
fn a_component_streams_what_it_was_passed() {
    with_flow(async |accessor, func| {
        let bytes = Val::List(b"hello".iter().map(|b| Val::U8(*b)).collect());
        let stream = call(accessor, func("halves"), &[bytes]).await;
        let (bytes, end) = take::<End>(accessor, &stream, 9, usize::MAX).await;
        assert_eq!((&bytes[..], end), (&b"hello"[..], Some(Ok(()))));
    });
}

#[test]
fn a_component_writes_a_stream_that_fails_in_a_record() {
    use wasmtime::component::{ComponentType, Lift};
    #[derive(ComponentType, Lift, Debug, PartialEq, Clone)]
    #[component(variant)]
    enum Broke {
        #[component(name = "empty")]
        Empty,
        #[component(name = "at")]
        At(u32),
    }
    with_flow(async |accessor, func| {
        for (at, bytes, broke) in [(0, "", Broke::Empty), (5, "hello", Broke::At(5))] {
            let answer = call(accessor, func("reply"), &[Val::U32(at)]).await;
            let Val::Record(fields) = &answer else {
                panic!("a record, not {answer:?}")
            };
            assert_eq!(fields[0].1, Val::U32(200));
            let read = take::<Result<(), Broke>>(accessor, &fields[1].1, 2, usize::MAX).await;
            assert_eq!(read, (bytes.into(), Some(Err(broke.clone()))));
            // In a result.
            let answer = call(accessor, func("ask"), &[Val::U32(at)]).await;
            let Val::Result(Ok(Some(answer))) = &answer else {
                panic!("an answer, not {answer:?}")
            };
            let Val::Record(fields) = &**answer else {
                panic!("a record, not {answer:?}")
            };
            let read = take::<Result<(), Broke>>(accessor, &fields[1].1, 9, usize::MAX).await;
            assert_eq!(read, (bytes.into(), Some(Err(broke))));
        }
        assert_eq!(
            call(accessor, func("ask"), &[Val::U32(6)]).await,
            Val::Result(Err(Some(Box::new(Val::String("no answer".into())))))
        );
    });
}

#[test]
fn a_component_reads_streams() {
    with_flow(async |accessor, func| {
        let given = |bytes: usize, part, end| {
            accessor
                .with(|mut access| give(access.as_context_mut(), vec![1; bytes], part, end))
                .expect("a stream")
        };
        let ok = |n| Val::Result(Ok(Some(Box::new(Val::U32(n)))));
        for (bytes, part) in [(0, 1), (30, 7), (300_000, 100_000)] {
            let total = call(accessor, func("total"), &[given(bytes, part, Ok(()))]).await;
            assert_eq!(total, ok(bytes as u32));
        }
        let total = call(accessor, func("total"), &[given(30, 7, Err("no more".into()))]).await;
        assert_eq!(
            total,
            Val::Result(Err(Some(Box::new(Val::String("no more".into())))))
        );
        assert_eq!(
            call(accessor, func("first"), &[given(30, 7, Ok(()))]).await,
            Val::U32(7)
        );
    });
}

#[test]
fn a_component_reads_a_stream_as_it_writes_another() {
    let lines = with_flow(async |accessor, func| {
        let given = accessor
            .with(|mut access| give(access.as_context_mut(), vec![1; 100], 30, Err("late".into())))
            .expect("a stream");
        let more = call(accessor, func("more"), &[given]).await;
        assert_eq!(
            take::<End>(accessor, &more, 8, usize::MAX).await,
            (vec![2; 100], Some(Err("late".into())))
        );
        assert_eq!(
            call(accessor, func("both"), &[Val::U32(5000)]).await,
            Val::String("Ok(5000), Err(\"it broke\"), Ok(21)".into())
        );
    });
    let parts = ["wrote 0", "wrote 1", "wrote 2", "more is done"];
    assert_eq!(lines, [&["more is done"][..], &parts].concat());
}

#[test]
fn a_call_goes_on_until_its_streams_are_written() {
    let lines = with_flow(async |accessor, func| {
        assert_eq!(call(accessor, func("leave"), &[]).await, Val::U32(7));
        let lines = accessor.with(|mut access| access.get().clone());
        until(|| {
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.starts_with("kept"))
                .then_some(())
        })
        .await;
    });
    assert_eq!(
        lines.last().unwrap(),
        "kept part 0;part 1;part 2;part 3;, Some(Ok(()))"
    );
    let place = |line: &str| lines.iter().position(|l| l == line).expect("it printed that");
    assert!(place("leaving") < place("wrote 3"), "{lines:?}");
}

/// A pipe's Stream goes to the host as the component sends its parts, and says
/// so if the sender stops.
#[test]
fn a_pipe_goes_to_the_host() {
    with_flow(async |accessor, func| {
        for (n, stops, said) in [
            (0, false, "Ok(0)"),
            (3, false, "Ok(21)"),
            (0, true, "Err(\"it stopped\")"),
            (3, true, "Err(\"it stopped\")"),
        ] {
            let got = call(accessor, func("send"), &[Val::U32(n), Val::Bool(stops)]).await;
            assert_eq!(got, Val::String(said.into()));
        }
    });
}

/// Work that is stopped as it reads from the host leaves the stream, at
/// whatever point.
#[test]
fn work_that_reads_from_the_host_stops() {
    let turns = 0..12;
    let lines = with_flow(async |accessor, func| {
        for turns in turns.clone() {
            let got = call(accessor, func("stop-reading"), &[Val::U32(turns)]).await;
            assert_eq!(got, Val::String("false, Ok(5000)".into()));
        }
    });
    // What never ran has no guard.
    let stopped = vec!["total is done"; turns.len() - 1];
    assert_eq!(lines, stopped);
}

#[test]
fn a_stream_in_a_contract_becomes_wit() {
    let source = std::fs::read_to_string(world_dir().join("streams.sq")).unwrap();
    let (resolve, _) = world_wit();
    let wit = crate::wit::package_file(&source, "streams.sq", resolve)
        .unwrap()
        .wit
        .unwrap();
    for line in [
        "  parts: async func(n: u32, size: u32) -> tuple<stream<u8>, future<result<_, string>>>;",
        "  total: async func(s: tuple<stream<u8>, future<result<_, string>>>) -> result<u32, string>;",
    ] {
        assert!(wit.lines().any(|l| l == line), "{line}\n{wit}");
    }
}

/// What a contract cannot pass, and why.
#[test]
fn some_streams_cannot_cross() {
    let refused = |contract: &str| {
        let (resolve, packages) = world_wit();
        let source =
            format!("package test:pkg@0.1.0\ninterface P {{\n{contract}\n}}\nprovide Q {{ fn q() {{ }} }}\n");
        match crate::wit::package_file(&source, "p.sq", resolve.clone()) {
            Err(e) => e,
            Ok(_) => match crate::wit::component_in(source, resolve, &packages) {
                Err(e) => e,
                Ok(_) => panic!("{contract} was taken"),
            },
        }
    };
    for (contract, why) in [
        (
            "fn f(s: Stream<Bytes, Str>)",
            "s is or holds a Stream, which a call gives away: mark it own",
        ),
        (
            "fn f() -> Stream<Int, Str>",
            "only a Stream of Bytes can cross a component boundary yet",
        ),
        (
            "fn f() -> Stream<Bytes, U32>",
            "a Stream that crosses a component boundary can end only with a Str error, or Nil, yet",
        ),
    ] {
        let error = refused(contract);
        assert!(error.contains(why), "{contract}: {error}");
    }
}
