//! Kernel links between components written in Squire: streams that one
//! writes, one changes on the way, and one reads; several components that
//! provide one interface to another; and shared buffers.

mod common;

use common::{a_while, run, until};
use squire_link::{Callee, Cleanups, Links, MAX_CALLS, MEMORY, Next, Restarted, SharedBuffer, Supervisor};
use squire_sched::Handle;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use wasmtime::component::{Component, Instance, Linker, Resource, ResourceType};
use wasmtime::{Engine, Error, Result, Store, StoreContextMut};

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
        while Source.stats_now() == before { await yield_now() }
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

/// Its resource holds a stream from elsewhere, which ends as that drops.
const ANSWERS: &str = r#"package test:answers@0.1.0

use test:source/Source

provide Answers {
    resource Answer { parts: Stream<Bytes, Str> }

    fn ask() -> Answer { Answer { parts: await Source.counted() } }

    fn Answer.next(self) -> Result<U32, Str> { Ok(u32(await self.parts.next().ok_or("it is over")??.len())) }
}
"#;

const LEAVES_ANSWERS: &str = r#"package test:reader@0.1.0

use test:answers/Answers
use test:source/Source

provide Reader {
    /// Read `count` parts of an answer, and leave it.
    fn read(count: U32) -> Result<U32, Str> {
        let answer = await Answers.ask()
        var size = u32(0)
        for _ in 0..int(count) { size += await answer.next()? }
        Ok(size)
    }

    fn stats() -> Str { Source.stats_now() }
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

    fn open(path: Str) -> Result<Folders.Folder, Str>
    fn state(all: Bool = false) -> VolumeState
    fn largest() -> Option<Folders.Entry>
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
    fn open(path: Str) -> Result<Folders.Folder, Str> {{
        if path == "none" {{ return Err("no none") }}
        Ok(Folders.Folder {{ files: [path] }})
    }}
    fn state(all: Bool) -> VolumeState {{ if all {{ .Locked {{ why: "{name}" }} }} else {{ .Ready }} }}
    fn largest() -> Option<Folders.Entry> {{ Some(Folders.Entry {{ name: "big", size: u32({size}) }}) }}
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

resource Kept { var buffers: List<Memory.SharedBuffer> }
let kept = Kept { buffers: [] }

fn Kept.count(self) -> Int { self.buffers.len() }
fn Kept.push(self, own buffer: Memory.SharedBuffer) { self.buffers.push(buffer) }
fn Kept.pop(self) -> Memory.SharedBuffer { self.buffers.pop() }

provide Keeper {
    /// Write `value` in all of `buffer`, which is lent.
    fn fill(buffer: Memory.SharedBuffer, value: U8) -> Result<Nil, Str> {
        buffer.write(offset: u32(0), bytes([value].repeat(int(buffer.size()))))
        Ok(nil)
    }

    /// How many it keeps with this one.
    fn keep(own buffer: Memory.SharedBuffer) -> U32 {
        kept.push(buffer)
        u32(kept.count())
    }

    /// The one it kept last, or a new one.
    fn give(size: U32) -> Result<Memory.SharedBuffer, Str> {
        if kept.count() > 0 { Ok(kept.pop()) } else { Memory.allocate(size) }
    }

    /// Traps, reading past the end of `lent`.
    fn crash(own given: Memory.SharedBuffer, lent: Memory.SharedBuffer) -> Result<Nil, Str> {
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

fn shown(buffer: Memory.SharedBuffer) -> Str {
    buffer.read(offset: u32(0), len: buffer.size()).iter().map(fn(b) { str(b) }).to_list().join(",")
}
"#;

/// It makes items, and counts those that are gone.
const SHELF: &str = r#"package test:shelf@0.1.0

class Count { var gone: Int }
let count = Count { gone: 0 }

provide Shelf {
    resource Item { name: Str }
    fn Item.name(self) -> Str { self.name }
    fn Item.drop(self) { count.gone += 1 }

    fn make(name: Str) -> Item { Item { name } }
    fn gone() -> U32 { u32(count.gone) }
}
"#;

/// It has items from the shelf, and is given more.
const HOLDS_ITEMS: &str = r#"package test:items@0.1.0

use test:shelf/Shelf

resource Kept { var items: List<Shelf.Item> }
let kept = Kept { items: [] }

fn Kept.push(self, own item: Shelf.Item) { self.items.push(item) }
fn Kept.pop(self) -> Option<Shelf.Item> { if self.items.len() == 0 { None } else { Some(self.items.pop()) } }
fn Kept.names(self) -> Str { self.items.iter().map(fn(item) { item.name() }).to_list().join(" ") }

provide Items {
    /// Keep `first` and `second`: the names of all that it has.
    fn keep(own first: Shelf.Item, own second: Shelf.Item) -> Result<Str, Str> {
        kept.push(first)
        kept.push(second)
        Ok(kept.names())
    }

    /// The one it kept last, and one more.
    fn give() -> Result<(Option<Shelf.Item>, Shelf.Item), Str> { Ok((kept.pop(), Shelf.make("new"))) }

    fn crash(own item: Shelf.Item) -> Result<Nil, Str> {
        kept.push(item)
        assert(false, "it fell")
        Ok(nil)
    }
}
"#;

const LENDS_ITEMS: &str = r#"package test:items@0.1.0

use test:shelf/Shelf

provide Items {
    fn look(item: Shelf.Item) -> Str { item.name() }
}
"#;

const GIVES_ITEMS: &str = r#"package test:reader@0.1.0

use test:shelf/Shelf
use test:items/Items

provide Reader {
    fn keep(a: Str, b: Str) -> Result<Str, Str> { Items.keep(first: Shelf.make(a), second: Shelf.make(b)) }

    fn give() -> Result<Str, Str> {
        let (last, new) = Items.give()?
        Ok("{last.map(fn(item) { item.name() }).unwrap_or("none")} {new.name()}")
    }

    fn crash() -> Result<Nil, Str> { Items.crash(Shelf.make("c")) }

    fn gone() -> U32 { Shelf.gone() }
}
"#;

const LOOKS_AT_ITEMS: &str = r#"package test:reader@0.1.0

use test:shelf/Shelf
use test:items/Items

provide Reader {
    fn look() -> Str { Items.look(Shelf.make("a")) }
}
"#;

/// It takes buffers in calls that last.
const HOLDER: &str = r#"package test:holder@0.1.0

use squire:shared/Memory

provide Holder {
    fn hold(own buffer: Memory.SharedBuffer) -> Result<Nil, Str> {
        assert_eq(int(buffer.size()), 1)
        for _ in 0..1000 { await yield_now() }
        Ok(nil)
    }
}
"#;

const FLOODER: &str = r#"package test:reader@0.1.0

use squire:shared/Memory
use test:holder/Holder

var done = 0
var refused: List<Str> = []

fn send() -> Result<Nil, Str> { await Holder.hold(Memory.allocate(u32(1))?) }

fn count_one() {
    match await send() {
        Ok(_) => {}
        Err(e) => { refused.push(e) }
    }
    done += 1
}

provide Reader {
    /// Make `count` calls at once: why those that failed did.
    fn flood(count: U32) -> List<Str> {
        let _tasks = (0..int(count)).iter().map(fn(_) { start count_one() }).to_list()
        await until done == int(count)
        refused
    }
}
"#;

/// It works between calls.
const WORKER: &str = r#"package test:worker@0.1.0

var tasks: List<Task<Nil>> = []
var done = u32(0)

fn work(rounds: U32) {
    for _ in 0..int(rounds) {
        await yield_now()
        done += u32(1)
    }
}

provide Worker {
    fn begin(rounds: U32) -> U32 {
        tasks = [start work(rounds)]
        done
    }

    fn done_so_far() -> U32 { done }
}
"#;

const ASKER: &str = r#"package test:reader@0.1.0

use test:worker/Worker

provide Reader {
    fn begin(rounds: U32) -> U32 { await Worker.begin(rounds) }

    fn done() -> U32 { Worker.done_so_far() }
}
"#;

/// Its `run` counts, and it has no other async function.
const RUNNER: &str = r#"package test:runner@0.1.0

var told = ""
var rounds = u32(0)
var asked = u32(0)
var answered = u32(0)
var end: Option<Result<Nil, Str>> = None
var fails = false

fn count() {
    while end is None {
        await yield_now()
        rounds += u32(1)
        assert(!fails, "the work failed")
    }
}

fn answer() {
    while true {
        await until asked > answered
        answered += u32(1)
    }
}

fn run(args: List<Str>) -> Result<Nil, Str> {
    told = args.join(" ")
    let _answers = start answer()
    await count()
    end.unwrap_or(Ok(nil))
}

provide Runner {
    fn rounds_so_far() -> Result<U32, Str> { Ok(rounds) }

    fn told_so_far() -> Str { told }

    fn ask() -> U32 {
        asked += u32(1)
        answered
    }

    fn fail() -> U32 {
        fails = true
        rounds
    }

    fn finish(why: Str) -> U32 {
        end = Some(if why == "" { Ok(nil) } else { Err(why) })
        rounds
    }
}
"#;

const ASKER_OF_RUNNER: &str = r#"package test:reader@0.1.0

use test:runner/Runner

provide Reader {
    fn rounds() -> Result<U32, Str> { Runner.rounds_so_far() }
    fn told() -> Str { Runner.told_so_far() }
    fn ask() -> U32 { Runner.ask() }
    fn fail() -> U32 { Runner.fail() }
    fn finish(why: Str) -> U32 { Runner.finish(why) }
}
"#;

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
    // What one with a `run` imports, whether it prints or not.
    let mut console = linker.instance("squire:console/console@0.1.0")?;
    console.func_wrap("print", |_, (_line,): (String,)| Ok(()))?;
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

/// What a [`Restarter`] was asked, for the test.
#[derive(Default)]
struct Seen {
    restarts: usize,
    ends: Vec<std::result::Result<(), String>>,
}

/// Starts a component without links again when it traps, after a while.
struct Restarter {
    scheduler: Handle,
    component: Component,
    wait_ns: u64,
    seen: Arc<Mutex<Seen>>,
}

impl Supervisor<Data> for Restarter {
    fn trapped(&mut self, _: &Error) -> Next {
        match self.wait_ns {
            0 => Next::Now,
            NEVER => Next::Never,
            wait => Next::After(self.scheduler.clone(), wait),
        }
    }

    fn restart(&mut self) -> Restarted<'_, Data> {
        self.seen.lock().unwrap().restarts += 1;
        Box::pin(async move {
            let engine = self.component.engine();
            let started = instance(&self.scheduler, engine, &self.component, &[]).await;
            let (store, instance) = started.map_err(|_| Next::Never)?;
            Ok((store, instance, self.component.clone()))
        })
    }

    fn ran(&mut self, end: std::result::Result<(), String>) {
        self.seen.lock().unwrap().ends.push(end);
    }
}

const NEVER: u64 = u64::MAX;

/// A [`RUNNER`], its `run` in the background, which restarts `wait_ns` after
/// a trap, and one that asks it.
struct Ran {
    scheduler: Handle,
    runner: Shared,
    asker: Reader,
    seen: Arc<Mutex<Seen>>,
}

type Rounds = std::result::Result<u32, String>;

impl Ran {
    async fn new(scheduler: Handle, components: &(Component, Component), wait_ns: u64) -> Result<Ran> {
        let (runner, asker) = components;
        let engine = runner.engine().clone();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let supervisor = Restarter {
            scheduler: scheduler.clone(),
            component: runner.clone(),
            wait_ns,
            seen: seen.clone(),
        };
        let (store, first) = instance(&scheduler, &engine, runner, &[]).await?;
        let links = Some((|data| &mut data.links) as squire_link::GetLinks<Data>);
        let runner = Callee::new("runner", store, first, runner, Some(Box::new(supervisor)), links);
        // Someone can be linked to it before it runs.
        let providers = [("test:runner/runner@0.1.0", &runner)];
        let (store, instance) = instance(&scheduler, &engine, asker, &providers).await?;
        let args = vec!["runner".into(), "7".into()];
        drop(
            runner
                .run_in_background(&scheduler, args)
                .await
                .map_err(Error::msg)?,
        );
        Ok(Ran {
            scheduler,
            runner,
            asker: Reader { store, instance },
            seen,
        })
    }

    async fn rounds(&mut self) -> Rounds {
        self.asker.call("rounds", ()).await.unwrap()
    }

    /// Wait until there were more than `rounds`, which few calls ask about.
    async fn more_than(&mut self, rounds: u32) -> u32 {
        let scheduler = self.scheduler.clone();
        let mut pause = Pause::new(&scheduler);
        loop {
            if let Ok(now) = self.rounds().await
                && now > rounds
            {
                return now;
            }
            pause.wait().await;
        }
    }

    /// Wait until calls fail: with what.
    async fn failure(&mut self) -> String {
        loop {
            if let Err(why) = self.rounds().await {
                return why;
            }
            squire_sched::yield_now().await;
        }
    }
}

/// Waits, twice as long each time: whoever asks again and again with this in
/// between makes few calls, however slow the machine is. So what goes on is
/// not the calls' doing.
struct Pause<'a> {
    scheduler: &'a Handle,
    ns: u64,
}

impl Pause<'_> {
    fn new(scheduler: &Handle) -> Pause<'_> {
        Pause {
            scheduler,
            ns: 5_000_000,
        }
    }

    async fn wait(&mut self) {
        self.scheduler.sleep(self.ns).await;
        self.ns *= 2;
    }
}

/// Test a [`Ran`] that restarts `wait_ns` after a trap.
fn run_runner<F: Future<Output = Result<()>> + Send>(
    wait_ns: u64,
    test: impl FnOnce(Ran) -> F + Send + 'static,
) {
    static COMPONENTS: OnceLock<(Component, Component)> = OnceLock::new();
    let components = COMPONENTS.get_or_init(|| {
        let mut build = Build::new();
        let runner = build.component("runner", RUNNER);
        (runner, build.component("asker of runner", ASKER_OF_RUNNER))
    });
    run(async move |scheduler: Handle| test(Ran::new(scheduler, components, wait_ns).await?).await).unwrap();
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
fn a_stream_ends_with_the_resource_that_holds_it() {
    let mut build = Build::new();
    let engine = build.engine.clone();
    let source = build.component("counted-source", SOURCE);
    let answers = build.component("answers", ANSWERS);
    let reader = build.component("leaves-answers", LEAVES_ANSWERS);
    let test = async move |scheduler: Handle| -> Result<()> {
        const AT_SOURCE: &str = "test:source/source@0.1.0";
        let source = callee(&scheduler, &engine, "source", &source, &[]).await?;
        let answers = callee(&scheduler, &engine, "answers", &answers, &[(AT_SOURCE, &source)]).await?;
        let providers = [(AT_SOURCE, &source), ("test:answers/answers@0.1.0", &answers)];
        let (store, instance) = instance(&scheduler, &engine, &reader, &providers).await?;
        let mut reader = Reader { store, instance };
        // Before it starts (so there is nothing to end), in the middle, and
        // after its last part.
        for (ended, count) in [(0, 0u32), (1, 1), (2, 3)] {
            let read: std::result::Result<u32, String> = reader.call("read", (count,)).await?;
            assert_eq!(read, Ok(4 * count));
            let mut pause = Pause::new(&scheduler);
            while !reader
                .call::<_, String>("stats", ())
                .await?
                .ends_with(&format!(" {ended} ended"))
            {
                pause.wait().await;
            }
        }
        assert_eq!(answers.stopped(), None);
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
            until(|| alive() == 1).await;
            // Those that a call takes that finds nobody go too.
            let left: Text = sharer.call("crash", ()).await?;
            assert_eq!(left, Err(why.into()));
            until(|| alive() == 1).await;
        }
        Ok(())
    };
    run(test).unwrap();
}

const AT_SHELF: &str = "test:shelf/shelf@0.1.0";
const AT_ITEMS: &str = "test:items/items@0.1.0";

#[test]
fn resources_of_a_third_component_cross_links() {
    let mut build = Build::new();
    let engine = build.engine.clone();
    let shelf = build.component("shelf", SHELF);
    let mut other = Build {
        engine: engine.clone(),
        wit: build.wit.clone(),
    };
    // One that serves a call at a time, and one that serves many at once.
    let items = build.component("items", HOLDS_ITEMS);
    let waits = "\nprovide Waits { fn wait() { await yield_now() } }\n";
    let waiting = other.component("waiting-items", &format!("{HOLDS_ITEMS}{waits}"));
    other.wit.retain(|path| !build.wit.contains(path));
    let giver = build.component("giver", GIVES_ITEMS);
    let test = async move |scheduler: Handle| -> Result<()> {
        type Text = std::result::Result<String, String>;
        for items in [&items, &waiting] {
            let shelf = callee(&scheduler, &engine, "shelf", &shelf, &[]).await?;
            let holds = callee(&scheduler, &engine, "items", items, &[(AT_SHELF, &shelf)]).await?;
            // Whichever is linked first.
            for providers in [
                [(AT_SHELF, &shelf), (AT_ITEMS, &holds)],
                [(AT_ITEMS, &holds), (AT_SHELF, &shelf)],
            ] {
                let (store, linked) = instance(&scheduler, &engine, &giver, &providers).await?;
                let mut user = Reader {
                    store,
                    instance: linked,
                };
                let gone: u32 = user.call("gone", ()).await?;
                let kept: Text = user.call("keep", ("a", "b")).await?;
                assert_eq!(kept, Ok("a b".into()));
                for given in ["b new", "a new", "none new"] {
                    let given_back: Text = user.call("give", ()).await?;
                    assert_eq!(given_back, Ok(given.into()));
                }
                // Each is gone once, as the last who had it lets go.
                let now: u32 = user.call("gone", ()).await?;
                assert_eq!(now, gone + 5);
            }
            let providers = [(AT_SHELF, &shelf), (AT_ITEMS, &holds)];
            let (store, linked) = instance(&scheduler, &engine, &giver, &providers).await?;
            let mut user = Reader {
                store,
                instance: linked,
            };
            let gone: u32 = user.call("gone", ()).await?;
            // Those that it had go with it, and those that it does not get.
            let _: Text = user.call("keep", ("a", "b")).await?;
            for count in [3, 4] {
                let crash: std::result::Result<(), String> = user.call("crash", ()).await?;
                let why = crash.unwrap_err();
                assert!(why.starts_with("items trapped"), "{why}");
                let mut pause = Pause::new(&scheduler);
                while user.call::<_, u32>("gone", ()).await? < gone + count {
                    pause.wait().await;
                }
            }
            // An empty place says nothing about the shelf that it would use.
            let empty = Callee::empty("items", items, "it is not there".into());
            let providers = [(AT_ITEMS, &empty), (AT_SHELF, &shelf)];
            let (store, linked) = instance(&scheduler, &engine, &giver, &providers).await?;
            let mut user = Reader {
                store,
                instance: linked,
            };
            let gone: u32 = user.call("gone", ()).await?;
            let kept: Text = user.call("keep", ("a", "b")).await?;
            assert_eq!(kept, Err("it is not there".into()));
            let mut pause = Pause::new(&scheduler);
            while user.call::<_, u32>("gone", ()).await? < gone + 2 {
                pause.wait().await;
            }
        }
        Ok(())
    };
    run(test).unwrap();
}

#[test]
fn what_a_third_component_makes_is_checked_when_linking() {
    let mut build = Build::new();
    let engine = build.engine.clone();
    let shelf = build.component("other-shelf", SHELF);
    let mut other = Build {
        engine: engine.clone(),
        wit: build.wit.clone(),
    };
    let items = build.component("other-items", HOLDS_ITEMS);
    let giver = build.component("other-giver", GIVES_ITEMS);
    let lends = other.component("lends-items", LENDS_ITEMS);
    let looks = other.component("looks-at-items", LOOKS_AT_ITEMS);
    other.wit.retain(|path| !build.wit.contains(path));
    let test = async move |scheduler: Handle| -> Result<()> {
        let one = callee(&scheduler, &engine, "one", &shelf, &[]).await?;
        let two = callee(&scheduler, &engine, "two", &shelf, &[]).await?;
        for (items, user, shelf, why) in [
            (
                &items,
                &giver,
                &two,
                "comes from other providers in another import",
            ),
            (
                &lends,
                &looks,
                &one,
                "borrows a resource that the provider has from another one",
            ),
        ] {
            let holds = callee(&scheduler, &engine, "items", items, &[(AT_SHELF, &one)]).await?;
            let providers = [(AT_SHELF, shelf), (AT_ITEMS, &holds)];
            let error = instance(&scheduler, &engine, user, &providers)
                .await
                .err()
                .unwrap();
            assert!(error.to_string().contains(why), "{error}");
        }
        Ok(())
    };
    run(test).unwrap();
}

#[test]
fn a_call_too_many_lets_go_of_its_buffer() {
    let mut build = Build::new();
    let engine = build.engine.clone();
    let holder = build.component("holder", HOLDER);
    let flooder = build.component("flooder", FLOODER);
    let test = async move |scheduler: Handle| -> Result<()> {
        let buffers = Arc::new(());
        let (store, instance) = instance_sharing(&scheduler, &engine, &holder, &[], buffers.clone()).await?;
        let links = Some((|data| &mut data.links) as squire_link::GetLinks<Data>);
        let holding = Callee::new("holder", store, instance, &holder, None, links);
        let providers = [("test:holder/holder@0.1.0", &holding)];
        let (store, instance) =
            instance_sharing(&scheduler, &engine, &flooder, &providers, buffers.clone()).await?;
        let mut flooder = Reader { store, instance };
        let refused: Vec<String> = flooder.call("flood", (MAX_CALLS as u32 + 2,)).await?;
        let why = format!("too many calls at once (at most {MAX_CALLS})");
        assert_eq!(refused, [why.clone(), why]);
        // Only the test and the two stores have a clone.
        until(|| Arc::strong_count(&buffers) == 3).await;
        Ok(())
    };
    run(test).unwrap();
}

#[test]
fn started_tasks_go_on_between_calls() {
    let mut build = Build::new();
    let engine = build.engine.clone();
    let worker = build.component("worker", WORKER);
    let reader = build.component("asker", ASKER);
    let test = async move |scheduler: Handle| -> Result<()> {
        let worker = callee(&scheduler, &engine, "worker", &worker, &[]).await?;
        let providers = [("test:worker/worker@0.1.0", &worker)];
        let (store, instance) = instance(&scheduler, &engine, &reader, &providers).await?;
        let mut asker = Reader { store, instance };
        let begun: u32 = asker.call("begin", (100u32,)).await?;
        assert_eq!(begun, 0);
        let mut pause = Pause::new(&scheduler);
        while asker.call::<_, u32>("done", ()).await? < 100 {
            pause.wait().await;
        }
        Ok(())
    };
    run(test).unwrap();
}

#[test]
fn a_run_goes_on_beside_calls_and_again_after_a_trap() {
    run_runner(0, async |mut ran| {
        // Before anyone calls it, and between calls.
        let first = ran.more_than(100).await;
        ran.more_than(first + 100).await;
        // A task hears of what a call changed.
        let answered: u32 = ran.asker.call("ask", ()).await?;
        assert_eq!(answered, 0);
        let mut pause = Pause::new(&ran.scheduler);
        while ran.asker.call::<_, u32>("ask", ()).await? == 0 {
            pause.wait().await;
        }
        // It has one at a time.
        let again = ran.runner.run_in_background(&ran.scheduler, vec![]).await;
        assert_eq!(again.err().unwrap(), "runner runs in the background already");
        // If it traps while nobody calls, it takes the instance with it. The
        // next one has the same call.
        let _: u32 = ran.asker.call("fail", ()).await?;
        let seen = ran.seen.clone();
        until(|| seen.lock().unwrap().restarts == 1).await;
        ran.more_than(0).await;
        let told: String = ran.asker.call("told", ()).await?;
        assert_eq!(told, "runner 7");
        let seen = ran.seen.lock().unwrap();
        assert_eq!((seen.restarts, &*seen.ends), (1, &[][..]));
        Ok(())
    });
}

#[test]
fn a_run_that_returns_leaves_its_instance_to_serve() {
    for (why, end) in [("", Ok(())), ("no key", Err("no key".into()))] {
        run_runner(0, async move |mut ran| {
            a_while().await;
            let _: u32 = ran.asker.call("finish", (why.to_string(),)).await?;
            let seen = ran.seen.clone();
            until(|| !seen.lock().unwrap().ends.is_empty()).await;
            let last = ran.rounds().await;
            a_while().await;
            assert_eq!(ran.rounds().await, last);
            let seen = std::mem::take(&mut *ran.seen.lock().unwrap());
            assert_eq!((seen.restarts, seen.ends), (0, vec![end]));
            // It can run again.
            let args = vec!["again".into()];
            drop(ran.runner.run_in_background(&ran.scheduler, args).await.unwrap());
            let mut pause = Pause::new(&ran.scheduler);
            while ran.asker.call::<_, String>("told", ()).await? != "again" {
                pause.wait().await;
            }
            Ok(())
        });
    }
}

#[test]
fn one_that_starts_again_later_fails_calls_until_then() {
    const WAIT: u64 = 1_000_000_000;
    run_runner(WAIT, async |mut ran| {
        a_while().await;
        let began = ran.scheduler.now_ns();
        let _: u32 = ran.asker.call("fail", ()).await?;
        let why = ran.failure().await;
        assert!(why.starts_with("runner trapped: "), "{why}");
        // One that is linked to it now can count on it.
        assert_eq!(ran.runner.stopped(), None);
        ran.more_than(0).await;
        assert!(ran.scheduler.now_ns() - began >= WAIT);
        assert_eq!(ran.seen.lock().unwrap().restarts, 1);
        // Its run holds it, though nobody else does.
        let Ran { runner, asker, .. } = ran;
        let held = Arc::downgrade(&runner);
        drop((runner, asker));
        a_while().await;
        assert!(held.upgrade().is_some());
        Ok(())
    });
}

#[test]
fn one_that_stays_stopped_is_let_go() {
    run_runner(NEVER, async |mut ran| {
        a_while().await;
        let _: u32 = ran.asker.call("fail", ()).await?;
        ran.failure().await;
        let ends = std::mem::take(&mut ran.seen.lock().unwrap().ends);
        let [Err(why)] = &ends[..] else { panic!("{ends:?}") };
        assert!(why.starts_with("trapped: "), "{why}");
        let Ran { runner, asker, .. } = ran;
        let held = Arc::downgrade(&runner);
        drop((runner, asker));
        assert!(held.upgrade().is_none());
        Ok(())
    });
}
