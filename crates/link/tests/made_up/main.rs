//! Components that do whatever they can with kernel links, as one would that
//! somebody took over: calls in any order, handles that they do not have, lists of
//! sizes that they do not have either, streams dropped halfway, results that never
//! come. The kernel must stand it (no panic, no wait that never ends), and nothing
//! of theirs may be left once they are gone, nor may others notice.
//!
//! What they do is made up, the same each time (see `squire_made_up`). It says what
//! a case did that fails, but the threads may take turns in another way next time.

#[path = "../common/mod.rs"]
mod common;
mod component;

use common::{a_while, run, until};
use component::{ALL, EACH, LONGEST, PLAIN, STEP, component};
use futures::future::{Either, select};
use squire_link::{Callee, Cleanups, GetLinks, Links, MEMORY, Next, Restarted, SharedBuffer, Supervisor};
use squire_made_up::{Random, cases};
use squire_sched::Handle;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wasmtime::component::{Component, Instance, Linker, Resource, ResourceType};
use wasmtime::{Engine, Result, Store, StoreContextMut};

/// How many made-up cases the test tries.
const CASES: u64 = 300;

/// The most steps that a caller does, and that a callee goes through again and
/// again.
const CALLER: usize = 60;
const CALLEE: usize = 48;

/// The store data of every component here.
struct Data {
    links: Links<Data>,
    /// Has a clone for each store and shared buffer that is left.
    left: Arc<()>,
}

const LINKS: GetLinks<Data> = |data| &mut data.links;

/// A component, compiled once.
struct Kind {
    component: Component,
    steps: Vec<String>,
}

struct Kinds {
    /// Calls the others.
    caller: Kind,
    /// Serves [`ALL`], and calls another that does.
    middle: Kind,
    /// Serve [`ALL`] and [`PLAIN`].
    all: Kind,
    plain: Kind,
}

impl Kinds {
    fn new() -> Kinds {
        let mut config = squire_engine::Tier::Optimized.config(None).unwrap();
        config.wasm_component_model_more_async_builtins(true);
        config.wasm_component_model_async_stackful(true);
        let engine = Engine::new(&config).unwrap();
        let kind = |imports: &[&str], exports| {
            let (text, steps) = component(imports, exports);
            let component = Component::new(&engine, text).unwrap();
            Kind { component, steps }
        };
        Kinds {
            caller: kind(&[ALL, EACH], None),
            middle: kind(&[ALL], Some(ALL)),
            all: kind(&[], Some(ALL)),
            plain: kind(&[], Some(PLAIN)),
        }
    }
}

type Shared = Arc<Callee<Data>>;

/// Makes instances of a component, linked to the same callees each time.
#[derive(Clone)]
struct Maker {
    scheduler: Handle,
    cleanups: Cleanups,
    left: Arc<()>,
    component: Component,
    all: Option<Shared>,
    each: Vec<Shared>,
    script: Vec<u8>,
    /// Why instances that behave trapped.
    trapped: Arc<Mutex<Vec<String>>>,
}

impl Maker {
    async fn make(&self) -> Result<(Store<Data>, Instance)> {
        let engine = self.component.engine();
        let mut linker = Linker::new(engine);
        let mut links = Links::new(self.scheduler.clone(), self.cleanups.clone());
        provide_memory(&mut linker)?;
        if let Some(callee) = &self.all {
            let id = links.add(callee.clone());
            links.link(&mut linker, &self.component, ALL, id, LINKS)?;
        }
        if !self.each.is_empty() {
            let callees = self.each.iter().enumerate();
            let providers: Vec<_> = callees
                .map(|(i, callee)| (format!("provider {i}"), links.add(callee.clone())))
                .collect();
            links.link_every(&mut linker, &self.component, EACH, PLAIN, &providers, LINKS)?;
        }
        let left = self.left.clone();
        let mut store = Store::new(engine, Data { links, left });
        store.set_epoch_deadline(u64::MAX);
        // Each call that waits here has a stack of its own. (Not in the kernel:
        // its engine has no such functions, `component_model_async_stackful`.)
        store.set_max_fibers(4096);
        let instance = linker.instantiate_async(&mut store, &self.component).await?;
        let load = instance.get_typed_func::<(&[u8],), ()>(&mut store, "load")?;
        load.call_async(&mut store, (&self.script,)).await?;
        Ok((store, instance))
    }

    /// The instance as a callee, which starts again each time it traps.
    async fn callee(self, name: &str) -> Result<Shared> {
        let (store, instance) = self.make().await?;
        let component = self.component.clone();
        let supervisor = Some(Box::new(self) as Box<dyn Supervisor<Data>>);
        Ok(Callee::new(
            name,
            store,
            instance,
            &component,
            supervisor,
            Some(LINKS),
        ))
    }
}

impl Supervisor<Data> for Maker {
    fn trapped(&mut self, error: &wasmtime::Error) -> Next {
        if self.script.is_empty() {
            self.trapped.lock().unwrap().push(format!("{error:?}"));
        }
        Next::Now
    }

    fn restart(&mut self) -> Restarted<'_, Data> {
        Box::pin(async {
            let (store, instance) = self.make().await.map_err(|_| Next::Never)?;
            Ok((store, instance, self.component.clone()))
        })
    }

    fn ran(&mut self, _: Result<(), String>) {}
}

/// Of `squire:shared/memory`, a way to make buffers and one to use them.
fn provide_memory(linker: &mut Linker<Data>) -> Result<()> {
    type Caller<'a> = StoreContextMut<'a, Data>;
    type Buffer = Resource<SharedBuffer>;
    let mut memory = linker.instance(MEMORY)?;
    let buffer = ResourceType::host::<SharedBuffer>();
    memory.resource("shared-buffer", buffer, |store, number| {
        store.data().links.shared_buffers().take(number).map(drop)
    })?;
    memory.func_wrap("make", |store: Caller<'_>, (size,): (u32,)| {
        let data = store.data();
        let buffer = SharedBuffer::new(size as usize, data.left.clone()).expect("memory for it");
        let number = data.links.shared_buffers().insert(Arc::new(buffer))?;
        Ok((Buffer::new_own(number),))
    })?;
    memory.func_wrap("fill", |store: Caller<'_>, (buffer, end): (Buffer, u32)| {
        let buffer = store.data().links.shared_buffers().get(buffer.rep())?;
        buffer.with(0, end as usize, |bytes| bytes.fill(1))
    })
}

/// What the components of one case do.
#[derive(Clone, Default)]
struct Case {
    caller: Vec<u8>,
    middle: Vec<u8>,
    plain: Vec<u8>,
}

/// What `count` says of a callee: how many of its things are left.
async fn count(callee: &Shared, interface: &str) -> Result<u32> {
    let mut live = callee.lock().await;
    let (store, instance) = live.running().expect("it starts again");
    let interface = instance.get_export_index(&mut *store, None, interface);
    let count = instance.get_export_index(&mut *store, interface.as_ref(), "count");
    let count = instance.get_typed_func::<(), (u32,)>(&mut *store, count.expect("an export"))?;
    Ok(count.call_async(store, ()).await?.0)
}

/// Run `case`, and check that nothing is left of it and that the callees which
/// behave go on doing so. Gives whether the caller came to its end.
async fn try_case(kinds: &Kinds, scheduler: &Handle, case: Case, good: &[u8]) -> Result<bool> {
    let cleanups = Cleanups::default();
    let left = Arc::new(());
    let trapped = Arc::default();
    let maker = |kind: &Kind, script: Vec<u8>| Maker {
        scheduler: scheduler.clone(),
        cleanups: cleanups.clone(),
        left: left.clone(),
        component: kind.component.clone(),
        all: None,
        each: Vec::new(),
        script,
        trapped: Arc::clone(&trapped),
    };
    let all = maker(&kinds.all, Vec::new()).callee("all").await?;
    let plain = maker(&kinds.plain, Vec::new()).callee("plain").await?;
    // (The two callees have some of these, and no buffer yet.)
    let at_first = Arc::strong_count(&left);
    let middle = Maker {
        all: Some(all.clone()),
        ..maker(&kinds.middle, case.middle)
    };
    let middle = middle.callee("middle").await?;
    let other = maker(&kinds.plain, case.plain).callee("other").await?;
    let caller = |script, middle: Shared, other: Shared| Maker {
        all: Some(middle),
        each: vec![other, plain.clone()],
        ..maker(&kinds.caller, script)
    };

    let (mut store, instance) = caller(case.caller, middle, other).make().await?;
    let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;
    let ended = {
        // It may wait for what never comes.
        let ran = pin!(run.call_async(&mut store, ()));
        matches!(select(ran, pin!(a_while())).await, Either::Left((Ok(()), _)))
    };
    drop(store);

    // Both callees that behave serve others, and nothing is left in them.
    let (mut store, instance) = caller(good.to_vec(), all.clone(), plain.clone()).make().await?;
    let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;
    run.call_async(&mut store, ()).await?;
    drop(store);
    until(|| cleanups.pending() == 0).await;
    for (callee, interface) in [(&all, ALL), (&plain, PLAIN)] {
        while count(callee, interface).await? != 0 {
            scheduler.sleep(100_000).await;
        }
    }
    until(|| Arc::strong_count(&left) == at_first).await;
    drop((all, plain));
    until(|| cleanups.pending() == 0 && Arc::strong_count(&left) == 1).await;
    // Nobody can make them trap.
    let trapped = std::mem::take(&mut *trapped.lock().unwrap());
    assert!(trapped.is_empty(), "callees that behave trapped: {trapped:#?}");
    Ok(ended)
}

/// How often a step comes, next to others: those that end the component or only
/// wait would cut most scripts short.
fn weight(step: &str) -> usize {
    match step {
        "trap" | "expect" | "cancelled" | "hold-calls" | "drop-set" => 1,
        "write" | "read" | "end" | "read-end" | "wait" | "drop-end-writer" => 2,
        "nothing" | "clear" | "grow" | "again" => 1,
        "all.new" | "all.new.async" | "each.new" | "makers" | "buffer" => 16,
        _ => 6,
    }
}

/// A script of up to `most` steps for a component with `steps`.
fn script(random: &mut Random, steps: &[String], most: usize) -> Vec<u8> {
    let total: usize = steps.iter().map(|step| weight(step)).sum();
    let count = 1 + random.below(most);
    let mut script = Vec::with_capacity(count * STEP);
    for _ in 0..count {
        let mut left = random.below(total);
        let step = steps.iter().position(|step| {
            let is_it = left < weight(step);
            left = left.saturating_sub(weight(step));
            is_it
        });
        script.push(step.expect("less than all of them") as u8);
        for _ in 0..3 {
            // A handle that it has, mostly.
            let choice = match random.below(40) {
                0 => 250 + random.below(6),
                _ => random.below(64),
            };
            script.push(choice as u8);
        }
        let number = match random.below(4) {
            0 => random.below(1 << 16),
            _ => random.below(300),
        };
        script.extend((number as u16).to_le_bytes());
    }
    script
}

/// The script for `lines`, each a step's name and its numbers.
fn written(steps: &[String], lines: &[(&str, [u8; 3], u16)]) -> Vec<u8> {
    let mut script = Vec::new();
    for (name, choices, number) in lines {
        let step = steps.iter().position(|step| step == name);
        script.push(step.unwrap_or_else(|| panic!("no step {name}")) as u8);
        script.extend(choices);
        script.extend(number.to_le_bytes());
    }
    script
}

/// Calls everything that callees serve who behave, and checks what it gets.
fn good(steps: &[String]) -> Vec<u8> {
    let mut lines = vec![("makers", [0; 3], 0)];
    let mut call = |name, choices, number, gives| {
        lines.push(("clear", [0; 3], 0));
        lines.push((name, choices, number));
        lines.push(("expect", [0; 3], gives));
    };
    for new in ["all.new", "all.new", "each.new", "each.new"] {
        call(new, [0; 3], 0, 100);
    }
    call("all.lend", [0, 1, 0], 0, 2);
    call("each.lend", [0, 1, 0], 0, 2);
    call("all.swap", [2, 0, 0], 0, 202);
    call("each.swap", [2, 0, 0], 0, 202);
    call("all.mix", [0, 1, 0], 0, 300);
    call("each.mix", [0, 1, 0], 0, 300);
    call("all.bytes", [0; 3], 5000, 5000);
    call("each.bytes", [0; 3], 5000, 5000);
    call("all.words", [0; 3], 100, 300);
    lines.extend([("buffer", [0; 3], 10), ("buffer", [0; 3], 10)]);
    let mut call = |name, choices, number, gives| {
        lines.push(("clear", [0; 3], 0));
        lines.push((name, choices, number));
        lines.push(("expect", [0; 3], gives));
    };
    call("all.pass", [0, 1, 0], 0, 300);
    call("each.pass", [0, 1, 0], 0, 300);
    lines.extend([
        ("all.open", [0; 3], 0),
        // 300 bytes, and it goes on.
        ("read", [0; 3], 300),
        ("expect", [0; 3], 300 << 4),
        ("read", [0; 3], 1000),
        ("expect", [0; 3], 700 << 4),
        ("read", [0; 3], 1000),
        ("expect", [0; 3], 1),
        ("drop-reader", [0; 3], 0),
        ("read-end", [0; 3], 0),
        ("expect", [0; 3], 0),
        ("all.keep", [0; 3], 0),
        ("each.keep", [0; 3], 0),
    ]);
    written(steps, &lines)
}

/// Tells what case it was, if the test ends in the middle of it.
struct Tells<'a>(&'a Kinds, &'a Case);

impl Drop for Tells<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let Tells(kinds, case) = self;
        for (name, kind, script) in [
            ("caller", &kinds.caller, &case.caller),
            ("middle", &kinds.middle, &case.middle),
            ("plain", &kinds.plain, &case.plain),
        ] {
            eprintln!("{name}:");
            for step in script.chunks(STEP) {
                let number = u16::from_le_bytes([step[4], step[5]]);
                eprintln!("  {} {:?} {number}", kind.steps[step[0] as usize], &step[1..4]);
            }
        }
    }
}

#[test]
fn links_stand_whatever_components_do() {
    const { assert!(CALLER * STEP <= LONGEST && CALLEE * STEP <= LONGEST) };
    let kinds = Arc::new(Kinds::new());
    let good = good(&kinds.caller.steps);
    let ends = Arc::new(AtomicUsize::new(0));
    cases(CASES, |mut random| {
        let case = Case {
            caller: script(&mut random, &kinds.caller.steps, CALLER),
            middle: script(&mut random, &kinds.middle.steps, CALLEE),
            plain: script(&mut random, &kinds.plain.steps, CALLEE),
        };
        let _tells = Tells(&kinds, &case);
        let (kinds, case, good, ends) = (kinds.clone(), case.clone(), good.clone(), ends.clone());
        let tried = run(|scheduler| async move {
            if try_case(&kinds, &scheduler, case, &good).await? {
                ends.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });
        tried.unwrap();
    });
    let ends = ends.load(Ordering::Relaxed);
    println!("{ends} times, the caller came to its end");
    // Else, they do not do much.
    assert!(ends > 0);
}
