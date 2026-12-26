//! Kernel links between components written in Squire: streams that one
//! writes, one changes on the way, and one reads; and several components that
//! provide one interface to another.

use squire_link::{Callee, Cleanups, Links};
use squire_sched::{Clock, Handle, Scheduler};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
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
        for await part? in s {
            n += part.len()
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
        for await part? in await Middle.more(parts, size, at) {
            for b in part {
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

const FILES: &str = r#"package test:files@0.1.0

interface Folders {
    record Entry { name: Str, size: U32 }

    resource Folder
    fn Folder.entries(self) -> List<Entry>
    fn Folder.read(self, name: Str) -> Stream<Bytes, Str>
    /// Move everything in `other` here.
    fn Folder.take(self, own other: Folder) -> Result<U32, Str>
}

interface Volumes {
    enum VolumeState { Ready, Locked { why: Str } }

    fn open(path: Str) -> Result<Folder, Str>
    fn state(all: Bool = false) -> VolumeState
    fn largest() -> Option<Entry>
    async fn wait(turns: U32) -> U32
}

interface Places {
    fn open(id: Str, path: Str) -> Result<Folder, Str>
    /// A folder of each file system.
    fn open_all(path: Str) -> Result<List<Folder>, Str>
    /// `open`, once `turns` others had a turn.
    async fn open_later(id: Str, path: Str, turns: U32) -> Result<Folder, Str>
}
"#;

/// A file system whose files hold its name.
fn file_system(name: &str) -> String {
    let size = name.len();
    format!(
        r#"package test:{name}@0.1.0

fn contents(there: Bool, name: Str) -> Stream<Bytes, Str> {{
    if !there {{ Err("no {{name}}")? }}
    yield bytes("{name}")
}}

provide test:files/Folders {{
    resource Folder {{ var files: List<Str> }}
    fn Folder.entries(self) -> List<Entry> {{
        self.files.iter().map(fn(name) {{ Entry {{ name, size: u32({size}) }} }}).to_list()
    }}
    fn Folder.read(self, name: Str) -> Stream<Bytes, Str> {{ contents(self.files.contains(name), name) }}
    fn Folder.take(self, own other: Folder) -> Result<U32, Str> {{
        self.files = self.files + other.files
        Ok(u32(self.files.len()))
    }}
}}

provide test:files/Volumes {{
    fn open(path: Str) -> Result<Folder, Str> {{
        if path == "none" {{ return Err("no none") }}
        Ok(Folder {{ files: [path] }})
    }}
    fn state(all: Bool) -> VolumeState {{ if all {{ .Locked {{ why: "{name}" }} }} else {{ .Ready }} }}
    fn largest() -> Option<Entry> {{ Some(Entry {{ name: "big", size: u32({size}) }}) }}
    fn wait(turns: U32) -> U32 {{
        for _ in 0..int(turns) {{ await yield_now() }}
        turns
    }}
}}
"#
    )
}

const USER: &str = r#"package test:reader@0.1.0

use every test:files/Volumes as Volume

provide Reader {
    fn names() -> Str {
        var names = []
        for volume in Volume.providers() { names.push(volume.provider_name()) }
        names.join(" ")
    }

    /// A line for each provider, of what it says.
    fn look(path: Str) -> Result<Str, Str> {
        var lines = []
        for volume in Volume.providers() {
            let folder = volume.open(path)?
            var text = ""
            for await part? in await folder.read(path) {
                text += part.utf8().ok_or("not text")?
            }
            let sizes = folder.entries().iter().map(fn(e) { "{e.name} {e.size}" }).to_list().join(",")
            let state = match volume.state(all: true) { .Ready => "ready", .Locked { why } => "locked {why}" }
            let ready = volume.state() == .Ready
            let largest = match volume.largest() { Some(e) => "{e.name} {e.size}", None => "none" }
            lines.push("{text}: {sizes}; {state}; {ready}; {largest}; {await volume.wait(u32(3))}")
        }
        Ok(lines.join("\n"))
    }

    /// Give a folder of number `from` to one of number `to`.
    fn give(from: U32, to: U32) -> Result<U32, Str> {
        let volumes = Volume.providers()
        let given = volumes[int(from)].open("a")?
        volumes[int(to)].open("b")?.take(given)
    }
}
"#;

/// Opens the folders of others.
const OPENER: &str = r#"package test:opener@0.1.0

use every test:files/Volumes as Volume

fn open_in(id: Str, path: Str) -> Result<Folder, Str> {
    for volume in Volume.providers() {
        if volume.provider_name() == id { return volume.open(path) }
    }
    Err("no {id}")
}

provide test:files/Places {
    fn open(id: Str, path: Str) -> Result<Folder, Str> { open_in(id, path) }
    fn open_all(path: Str) -> Result<List<Folder>, Str> {
        var all = []
        for volume in Volume.providers() { all.push(volume.open(path)?) }
        Ok(all)
    }
    fn open_later(id: Str, path: Str, turns: U32) -> Result<Folder, Str> {
        for _ in 0..int(turns) { await yield_now() }
        open_in(id, path)
    }
}
"#;

const VISITOR: &str = r#"package test:reader@0.1.0

use test:files/Places

fn all(own parts: Stream<Bytes, Str>) -> Result<Str, Str> {
    var text = ""
    for await part? in parts { text += part.utf8().ok_or("not text")? }
    Ok(text)
}

provide Reader {
    fn read(id: Str, path: Str) -> Result<Str, Str> {
        let folder = Places.open(id, path)?
        Ok("{(await all(await folder.read(path)))?} {folder.entries()[0].size}")
    }
    fn read_all(path: Str) -> Result<Str, Str> {
        var texts = []
        for folder in Places.open_all(path)? { texts.push((await all(await folder.read(path)))?) }
        Ok(texts.join(" "))
    }
    fn read_later(id: Str, path: Str) -> Result<Str, Str> {
        await all(await (await Places.open_later(id, path, u32(5)))?.read(path))
    }
    fn give(from: Str, to: Str) -> Result<U32, Str> {
        let given = Places.open(id: from, path: "a")?
        Places.open(id: to, path: "b")?.take(given)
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
    fn new() -> Build {
        Build {
            engine: Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap(),
            wit: Vec::new(),
        }
    }

    fn component(&mut self, name: &str, source: &str) -> Component {
        let squire = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit");
        let wit: Vec<&Path> = std::iter::once(&squire).chain(&self.wit).map(|p| &**p).collect();
        let load = || lang::wit::load_wits(&wit).expect("the WIT is right");
        let file = lang::wit::package_file(source, name, load().0).unwrap_or_else(|e| panic!("{name}: {e}"));
        let (resolve, packages) = load();
        let wasm =
            lang::wit::component_in(source, resolve, &packages).unwrap_or_else(|e| panic!("{name}: {e}"));
        static FILES: AtomicUsize = AtomicUsize::new(0);
        let number = FILES.fetch_add(1, Ordering::Relaxed);
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{}-{number}-{name}.wit", std::process::id()));
        if let Some(wit) = file.wit {
            std::fs::write(&path, wit).unwrap();
            self.wit.push(path);
        }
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
    let mut build = Build::new();
    let engine = build.engine.clone();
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

#[test]
fn a_squire_component_uses_every_provider() {
    let mut build = Build::new();
    let engine = build.engine.clone();
    build.component("files", FILES);
    let systems = ["fat", "store"].map(|name| (name, build.component(name, &file_system(name))));
    let user = build.component("user", USER);
    let test = async move |scheduler: Handle| -> Result<()> {
        const FOLDERS: &str = "test:files/folders@0.1.0";
        let import = user.component_type();
        let import = import.get_import(&engine, "volume").expect("the import");
        assert_eq!(import.external_id, Some("every test:files/volumes@0.1.0"));
        for count in 0..=2 {
            let mut linker = Linker::new(&engine);
            let cleanups = Cleanups::default();
            let mut links = Links::new(scheduler.clone(), cleanups.clone());
            let mut providers = Vec::new();
            for (name, component) in &systems[..count] {
                let callee = callee(&scheduler, &engine, name, component, &[]).await?;
                providers.push((name.to_string(), links.add(callee)));
            }
            let ids: Vec<_> = providers.iter().map(|&(_, id)| id).collect();
            let get: squire_link::GetLinks<Data> = |data| &mut data.links;
            links.link_shared(&mut linker, &user, FOLDERS, &ids, get)?;
            let volumes = "test:files/volumes@0.1.0";
            links.link_shared(&mut linker, &user, volumes, &ids, get)?;
            links.link_every(&mut linker, &user, "volume", volumes, &providers, get)?;
            let mut store = Store::new(
                &engine,
                Data {
                    links,
                    _cleanups: cleanups,
                },
            );
            store.set_epoch_deadline(u64::MAX);
            let instance = linker.instantiate_async(&mut store, &user).await?;
            let mut user = Reader { store, instance };
            type Text = std::result::Result<String, String>;
            type Number = std::result::Result<u32, String>;
            let names: String = user.call("names", ()).await?;
            assert_eq!(names, ["", "fat", "fat store"][count]);
            let lines = [
                "fat: x 3; locked fat; true; big 3; 3",
                "store: x 5; locked store; true; big 5; 3",
            ];
            let look: Text = user.call("look", ("x",)).await?;
            assert_eq!(look, Ok(lines[..count].join("\n")));
            if count < 2 {
                continue;
            }
            let look: Text = user.call("look", ("none",)).await?;
            assert_eq!(look, Err("no none".into()));
            let given: Number = user.call("give", (1u32, 1u32)).await?;
            assert_eq!(given, Ok(2));
            let given: Number = user.call("give", (0u32, 1u32)).await?;
            assert_eq!(given, Err("it was given a resource of another provider".into()));
        }
        Ok(())
    };
    run(test).unwrap();
}

/// A component that opens the folders of others is out of the way once a folder
/// is open: whoever asked has the file system's own.
#[test]
fn a_component_hands_on_the_resources_of_others() {
    const FOLDERS: &str = "test:files/folders@0.1.0";
    const VOLUMES: &str = "test:files/volumes@0.1.0";
    let mut build = Build::new();
    let engine = build.engine.clone();
    build.component("files", FILES);
    let systems = ["fat", "store"].map(|name| (name, build.component(name, &file_system(name))));
    let opener = build.component("opener", OPENER);
    let visitor = build.component("visitor", VISITOR);
    let test = async move |scheduler: Handle| -> Result<()> {
        let get: squire_link::GetLinks<Data> = |data| &mut data.links;
        let mut each = Vec::new();
        for (name, component) in &systems {
            each.push((name, callee(&scheduler, &engine, name, component, &[]).await?));
        }
        let cleanups = Cleanups::default();
        let mut links = Links::new(scheduler.clone(), cleanups.clone());
        let mut linker = Linker::new(&engine);
        let providers: Vec<_> = each
            .iter()
            .map(|(name, callee)| (name.to_string(), links.add(callee.clone())))
            .collect();
        let ids: Vec<_> = providers.iter().map(|&(_, id)| id).collect();
        links.link_shared(&mut linker, &opener, FOLDERS, &ids, get)?;
        links.link_shared(&mut linker, &opener, VOLUMES, &ids, get)?;
        links.link_every(&mut linker, &opener, "volume", VOLUMES, &providers, get)?;
        let _cleanups = cleanups;
        let mut store = Store::new(&engine, Data { links, _cleanups });
        store.set_epoch_deadline(u64::MAX);
        let instance = linker.instantiate_async(&mut store, &opener).await?;
        let opener = Callee::new("opener", store, instance, &opener, None, Some(get));

        // Whichever is linked first, and with `store` alone as well.
        type Text = std::result::Result<String, String>;
        type Number = std::result::Result<u32, String>;
        for (places_first, count) in [(true, 2), (false, 2), (true, 1)] {
            let cleanups = Cleanups::default();
            let mut links = Links::new(scheduler.clone(), cleanups.clone());
            let mut linker = Linker::new(&engine);
            let ids: Vec<_> = each[2 - count..]
                .iter()
                .map(|(_, callee)| links.add(callee.clone()))
                .collect();
            let places = links.add(opener.clone());
            if !places_first {
                links.link_shared(&mut linker, &visitor, FOLDERS, &ids, get)?;
            }
            links.link(&mut linker, &visitor, "test:files/places@0.1.0", places, get)?;
            if places_first {
                links.link_shared(&mut linker, &visitor, FOLDERS, &ids, get)?;
            }
            let _cleanups = cleanups.clone();
            let mut store = Store::new(&engine, Data { links, _cleanups });
            store.set_epoch_deadline(u64::MAX);
            let instance = linker.instantiate_async(&mut store, &visitor).await?;
            let mut visitor = Reader { store, instance };
            let read: Text = visitor.call("read", ("store", "x")).await?;
            assert_eq!(read, Ok("store 5".into()));
            let read: Text = visitor.call("read-later", ("store", "x")).await?;
            assert_eq!(read, Ok("store".into()));
            let read: Text = visitor.call("read", ("none", "x")).await?;
            assert_eq!(read, Err("no none".into()));
            let given: Number = visitor.call("give", ("store", "store")).await?;
            assert_eq!(given, Ok(2));
            let read: Text = visitor.call("read", ("fat", "x")).await?;
            let all: Text = visitor.call("read-all", ("x",)).await?;
            let given: Number = visitor.call("give", ("fat", "store")).await?;
            if count == 2 {
                assert_eq!(read, Ok("fat 3".into()));
                assert_eq!(all, Ok("fat store".into()));
                assert_eq!(given, Err("it was given a resource of another provider".into()));
            } else {
                let stranger = "it was given a resource of a provider that it is not linked to";
                assert_eq!(read, Err(stranger.into()));
                assert_eq!(all, Err(stranger.into()));
                assert_eq!(given, Err(stranger.into()));
            }
            assert_eq!(
                ids.iter()
                    .map(|&id| visitor.store.data().links.handles(id))
                    .sum::<usize>(),
                0
            );
        }
        // Nor does the opener hold any.
        let mut live = opener.lock().await;
        let (store, _) = live.running().expect("it runs");
        assert!(
            providers
                .iter()
                .all(|&(_, id)| store.data().links.handles(id) == 0)
        );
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
