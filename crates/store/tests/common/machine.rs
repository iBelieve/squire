//! A machine for the tests of the libraries that use disks: it runs a Squire
//! app, compiled here, with a disk in memory, and keeps what the app did.
//! Each test file has its app in the folder it calls `PROGRAM`.

// Each test file uses some of it.
#![allow(dead_code)]

use squire_engine::Tier;
use squire_store::SECTOR_SIZE;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Engine, StoreLimits, StoreLimitsBuilder};

/// A change to a disk.
#[derive(Clone)]
pub enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

impl Op {
    /// Do it to `disk`.
    pub fn apply(&self, disk: &mut Arc<Vec<u8>>) {
        if let Op::Write(sector, data) = self {
            let at = *sector as usize * SECTOR_SIZE;
            Arc::make_mut(disk)[at..at + data.len()].copy_from_slice(data);
        }
    }
}

/// The disk the program runs on.
#[derive(Default)]
pub struct Machine {
    pub data: Arc<Vec<u8>>,
    /// The sectors it read, and what it wrote, in order.
    pub reads: BTreeSet<u64>,
    pub log: Vec<Op>,
    /// How many more writes and flushes succeed, if not all.
    pub fail_after: Option<usize>,
    /// What it printed, a line each, and how long the log was then.
    pub lines: Vec<(String, usize)>,
}

impl Machine {
    pub fn on(data: &Arc<Vec<u8>>) -> Machine {
        Machine {
            data: data.clone(),
            ..Machine::default()
        }
    }

    pub fn printed(&self) -> Vec<String> {
        self.lines.iter().map(|(line, _)| line.clone()).collect()
    }

    /// Note a write or a flush, unless the disk fails.
    fn change(&mut self, op: Op) -> Result<(), String> {
        match &mut self.fail_after {
            Some(0) => return Err("the disk failed".into()),
            Some(n) => *n -= 1,
            None => {}
        }
        if let Op::Write(sector, data) = &op {
            let at = *sector as usize * SECTOR_SIZE;
            assert!(data.len().is_multiple_of(SECTOR_SIZE), "a write of whole sectors");
            assert!((1..=128).contains(&(data.len() / SECTOR_SIZE)), "a write's size");
            assert!(at + data.len() <= self.data.len(), "a write past the disk's end");
        }
        op.apply(&mut self.data);
        self.log.push(op);
        Ok(())
    }
}

/// The memory of an app: `APP_MEMORY` of `crates/runtime`.
const MEMORY: usize = 64 << 20;

/// More than any run here takes: running out is a loop without end.
const FUEL: u64 = 200_000_000_000;

pub fn program() -> &'static (Engine, Component) {
    static PROGRAM: OnceLock<(Engine, Component)> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = lang::package::Source::load(&root.join(crate::PROGRAM)).unwrap();
        let wasm = lang::wit::component(source, &root.join("../../wit")).unwrap();
        // As on the device, plus fuel.
        let mut config = Tier::Optimized.config(None).unwrap();
        config.consume_fuel(true);
        let engine = Engine::new(&config).unwrap();
        let component = Component::new(&engine, wasm).unwrap();
        (engine, component)
    })
}

/// Run the program on `machine` with `args`: gives the error it ends with,
/// if any. Fails if it traps.
pub fn run(machine: &mut Machine, args: &[&str], what: &str) -> Result<(), String> {
    let (engine, component) = program();
    let shared = Arc::new(Mutex::new(std::mem::take(machine)));
    let mut linker = Linker::<StoreLimits>::new(engine);
    let host = shared.clone();
    linker
        .instance("squire:console/console@0.1.0")
        .unwrap()
        .func_new("print", move |_, _, params, _| {
            let Val::String(line) = &params[0] else {
                panic!("a string")
            };
            let mut host = host.lock().unwrap();
            let at = host.log.len();
            host.lines.push((line.clone(), at));
            Ok(())
        })
        .unwrap();
    let mut device = linker.instance("squire:block/block-device@0.1.0").unwrap();
    let sectors = (shared.lock().unwrap().data.len() / SECTOR_SIZE) as u64;
    let done = |result: Result<Option<Val>, String>| {
        Val::Result(match result {
            Ok(value) => Ok(value.map(Box::new)),
            Err(e) => Err(Some(Box::new(Val::String(e)))),
        })
    };
    device
        .func_new("sectors", move |_, _, _, results| {
            results[0] = done(Ok(Some(Val::U64(sectors))));
            Ok(())
        })
        .unwrap();
    let host = shared.clone();
    device
        .func_new("read", move |_, _, params, results| {
            let (Val::U64(sector), Val::U32(count)) = (&params[0], &params[1]) else {
                panic!("a sector and a count")
            };
            // The library has to check what it asks for, even when the
            // disk's structures say otherwise.
            assert!((1..=128).contains(count), "a read of {count} sectors");
            let end = sector + u64::from(*count);
            assert!(end <= sectors, "a read past the disk's end");
            let mut host = host.lock().unwrap();
            host.reads.extend(*sector..end);
            let part = &host.data[*sector as usize * SECTOR_SIZE..end as usize * SECTOR_SIZE];
            let part = Val::List(part.iter().map(|&b| Val::U8(b)).collect());
            results[0] = done(Ok(Some(part)));
            Ok(())
        })
        .unwrap();
    let host = shared.clone();
    device
        .func_new("write", move |_, _, params, results| {
            let (Val::U64(sector), Val::PackedList(data)) = (&params[0], &params[1]) else {
                panic!("a sector and bytes")
            };
            let byte = |b| match b {
                Val::U8(b) => b,
                other => panic!("a byte, not {other:?}"),
            };
            let op = Op::Write(*sector, data.iter().map(byte).collect());
            results[0] = done(host.lock().unwrap().change(op).map(|()| None));
            Ok(())
        })
        .unwrap();
    let host = shared.clone();
    device
        .func_new("flush", move |_, _, _, results| {
            results[0] = done(host.lock().unwrap().change(Op::Flush).map(|()| None));
            Ok(())
        })
        .unwrap();
    linker.define_unknown_imports_as_traps(component).unwrap();

    let limits = StoreLimitsBuilder::new().memory_size(MEMORY).build();
    let mut store = wasmtime::Store::new(engine, limits);
    store.limiter(|limits| limits);
    store.set_fuel(FUEL).unwrap();
    // Nothing moves the engine's epoch on.
    store.set_epoch_deadline(1);
    let args = ["program"].iter().chain(args);
    let args = Val::List(args.map(|a| Val::String(a.to_string())).collect());
    let mut out = [Val::Bool(false)];
    let ran = ready(async {
        let instance = linker.instantiate_async(&mut store, component).await?;
        let run = instance.get_func(&mut store, "run").expect("its run");
        run.call_async(&mut store, &[args], &mut out).await
    });
    *machine = std::mem::take(&mut *shared.lock().unwrap());
    if let Err(e) = ran {
        panic!(
            "{what}: the program trapped: {e:?}\n{}",
            machine.printed().join("\n")
        );
    }
    match &out[0] {
        Val::Result(Ok(_)) => Ok(()),
        Val::Result(Err(Some(e))) => match &**e {
            Val::String(e) => Err(e.clone()),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// What `future` gives: nothing here waits on anything outside, so polling
/// it again finishes it.
pub fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    for _ in 0..1_000_000 {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
    }
    panic!("it waits")
}

/// What the program prints with `args`, which only read `disk`, and the
/// error it ends with.
pub fn read(disk: &Arc<Vec<u8>>, args: &[&str], what: &str) -> (Vec<String>, Result<(), String>) {
    let mut machine = Machine::on(disk);
    let result = run(&mut machine, args, what);
    (machine.printed(), result)
}

/// Run a tool, which should exit with one of `codes`.
pub fn tool(command: &mut Command, codes: &[i32]) {
    let out = command.output().unwrap();
    assert!(
        out.status.code().is_some_and(|c| codes.contains(&c)),
        "{command:?}:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The disks that a crash could leave of `disk` while `log` is done to it:
/// for each flush, with none, all and some of the writes before it, and
/// how much of the log was surely done.
pub fn crashes(disk: &Arc<Vec<u8>>, log: &[Op], rng: &mut Rng) -> Vec<(Arc<Vec<u8>>, usize)> {
    let mut all = Vec::new();
    let mut now = disk.clone();
    let mut start = 0;
    while start < log.len() {
        let len = log[start..]
            .iter()
            .take_while(|op| matches!(op, Op::Write(..)))
            .count();
        all.push((now.clone(), start));
        // A disk may tear a write between its blocks.
        let mut some = now.clone();
        for op in &log[start..start + len] {
            let Op::Write(sector, data) = op else { continue };
            for (i, part) in data.chunks(4096).enumerate() {
                let at = *sector as usize * SECTOR_SIZE + i * 4096;
                Arc::make_mut(&mut now)[at..at + part.len()].copy_from_slice(part);
                if rng.below(2) == 0 {
                    Arc::make_mut(&mut some)[at..at + part.len()].copy_from_slice(part);
                }
            }
        }
        if len > 0 {
            all.push((some, start));
        }
        start += len + 1;
    }
    all.push((now, log.len()));
    all
}

/// Change up to 20 bytes of `disk`, in some of `sectors`.
pub fn damage(disk: &mut [u8], sectors: &[u64], rng: &mut Rng) {
    for _ in 0..1 + rng.below(20) {
        // Bytes that are not zero matter more often.
        for _ in 0..50 {
            let sector = sectors[rng.below(sectors.len())] as usize;
            let at = sector * SECTOR_SIZE + rng.below(SECTOR_SIZE);
            if disk[at] != 0 || rng.below(50) == 0 {
                disk[at] = [0, 1, 0x7f, 0xff, rng.below(256) as u8][rng.below(5)];
                break;
            }
        }
    }
}

/// Xorshift: numbers that look random, the same every time.
pub struct Rng(pub u64);

impl Rng {
    pub fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }
}
