//! A program written in Squire, compiled here and run on a disk that this
//! has in memory.

use squire_engine::Tier;
use squire_store::SECTOR_SIZE;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use wasmtime::Engine;
use wasmtime::component::{Component, Linker, Val};

/// A change to a disk.
#[derive(Clone)]
pub enum Op {
    Write(u64, Vec<u8>),
    Flush,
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
            Arc::make_mut(&mut self.data)[at..at + data.len()].copy_from_slice(data);
        }
        self.log.push(op);
        Ok(())
    }
}

/// More than any run here takes: running out is a loop without end.
const FUEL: u64 = 200_000_000_000;

/// A Squire app that is a package in the tests' folder.
pub struct Program {
    engine: Engine,
    component: Component,
}

impl Program {
    /// Compile the package in `folder`, from this crate's.
    pub fn load(folder: &str) -> Program {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = lang::package::Source::load(&root.join(folder)).unwrap();
        let wasm = lang::wit::component(source, &root.join("../../wit")).unwrap();
        // As on the device, plus fuel.
        let mut config = Tier::Optimized.config(None).unwrap();
        config.consume_fuel(true);
        let engine = Engine::new(&config).unwrap();
        let component = Component::new(&engine, wasm).unwrap();
        Program { engine, component }
    }

    /// Run it on `machine` with `args`: gives the error it ends with, if
    /// any. Fails if it traps.
    pub fn run(&self, machine: &mut Machine, args: &[&str], what: &str) -> Result<(), String> {
        let Program { engine, component } = self;
        let shared = Arc::new(Mutex::new(std::mem::take(machine)));
        let mut linker = Linker::<()>::new(engine);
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

        let mut store = wasmtime::Store::new(engine, ());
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
}

/// What `future` gives: nothing here waits on anything outside, so polling
/// it again finishes it.
fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    for _ in 0..1_000_000 {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
    }
    panic!("it waits")
}
