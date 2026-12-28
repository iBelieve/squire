//! Kernel links between components written in Squire: streams that one
//! writes, one changes on the way, and one reads; and several components that
//! provide one interface to another.

mod common;

use common::{a_while, run, until};
use squire_link::{Callee, Cleanups, Links, Next, Restarted, Supervisor};
use squire_sched::Handle;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use wasmtime::component::{Component, Instance, Linker};
use wasmtime::{Engine, Error, Result, Store};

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
    let mut linker = Linker::new(engine);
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
