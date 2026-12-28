//! The prover on several threads.
//!
//! It follows each function by itself (`lang/parser/prove.sq`), which takes most of the time of
//! a release build. So where that takes long, more threads help: each has a checker of its own,
//! which is given what the first one was, and they share out the functions. What comes out is the
//! same as from one thread, whoever follows what.

use super::{Checker, Component, ResourceAny, Running, Store, start, wire};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The most threads: each takes as much memory as the first.
const THREADS: usize = 4;

/// Something that a checker was given which changes what it knows.
pub enum Input {
    Code {
        source: String,
        line: u32,
        waits: Option<Vec<bool>>,
    },
    Read {
        sources: wire::Sources,
        world: Vec<String>,
        tests: bool,
        reader: String,
    },
    Files {
        world: Option<wire::World>,
        all: bool,
    },
    Build {
        files: Vec<wire::Embedded>,
        notes_ways: bool,
    },
    Undo,
    Fork,
}

/// All that a checker was given.
#[derive(Clone, Default)]
pub struct Inputs {
    all: Vec<Arc<Input>>,
    /// How long it took to take them in.
    took: Duration,
    /// Whether it was given something else too, as a REPL's is.
    has_others: bool,
}

impl Inputs {
    pub fn add(&mut self, input: Input, took: Duration) {
        self.all.push(Arc::new(input));
        self.took += took;
    }

    pub fn add_other(&mut self) {
        self.has_others = true;
    }
}

/// What was found in a piece of the code, by its place in the round.
type Found = (usize, Option<wire::Followed>);

/// The pieces of code to follow, which the threads take one by one.
#[derive(Default)]
struct Pieces {
    round: Mutex<Round>,
    /// There are more, or no more will come.
    changed: Condvar,
}

#[derive(Default)]
struct Round {
    pieces: Vec<i64>,
    /// How many of them are taken.
    taken: usize,
    broken: Vec<(String, i64)>,
    is_last: bool,
}

impl Round {
    fn take(&mut self) -> Option<(usize, wire::Round)> {
        let at = self.taken;
        let piece = *self.pieces.get(at)?;
        self.taken += 1;
        let broken = self.broken.clone();
        Some((
            at,
            wire::Round {
                pieces: vec![piece],
                broken,
            },
        ))
    }
}

impl Pieces {
    fn change(&self, change: impl FnOnce(&mut Round)) {
        change(&mut self.round.lock().expect("no thread fails with it"));
        self.changed.notify_all();
    }

    /// The next one, if there is one left now.
    fn take(&self) -> Option<(usize, wire::Round)> {
        self.round.lock().expect("no thread fails with it").take()
    }

    /// The next one, once there is one, or none if no more will come.
    fn wait(&self) -> Option<(usize, wire::Round)> {
        let round = self.round.lock().expect("no thread fails with it");
        let mut round = self
            .changed
            .wait_while(round, |round| !round.is_last && round.taken == round.pieces.len())
            .expect("no thread fails with it");
        round.take()
    }

    fn is_done(&self) -> bool {
        self.round.lock().expect("no thread fails with it").is_last
    }
}

/// Tells the other threads that they are done, also if this one fails.
struct Finish(Arc<Pieces>);

impl Drop for Finish {
    fn drop(&mut self) {
        self.0.change(|round| {
            round.pieces.clear();
            round.taken = 0;
            round.is_last = true;
        });
    }
}

/// What `checker`'s prover finds.
pub fn prove(checker: &Checker, asked: &wire::Asked) -> Result<wire::Findings, String> {
    let mut next = checker.run(|checker, store, this| checker.call_to_follow(store, this, asked))?;
    let pieces = Finish(Arc::default());
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(THREADS));
    let (sender, results) = channel();
    // A REPL's program is not worth more threads.
    let mut sender = (!checker.inputs.borrow().has_others).then_some(sender);
    while !next.pieces.is_empty() {
        let count = next.pieces.len();
        pieces.0.change(|round| {
            *round = Round {
                pieces: next.pieces,
                taken: 0,
                broken: next.broken,
                is_last: false,
            }
        });
        let mut found = vec![None; count];
        let (mut own, mut others) = (0, 0);
        let began = Instant::now();
        while let Some((at, piece)) = pieces.0.take() {
            found[at] = follow(checker, &piece);
            own += 1;
            let left = began.elapsed().mul_f64((count - at - 1) as f64 / f64::from(own));
            // Another thread has to take in the inputs before it helps.
            if left > checker.inputs.borrow().took
                && let Some(sender) = sender.take()
            {
                for _ in 1..threads {
                    help(checker, asked.clone(), &pieces.0, sender.clone());
                }
            }
        }
        while own + others < count as u32 {
            let (at, one) = results.recv().expect("whoever took a piece gives it back");
            found[at] = one;
            others += 1;
        }
        next = checker.run(|checker, store, this| checker.call_followed(store, this, &found));
    }
    drop(pieces);
    checker.run(|checker, store, this| checker.call_prove(store, this, asked))
}

fn follow(checker: &Checker, piece: &wire::Round) -> Option<wire::Followed> {
    checker
        .run(|checker, store, this| checker.call_follow(store, this, piece))
        .pop()
        .flatten()
}

/// Start a thread that takes some of `pieces` too.
fn help(checker: &Checker, asked: wire::Asked, pieces: &Arc<Pieces>, sender: Sender<Found>) {
    /// Gives back a piece, also if following it fails: then the first thread does.
    struct Taken<'a> {
        at: usize,
        found: Option<wire::Followed>,
        sender: &'a Sender<Found>,
    }

    impl Drop for Taken<'_> {
        fn drop(&mut self) {
            // Nobody waits for it if the first thread failed.
            let _ = self.sender.send((self.at, self.found.take()));
        }
    }

    let parser = checker.shared.borrow().parser.clone();
    let inputs = checker.inputs.borrow().all.clone();
    let pieces = pieces.clone();
    let help = move || -> wasmtime::Result<()> {
        let mut helper = Helper::new(&parser)?;
        for input in &inputs {
            // It is too late to help.
            if pieces.is_done() {
                return Ok(());
            }
            helper.give(input)?;
        }
        let _ = helper.run(|checker, store, this| checker.call_to_follow(store, this, &asked))?;
        while let Some((at, piece)) = pieces.wait() {
            let mut taken = Taken {
                at,
                found: None,
                sender: &sender,
            };
            let mut found = helper.run(|checker, store, this| checker.call_follow(store, this, &piece))?;
            taken.found = found.pop().flatten();
        }
        Ok(())
    };
    // The others do its part if it does not start or fails, as for want of memory.
    let _ = std::thread::Builder::new()
        .stack_size(crate::STACK_SIZE)
        .spawn(help);
}

/// The checker of a thread that helps. If that fails, the program goes on.
struct Helper {
    running: Running,
    checker: ResourceAny,
}

impl Helper {
    fn new(parser: &Component) -> wasmtime::Result<Helper> {
        let mut running = start(parser)?;
        let syntax = running.front.squire_parser_syntax();
        let checker = syntax.checker().call_constructor(&mut running.store)?;
        Ok(Helper { running, checker })
    }

    fn run<T>(
        &mut self,
        call: impl FnOnce(&wire::GuestChecker, &mut Store<()>, ResourceAny) -> wasmtime::Result<T>,
    ) -> wasmtime::Result<T> {
        let Running { front, store, .. } = &mut self.running;
        call(&front.squire_parser_syntax().checker(), store, self.checker)
    }

    /// Give it what the first checker was given. What it says of that is known.
    fn give(&mut self, input: &Input) -> wasmtime::Result<()> {
        let mut fork = None;
        self.run(|checker, store, this| {
            match input {
                Input::Code { source, line, waits } => {
                    let _ = checker.call_code(store, this, source, *line, waits.as_deref())?;
                }
                Input::Read {
                    sources,
                    world,
                    tests,
                    reader,
                } => {
                    let _ = checker.call_read(store, this, sources, world, *tests, reader)?;
                }
                Input::Files { world, all } => {
                    let _ = checker.call_files(store, this, world.as_ref(), *all)?;
                }
                Input::Build { files, notes_ways } => {
                    let _ = checker.call_build(store, this, files, *notes_ways)?;
                }
                Input::Undo => checker.call_undo(store, this)?,
                Input::Fork => fork = Some(checker.call_fork(store, this)?),
            }
            Ok(())
        })?;
        if let Some(fork) = fork {
            self.checker.resource_drop(&mut self.running.store)?;
            self.checker = fork;
        }
        Ok(())
    }
}
