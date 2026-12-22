//! Streams between components written in Squire, over kernel links: one
//! writes them, one changes them on the way, and one reads them.

use squire_link::{Callee, Cleanups, Links};
use squire_sched::{Clock, Handle, Scheduler};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wasmtime::component::{Component, Instance, Linker};
use wasmtime::{Engine, Result, Store};

const SOURCE: &str = r#"package test:source@0.1.0

class Stats { var made: Int, var ended: Int }
let stats = Stats { made: 0, ended: 0 }

resource Guard {}
fn Guard.drop(self) { stats.ended += 1 }

provide Source {
    /// `parts` parts of `size` bytes, which break off at `at`.
    fn read(parts: U32, size: U32, at: U32) -> Stream<Bytes, Str> {
        for i in 0..int(parts) {
            if u32(i) == at {
                Err("broke at {at}")?
            }
            yield bytes(int(size))
        }
    }

    /// Three parts, counted as they are made.
    fn counted() -> Stream<Bytes, Str> {
        let guard = Guard {}
        for _ in 0..3 {
            stats.made += 1
            yield bytes("part")
        }
    }

    /// How many parts `counted` made, and how many of its streams ended.
    fn stats_now() -> Str { "{stats.made} made, {stats.ended} ended" }

    /// How many bytes `s` has.
    fn count(own s: Stream<Bytes, Str>) -> Result<U32, Str> {
        var n = 0
        for await part in s {
            n += part?.len()
        }
        Ok(u32(n))
    }
}
"#;

const MIDDLE: &str = r#"package test:middle@0.1.0

use test:source/Source

provide Middle {
    /// What the source reads, each byte one more.
    fn more(parts: U32, size: U32, at: U32) -> Stream<Bytes, Str> {
        for await part in await Source.read(parts, size, at) {
            match part {
                Ok(b) => {
                    var changed = bytes(b)
                    for i in 0..changed.len() {
                        changed[i] = changed[i] + u8(1)
                    }
                    yield changed
                }
                Err(why) => Err("it {why}")?
            }
        }
    }
}
"#;

const READER: &str = r#"package test:reader@0.1.0

use test:middle/Middle
use test:source/Source

provide Reader {
    /// The sum of the bytes, or why they broke off.
    fn sum(parts: U32, size: U32, at: U32) -> Result<U32, Str> {
        var sum = 0
        for await part in await Middle.more(parts, size, at) {
            for b in part? {
                sum += int(b)
            }
        }
        Ok(u32(sum))
    }

    /// Reads one part, and leaves.
    fn first(parts: U32, size: U32) -> U32 {
        for await part in await Middle.more(parts, size, at: parts) {
            return match part { Ok(b) => u32(b.len()), Err(_) => u32(0) }
        }
        u32(0)
    }

    /// What the source made as this reads one part, and once it left.
    fn ahead() -> Str {
        let before = await one_part()
        // The source hears of it once it has a turn.
        for _ in 0..100 { await yield_now() }
        "{before}; {Source.stats_now()}"
    }

    /// Gives the source a stream of its own to count.
    fn give(parts: U32, at: U32) -> Str {
        str(await Source.count(tens(parts, at)))
    }

    /// Gives back what it reads.
    fn pass(parts: U32, at: U32) -> Str {
        str(await Source.count(await Source.read(parts, size: u32(10), at)))
    }
}

fn one_part() -> Str {
    for await _ in await Source.counted() {
        for _ in 0..100 { await yield_now() }
        return Source.stats_now()
    }
    "none came"
}

fn tens(parts: U32, at: U32) -> Stream<Bytes, Str> {
    for i in 0..int(parts) {
        if u32(i) == at {
            Err("no more")?
        }
        yield bytes("ten bytes.")
    }
}
"#;

struct HostClock(Instant);

impl Clock for HostClock {
    fn now_ns(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }

    fn idle(&self, _until: Option<u64>) {
        std::thread::yield_now();
    }
}

/// The store data of every component here.
struct Data {
    links: Links<Data>,
    _cleanups: Cleanups,
}

type Shared = Arc<Callee<Data>>;

/// Compiles components, each with the WIT of those before it.
struct Build {
    engine: Engine,
    wit: Vec<std::path::PathBuf>,
}

impl Build {
    fn component(&mut self, name: &str, source: &str) -> Component {
        let squire = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit");
        let wit: Vec<&Path> = std::iter::once(&squire).chain(&self.wit).map(|p| &**p).collect();
        let load = || lang::wit::load_wits(&wit).expect("the WIT is right");
        let file = lang::wit::package_file(source, name, load().0).unwrap_or_else(|e| panic!("{name}: {e}"));
        let (resolve, packages) = load();
        let wasm =
            lang::wit::component_in(source, resolve, &packages).unwrap_or_else(|e| panic!("{name}: {e}"));
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{name}.wit", std::process::id()));
        std::fs::write(&path, file.wit.expect("it defines a contract")).unwrap();
        self.wit.push(path);
        Component::new(&self.engine, wasm).unwrap()
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        for path in &self.wit {
            _ = std::fs::remove_file(path);
        }
    }
}

/// An instance of `component`, linked to `providers`, each by its interface.
async fn instance(
    scheduler: &Handle,
    engine: &Engine,
    component: &Component,
    providers: &[(&str, &Shared)],
) -> Result<(Store<Data>, Instance)> {
    let mut linker = Linker::new(engine);
    let cleanups = Cleanups::default();
    let mut links = Links::new(scheduler.clone(), cleanups.clone());
    for (interface, provider) in providers {
        let id = links.add((*provider).clone());
        links.link(&mut linker, component, interface, id, |data: &mut Data| {
            &mut data.links
        })?;
    }
    let mut store = Store::new(
        engine,
        Data {
            links,
            _cleanups: cleanups,
        },
    );
    store.set_epoch_deadline(u64::MAX);
    let instance = linker.instantiate_async(&mut store, component).await?;
    Ok((store, instance))
}

async fn callee(
    scheduler: &Handle,
    engine: &Engine,
    name: &str,
    component: &Component,
    providers: &[(&str, &Shared)],
) -> Result<Shared> {
    let (store, instance) = instance(scheduler, engine, component, providers).await?;
    let links = Some((|data| &mut data.links) as squire_link::GetLinks<Data>);
    Ok(Callee::new(name, store, instance, component, None, links))
}

struct Reader {
    store: Store<Data>,
    instance: Instance,
}

impl Reader {
    async fn call<P, R>(&mut self, name: &str, params: P) -> Result<R>
    where
        P: wasmtime::component::ComponentNamedList + wasmtime::component::Lower + Send + Sync + 'static,
        R: wasmtime::component::ComponentType + wasmtime::component::Lift + Send + Sync + 'static,
    {
        let store = &mut self.store;
        let reader = self
            .instance
            .get_export_index(&mut *store, None, "test:reader/reader@0.1.0")
            .expect("the interface");
        let func = self
            .instance
            .get_export_index(&mut *store, Some(&reader), name)
            .expect("the function");
        let func = self.instance.get_typed_func::<P, (R,)>(&mut *store, func)?;
        Ok(func.call_async(store, params).await?.0)
    }
}

#[test]
fn squire_components_stream_over_links() {
    let engine = Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap();
    let mut build = Build {
        engine: engine.clone(),
        wit: Vec::new(),
    };
    let source = build.component("source", SOURCE);
    let middle = build.component("middle", MIDDLE);
    let reader = build.component("reader", READER);
    let test = async move |scheduler: Handle| -> Result<()> {
        const AT_SOURCE: &str = "test:source/source@0.1.0";
        let source = callee(&scheduler, &engine, "source", &source, &[]).await?;
        let middle = callee(&scheduler, &engine, "middle", &middle, &[(AT_SOURCE, &source)]).await?;
        let providers = [(AT_SOURCE, &source), ("test:middle/middle@0.1.0", &middle)];
        let (store, instance) = instance(&scheduler, &engine, &reader, &providers).await?;
        let mut reader = Reader { store, instance };
        type Sum = std::result::Result<u32, String>;
        const NEVER: u32 = u32::MAX;
        for (parts, size) in [(0, 0), (3, 10), (100, 1), (5, 200_000)] {
            let sum: Sum = reader.call("sum", (parts, size, NEVER)).await?;
            assert_eq!(sum, Ok(parts * size));
        }
        let sum: Sum = reader.call("sum", (3u32, 10u32, 2u32)).await?;
        assert_eq!(sum, Err("it broke at 2".into()));
        // One that leaves early, and then the next call.
        let first: u32 = reader.call("first", (1000u32, 10u32)).await?;
        assert_eq!(first, 10);
        let sum: Sum = reader.call("sum", (1u32, 1u32, NEVER)).await?;
        assert_eq!(sum, Ok(1));
        // Nothing is made before the reader wants it, and one that leaves
        // ends the writer at once.
        let ahead: String = reader.call("ahead", ()).await?;
        assert_eq!(ahead, "1 made, 0 ended; 1 made, 1 ended");
        for (parts, at, given, passed) in [
            (12u32, NEVER, "Ok(120)", "Ok(120)"),
            (12, 4, r#"Err("no more")"#, r#"Err("broke at 4")"#),
        ] {
            let got: String = reader.call("give", (parts, at)).await?;
            assert_eq!(got, given);
            let got: String = reader.call("pass", (parts, at)).await?;
            assert_eq!(got, passed);
        }
        Ok(())
    };
    run(test).unwrap();
}

/// Run `test` in a scheduler, until it is done, or for half a minute: a
/// stream that nobody moves would wait forever.
fn run<F: Future<Output = Result<()>> + Send + 'static>(test: impl FnOnce(Handle) -> F) -> Result<()> {
    let start = Instant::now();
    let mut scheduler = Scheduler::new(Box::leak(Box::new(HostClock(start))));
    let result = Arc::new(Mutex::new(None));
    let (done, test) = (result.clone(), test(scheduler.handle()));
    scheduler
        .handle()
        .spawn(async move { *done.lock().unwrap() = Some(test.await) });
    loop {
        scheduler.step();
        if let Some(result) = result.lock().unwrap().take() {
            return result;
        }
        assert!(start.elapsed().as_secs() < 30, "the test hangs");
    }
}
