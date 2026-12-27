//! Kernel links between components written in Squire: streams that one
//! writes, one changes on the way, and one reads; several components that
//! provide one interface to another; and shared buffers.

use squire_link::{Callee, Cleanups, Links, MEMORY, SharedBuffer};
use squire_sched::{Clock, Handle, Scheduler};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wasmtime::component::{Component, Instance, Linker, Resource, ResourceType};
use wasmtime::{Engine, Result, Store, StoreContextMut};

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

/// It takes buffers, for good or for a call, and gives them back.
const KEEPER: &str = r#"package test:keeper@0.1.0

use squire:shared/Memory

resource Kept { var buffers: List<SharedBuffer> }
let kept = Kept { buffers: [] }

fn Kept.count(self) -> Int { self.buffers.len() }
fn Kept.push(self, own buffer: SharedBuffer) { self.buffers.push(buffer) }
fn Kept.pop(self) -> SharedBuffer { self.buffers.pop() }

provide Keeper {
    /// Write `value` in all of `buffer`, which is lent.
    fn fill(buffer: SharedBuffer, value: U8) -> Result<Nil, Str> {
        buffer.write(offset: u32(0), bytes([value].repeat(int(buffer.size()))))
        Ok(nil)
    }

    /// How many it keeps with this one.
    fn keep(own buffer: SharedBuffer) -> U32 {
        kept.push(buffer)
        u32(kept.count())
    }

    /// The one it kept last, or a new one.
    fn give(size: U32) -> Result<SharedBuffer, Str> {
        if kept.count() > 0 { Ok(kept.pop()) } else { Memory.allocate(size) }
    }

    /// Traps, reading past the end of `lent`.
    fn crash(own given: SharedBuffer, lent: SharedBuffer) -> Result<Nil, Str> {
        kept.push(given)
        let _ = lent.read(offset: lent.size(), len: u32(1))
        Ok(nil)
    }
}
"#;

const SHARER: &str = r#"package test:reader@0.1.0

use squire:shared/Memory
use test:keeper/Keeper

provide Reader {
    fn lend(size: U32) -> Result<Str, Str> {
        let buffer = Memory.allocate(size)?
        Keeper.fill(buffer, u8(7))?
        Keeper.fill(buffer, u8(8))?
        buffer.write(offset: u32(1), bytes([1, 2]))
        Ok(shown(buffer))
    }

    /// Hand over a buffer that says `text`, and get it back.
    fn hand_over(text: Str) -> Result<Str, Str> {
        let buffer = Memory.allocate(u32(text.byte_len()))?
        buffer.write(offset: u32(0), bytes(text))
        let count = Keeper.keep(buffer)
        let back = Keeper.give(u32(0))?
        let new = Keeper.give(u32(2))?
        Ok("{count} {shown(back)} {shown(new)}")
    }

    fn leave() -> Result<U32, Str> { Ok(Keeper.keep(Memory.allocate(u32(3))?)) }

    /// What is left after the keeper trapped.
    fn crash() -> Result<Str, Str> {
        let lent = Memory.allocate(u32(2))?
        Keeper.fill(lent, u8(9))?
        let why = match Keeper.crash(given: Memory.allocate(u32(5))?, lent) { Ok(_) => "nothing", Err(e) => e }
        Ok("{why}; {shown(lent)}")
    }
}

fn shown(buffer: SharedBuffer) -> Str {
    buffer.read(offset: u32(0), len: buffer.size()).iter().map(fn(b) { str(b) }).to_list().join(",")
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
    /// Every shared buffer has a clone.
    buffers: Arc<()>,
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
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{name}.wit", std::process::id()));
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
    instance_sharing(scheduler, engine, component, providers, Arc::default()).await
}

/// An [`instance`] whose shared buffers each have a clone of `buffers`.
async fn instance_sharing(
    scheduler: &Handle,
    engine: &Engine,
    component: &Component,
    providers: &[(&str, &Shared)],
    buffers: Arc<()>,
) -> Result<(Store<Data>, Instance)> {
    let mut linker = Linker::new(engine);
    provide_memory(&mut linker)?;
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
            buffers,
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
                    buffers: Arc::default(),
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

/// `squire:shared/memory`, as the kernel provides it.
fn provide_memory(linker: &mut Linker<Data>) -> Result<()> {
    type Caller<'a> = StoreContextMut<'a, Data>;
    type Handle = Resource<SharedBuffer>;
    let mut memory = linker.instance(MEMORY)?;
    let buffer = ResourceType::host::<SharedBuffer>();
    memory.resource("shared-buffer", buffer, |store, number| {
        store.data().links.shared_buffers().take(number).map(drop)
    })?;
    memory.func_wrap("allocate", |store: Caller<'_>, (size,): (u32,)| {
        let data = store.data();
        let buffer = SharedBuffer::new(size as usize, data.buffers.clone()).unwrap();
        let number = data.links.shared_buffers().insert(Arc::new(buffer))?;
        Ok((Ok::<_, String>(Handle::new_own(number)),))
    })?;
    let get = |store: Caller<'_>, buffer: Handle| store.data().links.shared_buffers().get(buffer.rep());
    memory.func_wrap(
        "[method]shared-buffer.size",
        move |store, (buffer,): (Handle,)| Ok((get(store, buffer)?.size() as u32,)),
    )?;
    memory.func_wrap(
        "[method]shared-buffer.read",
        move |store, (buffer, offset, len): (Handle, u32, u32)| {
            let read = |bytes: &mut [u8]| bytes.to_vec();
            Ok((get(store, buffer)?.with(offset as usize, len as usize, read)?,))
        },
    )?;
    memory.func_wrap(
        "[method]shared-buffer.write",
        move |store, (buffer, offset, bytes): (Handle, u32, Vec<u8>)| {
            let write = |part: &mut [u8]| part.copy_from_slice(&bytes);
            get(store, buffer)?.with(offset as usize, bytes.len(), write)
        },
    )
}

#[test]
fn buffers_cross_links_by_handle() {
    let mut build = Build::new();
    let engine = build.engine.clone();
    // One that serves a call at a time, and one that serves many at once.
    let keeper = build.component("keeper", KEEPER);
    let mut other = Build {
        engine: engine.clone(),
        wit: Vec::new(),
    };
    let waits = "\nprovide Waits { fn wait() { await yield_now() } }\n";
    let waiting = other.component("waiting-keeper", &format!("{KEEPER}{waits}"));
    let keepers = [keeper, waiting];
    let sharer = build.component("sharer", SHARER);
    let test = async move |scheduler: Handle| -> Result<()> {
        for keeper in &keepers {
            let buffers = Arc::new(());
            let alive = || Arc::strong_count(&buffers) - 1;
            let (store, keeper_instance) =
                instance_sharing(&scheduler, &engine, keeper, &[], buffers.clone()).await?;
            let links = Some((|data| &mut data.links) as squire_link::GetLinks<Data>);
            let kept = Callee::new("keeper", store, keeper_instance, keeper, None, links);
            let providers = [("test:keeper/keeper@0.1.0", &kept)];
            let (store, instance) =
                instance_sharing(&scheduler, &engine, &sharer, &providers, buffers.clone()).await?;
            let mut sharer = Reader { store, instance };
            // (The two stores have a clone each.)
            type Text = std::result::Result<String, String>;
            type Number = std::result::Result<u32, String>;
            let lent: Text = sharer.call("lend", (4u32,)).await?;
            assert_eq!(lent, Ok("8,1,2,8".into()));
            let back: Text = sharer.call("hand-over", ("AB",)).await?;
            assert_eq!(back, Ok("1 65,66 0,0".into()));
            assert_eq!(alive(), 2);
            let left: Number = sharer.call("leave", ()).await?;
            assert_eq!((left, alive()), (Ok(1), 3));
            let crash: Text = sharer.call("crash", ()).await?;
            let why = "keeper trapped: 1 bytes at 2 are not all in a shared buffer of 2 bytes";
            assert_eq!(crash, Ok(format!("{why}; 9,9")));
            // All that it had went with it, and with it, its store.
            assert_eq!(alive(), 1);
            // Those that a call takes that finds nobody go too.
            let left: Text = sharer.call("crash", ()).await?;
            assert_eq!((left, alive()), (Err(why.into()), 1));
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
