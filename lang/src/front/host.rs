//! The part of the compiler written in Squire in this process, run by
//! Wasmtime.
//!
//! The seed (`lang/parser/seed.wasm`) is that part as an earlier compiler
//! compiled it. If its source has changed since, the seed's only use is to
//! compile it: everything else then goes through what that gives. So a change
//! to that part needs no new seed, unless its own source uses something the
//! seed cannot read, or how it writes what it gives (`lang/parser/wire.sq`)
//! changes. `tools/seed.sh` makes one.

use super::{Encoded, Problem, Purity, Refusal, Sources, World};
use crate::compile::Profile;
use crate::lexer::{Pos, SyntaxError};
use crate::package::Source;
use proving::{Input, Inputs};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use wasmtime::component::{Component, Linker, ResourceAny};
use wasmtime::{Config, Engine, Store};

wasmtime::component::bindgen!({
    inline: "
        package squire:front;

        world front {
          export squire:parser/syntax@0.1.0;
        }
    ",
    path: ["../wit/gen/squire-parser.wit"],
    additional_derives: [PartialEq],
});

mod proving;

pub use exports::squire::parser::syntax as wire;

super::from_wire!(wire);

/// The seed.
const SEED: &[u8] = include_bytes!("../../parser/seed.wasm");
/// What the seed was made from (`tools/seed.sh`).
const MADE_FROM: &str = include_str!("../../parser/seed.txt");
/// The files of `lang/parser`, by name, without its tests.
const FILES: &[(&str, &str)] = &[
    ("abi.sq", include_str!("../../parser/abi.sq")),
    ("apart.sq", include_str!("../../parser/apart.sq")),
    ("api.sq", include_str!("../../parser/api.sq")),
    ("api_contracts.sq", include_str!("../../parser/api_contracts.sq")),
    ("args.sq", include_str!("../../parser/args.sq")),
    ("as_code.sq", include_str!("../../parser/as_code.sq")),
    ("auto_traits.sq", include_str!("../../parser/auto_traits.sq")),
    ("bits.sq", include_str!("../../parser/bits.sq")),
    ("blocks.sq", include_str!("../../parser/blocks.sq")),
    ("borrowing.sq", include_str!("../../parser/borrowing.sq")),
    ("boxes.sq", include_str!("../../parser/boxes.sq")),
    ("builder.sq", include_str!("../../parser/builder.sq")),
    ("builtin_code.sq", include_str!("../../parser/builtin_code.sq")),
    ("builtins.sq", include_str!("../../parser/builtins.sq")),
    ("calling.sq", include_str!("../../parser/calling.sq")),
    ("calls.sq", include_str!("../../parser/calls.sq")),
    ("changes.sq", include_str!("../../parser/changes.sq")),
    ("checker.sq", include_str!("../../parser/checker.sq")),
    ("checking.sq", include_str!("../../parser/checking.sq")),
    ("claims.sq", include_str!("../../parser/claims.sq")),
    ("codes.sq", include_str!("../../parser/codes.sq")),
    ("comparing.sq", include_str!("../../parser/comparing.sq")),
    ("compiler.sq", include_str!("../../parser/compiler.sq")),
    ("compiling.sq", include_str!("../../parser/compiling.sq")),
    ("comptime.sq", include_str!("../../parser/comptime.sq")),
    ("concrete.sq", include_str!("../../parser/concrete.sq")),
    (
        "const_patterns.sq",
        include_str!("../../parser/const_patterns.sq"),
    ),
    ("constants.sq", include_str!("../../parser/constants.sq")),
    ("consts.sq", include_str!("../../parser/consts.sq")),
    ("covers.sq", include_str!("../../parser/covers.sq")),
    ("crossing.sq", include_str!("../../parser/crossing.sq")),
    (
        "crossing_streams.sq",
        include_str!("../../parser/crossing_streams.sq"),
    ),
    ("data_files.sq", include_str!("../../parser/data_files.sq")),
    ("defers.sq", include_str!("../../parser/defers.sq")),
    ("define.sq", include_str!("../../parser/define.sq")),
    ("defs.sq", include_str!("../../parser/defs.sq")),
    ("does.sq", include_str!("../../parser/does.sq")),
    ("dropping.sq", include_str!("../../parser/dropping.sq")),
    ("dupes.sq", include_str!("../../parser/dupes.sq")),
    ("effects.sq", include_str!("../../parser/effects.sq")),
    ("expand.sq", include_str!("../../parser/expand.sq")),
    ("exprs.sq", include_str!("../../parser/exprs.sq")),
    ("fakes.sq", include_str!("../../parser/fakes.sq")),
    ("fix.sq", include_str!("../../parser/fix.sq")),
    ("fixed.sq", include_str!("../../parser/fixed.sq")),
    ("flow.sq", include_str!("../../parser/flow.sq")),
    ("frames.sq", include_str!("../../parser/frames.sq")),
    ("functions.sq", include_str!("../../parser/functions.sq")),
    ("gen.sq", include_str!("../../parser/gen.sq")),
    ("generic.sq", include_str!("../../parser/generic.sq")),
    ("handles.sq", include_str!("../../parser/handles.sq")),
    ("header.sq", include_str!("../../parser/header.sq")),
    ("impls.sq", include_str!("../../parser/impls.sq")),
    ("in_place.sq", include_str!("../../parser/in_place.sq")),
    ("ints.sq", include_str!("../../parser/ints.sq")),
    ("items.sq", include_str!("../../parser/items.sq")),
    ("iters.sq", include_str!("../../parser/iters.sq")),
    ("joining.sq", include_str!("../../parser/joining.sq")),
    ("known.sq", include_str!("../../parser/known.sq")),
    ("layout.sq", include_str!("../../parser/layout.sq")),
    ("lending.sq", include_str!("../../parser/lending.sq")),
    ("lexer.sq", include_str!("../../parser/lexer.sq")),
    ("lifting.sq", include_str!("../../parser/lifting.sq")),
    ("lists.sq", include_str!("../../parser/lists.sq")),
    ("lists_handed.sq", include_str!("../../parser/lists_handed.sq")),
    ("literals.sq", include_str!("../../parser/literals.sq")),
    ("loans.sq", include_str!("../../parser/loans.sq")),
    ("lookup.sq", include_str!("../../parser/lookup.sq")),
    ("loops.sq", include_str!("../../parser/loops.sq")),
    ("lowering.sq", include_str!("../../parser/lowering.sq")),
    ("made.sq", include_str!("../../parser/made.sq")),
    ("main.sq", include_str!("../../parser/main.sq")),
    ("making.sq", include_str!("../../parser/making.sq")),
    ("matching.sq", include_str!("../../parser/matching.sq")),
    ("module.sq", include_str!("../../parser/module.sq")),
    ("names.sq", include_str!("../../parser/names.sq")),
    ("notes.sq", include_str!("../../parser/notes.sq")),
    ("numbering.sq", include_str!("../../parser/numbering.sq")),
    ("numbers.sq", include_str!("../../parser/numbers.sq")),
    ("ops.sq", include_str!("../../parser/ops.sq")),
    ("own.sq", include_str!("../../parser/own.sq")),
    ("own_code.sq", include_str!("../../parser/own_code.sq")),
    ("package.sq", include_str!("../../parser/package.sq")),
    ("package.sqd", include_str!("../../parser/package.sqd")),
    ("parser.sq", include_str!("../../parser/parser.sq")),
    ("patterns.sq", include_str!("../../parser/patterns.sq")),
    ("places.sq", include_str!("../../parser/places.sq")),
    ("printing.sq", include_str!("../../parser/printing.sq")),
    ("program.sq", include_str!("../../parser/program.sq")),
    ("program_code.sq", include_str!("../../parser/program_code.sq")),
    ("promises.sq", include_str!("../../parser/promises.sq")),
    ("property.sq", include_str!("../../parser/property.sq")),
    ("prove.sq", include_str!("../../parser/prove.sq")),
    (
        "prove_builtins.sq",
        include_str!("../../parser/prove_builtins.sq"),
    ),
    ("prove_calls.sq", include_str!("../../parser/prove_calls.sq")),
    ("prove_changes.sq", include_str!("../../parser/prove_changes.sq")),
    ("prove_exprs.sq", include_str!("../../parser/prove_exprs.sq")),
    ("prove_fact.sq", include_str!("../../parser/prove_fact.sq")),
    ("prove_found.sq", include_str!("../../parser/prove_found.sq")),
    ("prove_fresh.sq", include_str!("../../parser/prove_fresh.sq")),
    ("prove_given.sq", include_str!("../../parser/prove_given.sq")),
    ("prove_join.sq", include_str!("../../parser/prove_join.sq")),
    ("prove_loops.sq", include_str!("../../parser/prove_loops.sq")),
    ("prove_math.sq", include_str!("../../parser/prove_math.sq")),
    ("prove_nodes.sq", include_str!("../../parser/prove_nodes.sq")),
    ("prove_number.sq", include_str!("../../parser/prove_number.sq")),
    ("prove_places.sq", include_str!("../../parser/prove_places.sq")),
    ("prove_program.sq", include_str!("../../parser/prove_program.sq")),
    ("prove_rows.sq", include_str!("../../parser/prove_rows.sq")),
    ("prove_rules.sq", include_str!("../../parser/prove_rules.sq")),
    ("prove_scan.sq", include_str!("../../parser/prove_scan.sq")),
    ("prove_solver.sq", include_str!("../../parser/prove_solver.sq")),
    ("prove_state.sq", include_str!("../../parser/prove_state.sq")),
    ("prove_stmts.sq", include_str!("../../parser/prove_stmts.sq")),
    ("prove_suiting.sq", include_str!("../../parser/prove_suiting.sq")),
    ("prove_sum.sq", include_str!("../../parser/prove_sum.sq")),
    ("prove_table.sq", include_str!("../../parser/prove_table.sq")),
    ("prove_value.sq", include_str!("../../parser/prove_value.sq")),
    ("prove_walk.sq", include_str!("../../parser/prove_walk.sq")),
    ("purity.sq", include_str!("../../parser/purity.sq")),
    ("qualified.sq", include_str!("../../parser/qualified.sq")),
    ("records.sq", include_str!("../../parser/records.sq")),
    ("refined.sq", include_str!("../../parser/refined.sq")),
    ("reflect.sq", include_str!("../../parser/reflect.sq")),
    ("risk.sq", include_str!("../../parser/risk.sq")),
    ("rules.sq", include_str!("../../parser/rules.sq")),
    ("run_builtins.sq", include_str!("../../parser/run_builtins.sq")),
    ("run_code.sq", include_str!("../../parser/run_code.sq")),
    ("run_compare.sq", include_str!("../../parser/run_compare.sq")),
    ("run_data.sq", include_str!("../../parser/run_data.sq")),
    ("run_hoist.sq", include_str!("../../parser/run_hoist.sq")),
    ("run_ints.sq", include_str!("../../parser/run_ints.sq")),
    ("run_limits.sq", include_str!("../../parser/run_limits.sq")),
    ("run_machine.sq", include_str!("../../parser/run_machine.sq")),
    ("run_owners.sq", include_str!("../../parser/run_owners.sq")),
    ("run_plan.sq", include_str!("../../parser/run_plan.sq")),
    (
        "run_plan_calls.sq",
        include_str!("../../parser/run_plan_calls.sq"),
    ),
    ("run_plan_flow.sq", include_str!("../../parser/run_plan_flow.sq")),
    (
        "run_plan_patterns.sq",
        include_str!("../../parser/run_plan_patterns.sq"),
    ),
    (
        "run_plan_values.sq",
        include_str!("../../parser/run_plan_values.sq"),
    ),
    ("run_session.sq", include_str!("../../parser/run_session.sq")),
    ("run_state.sq", include_str!("../../parser/run_state.sq")),
    ("run_stops.sq", include_str!("../../parser/run_stops.sq")),
    ("run_tasks.sq", include_str!("../../parser/run_tasks.sq")),
    ("run_text.sq", include_str!("../../parser/run_text.sq")),
    ("run_value.sq", include_str!("../../parser/run_value.sq")),
    ("scope.sq", include_str!("../../parser/scope.sq")),
    ("secret_code.sq", include_str!("../../parser/secret_code.sq")),
    ("secrets.sq", include_str!("../../parser/secrets.sq")),
    ("shapes.sq", include_str!("../../parser/shapes.sq")),
    ("sharing.sq", include_str!("../../parser/sharing.sq")),
    ("sites.sq", include_str!("../../parser/sites.sq")),
    ("split.sq", include_str!("../../parser/split.sq")),
    ("start.sq", include_str!("../../parser/start.sq")),
    ("started.sq", include_str!("../../parser/started.sq")),
    ("stays.sq", include_str!("../../parser/stays.sq")),
    ("steps.sq", include_str!("../../parser/steps.sq")),
    ("stmts.sq", include_str!("../../parser/stmts.sq")),
    ("streams.sq", include_str!("../../parser/streams.sq")),
    ("structs.sq", include_str!("../../parser/structs.sq")),
    ("tables.sq", include_str!("../../parser/tables.sq")),
    ("tasks.sq", include_str!("../../parser/tasks.sq")),
    ("things.sq", include_str!("../../parser/things.sq")),
    ("tidy.sq", include_str!("../../parser/tidy.sq")),
    ("timed.sq", include_str!("../../parser/timed.sq")),
    ("tree.sq", include_str!("../../parser/tree.sq")),
    ("types.sq", include_str!("../../parser/types.sq")),
    ("unboxing.sq", include_str!("../../parser/unboxing.sq")),
    ("unknowns.sq", include_str!("../../parser/unknowns.sq")),
    ("unused.sq", include_str!("../../parser/unused.sq")),
    ("value_code.sq", include_str!("../../parser/value_code.sq")),
    ("values.sq", include_str!("../../parser/values.sq")),
    ("vars_given.sq", include_str!("../../parser/vars_given.sq")),
    ("walk.sq", include_str!("../../parser/walk.sq")),
    ("webs.sq", include_str!("../../parser/webs.sq")),
    ("whole.sq", include_str!("../../parser/whole.sq")),
    ("wire.sq", include_str!("../../parser/wire.sq")),
    ("wire_checked.sq", include_str!("../../parser/wire_checked.sq")),
    ("world_code.sq", include_str!("../../parser/world_code.sq")),
    ("written.sq", include_str!("../../parser/written.sq")),
];

/// How large the heap of the parser and the checker starts, in bytes. One that starts small is
/// collected many times as it grows, which took a fifth of the time to check a package. Memory
/// that is never used costs nothing: half of it is in use at a time, and most programs need less.
const HEAP: u64 = 768 << 20;
/// The world every package's own is made from.
const CONSOLE: &str = include_str!("../../../wit/console.wit");

struct Running {
    /// What runs in the store.
    parser: Component,
    store: Store<()>,
    front: Front,
}

/// One that a checker in it keeps too.
type Shared = Rc<RefCell<Running>>;

thread_local! {
    /// This thread's lexer and parser.
    static RUNNING: RefCell<Option<Shared>> = const { RefCell::new(None) };
    /// Whether this thread is compiling them, and so uses the seed.
    static SEEDING: Cell<bool> = const { Cell::new(false) };
}

fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut config = Config::new();
        config.wasm_gc(true);
        config.wasm_function_references(true);
        config.wasm_exceptions(true);
        config.wasm_multibyte_array_access(true);
        // As for the code that runs on the device (`squire_engine`): neither null
        // checks, nor calls that pass on the instance's context.
        config.gc_heap_null_guard(true);
        config.pinned_vmctx(true);
        config.wasm_tail_call(false);
        config.gc_heap_initial_size(HEAP);
        Engine::new(&config).expect("Wasmtime runs what Squire compiles to")
    })
}

fn load(wasm: &[u8]) -> Component {
    Component::new(engine(), wasm).expect("the parser is a component")
}

/// [`current`]'s native code, kept from an earlier run of this program in a
/// file next to it: compiling the parser takes a good part of a second, which
/// each command and each test would take. The file starts with which build of
/// the program wrote it, and counts only if it is the program's owner's, who alone can write it.
mod kept {
    use super::*;
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::PathBuf;

    struct Place {
        file: PathBuf,
        /// What the file starts with if this build wrote it.
        build: String,
        owner: u32,
    }

    fn place() -> Option<Place> {
        let program = std::env::current_exe().ok()?;
        let built = fs::metadata(&program).ok()?;
        Some(Place {
            file: program.with_extension("parser"),
            build: format!(
                "{}.{:09} {} {}\n",
                built.mtime(),
                built.mtime_nsec(),
                built.len(),
                fingerprint()
            ),
            owner: built.uid(),
        })
    }

    pub fn load() -> Option<Component> {
        let place = place()?;
        let mut file = File::open(place.file).ok()?;
        let found = file.metadata().ok()?;
        if found.uid() != place.owner || found.mode() & 0o022 != 0 {
            return None;
        }
        let mut kept = Vec::new();
        file.read_to_end(&mut kept).ok()?;
        let code = kept.strip_prefix(place.build.as_bytes())?;
        // SAFETY: this build of the program wrote it, and only who can write
        // the program can have changed it since.
        unsafe { Component::deserialize(engine(), code) }.ok()
    }

    /// Keep `parser`, if there is somewhere to.
    pub fn save(parser: &Component) {
        let (Some(Place { file, build, .. }), Ok(code)) = (place(), parser.serialize()) else {
            return;
        };
        // Whole or not at all, whoever else writes it now.
        let new = file.with_extension(format!("parser-{}", std::process::id()));
        let written = File::options()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&new)
            .and_then(|mut out| out.write_all(&[build.as_bytes(), &code].concat()))
            .and_then(|()| fs::rename(&new, file));
        if written.is_err() {
            let _ = fs::remove_file(new);
        }
    }
}

fn seed() -> &'static Component {
    static LOADED: OnceLock<Component> = OnceLock::new();
    LOADED.get_or_init(|| load(SEED))
}

/// The part written in Squire to use: the seed if it was made from the source
/// as it is, or else that compiled now.
fn current() -> &'static Component {
    static LOADED: OnceLock<Component> = OnceLock::new();
    LOADED.get_or_init(|| {
        if let Some(kept) = kept::load() {
            return kept;
        }
        let made = match MADE_FROM.contains(&fingerprint()) {
            true => Ok(seed().clone()),
            false => component().map(|wasm| load(&wasm)),
        };
        match made {
            Ok(parser) => {
                kept::save(&parser);
                parser
            }
            // Whoever changed them finds out from `squire check` or the tests,
            // which this lets run.
            Err(e) => {
                eprintln!("lang/parser does not compile, so its seed is used: {e}");
                seed().clone()
            }
        }
    })
}

/// `lang/parser` compiled, by this compiler with the seed as its parser.
pub fn component() -> Result<Vec<u8>, String> {
    compiled_with(None, false)
}

/// [`component`] for a browser's engine (`compile::plain`).
pub fn component_for_browsers() -> Result<Vec<u8>, String> {
    compiled_with(None, true)
}

/// `lang/parser` compiled, by this compiler with `by` as its parser.
#[cfg(test)]
fn rebuilt(by: &[u8]) -> Result<Vec<u8>, String> {
    compiled_with(Some(load(by)), false)
}

fn compiled_with(parser: Option<Component>, plain: bool) -> Result<Vec<u8>, String> {
    // On a thread of its own, whose parser is that one.
    let compile = move || {
        SEEDING.set(true);
        if let Some(parser) = parser {
            RUNNING.set(Some(start_first(&parser)));
        }
        let mut wit = wit_parser::Resolve::default();
        wit.push_str("console.wit", CONSOLE)
            .map_err(|e| format!("{e:#}"))?;
        let source = Source::of_files("lang/parser", FILES)?;
        let (wit, world, desc, names) = crate::wit::world_in(source, wit, &[])?;
        let mut core = crate::compile::world_module(&desc, &names, Profile::Release)
            .map_err(|e| desc.source.locate(e))?;
        if plain {
            core = crate::compile::plain::plain(&core)?;
        }
        crate::wit::componentize(core, &wit, world)
    };
    std::thread::Builder::new()
        .stack_size(crate::STACK_SIZE)
        .spawn(compile)
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "the compiler panicked".to_string())?
}

/// The SHA-256 of the files, one after another, in hex.
fn fingerprint() -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for (_, text) in FILES {
        hash.update(text);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn start(parser: &Component) -> wasmtime::Result<Running> {
    let mut store = Store::new(engine(), ());
    // What it gives for a long source takes more than Wasmtime lets a component
    // that nobody trusts give.
    store.set_hostcall_fuel(usize::MAX);
    let front = Front::instantiate(&mut store, parser, &Linker::new(engine()))?;
    Ok(Running {
        parser: parser.clone(),
        store,
        front,
    })
}

/// [`start`] for a thread that cannot do without.
fn start_first(parser: &Component) -> Shared {
    let running = start(parser).expect(
        "the parser has the interface wit/gen/squire-parser.wit (if that changed, run tools/seed.sh)",
    );
    Rc::new(RefCell::new(running))
}

/// This thread's lexer and parser.
fn running() -> Shared {
    RUNNING.with_borrow_mut(|slot| {
        let start = || start_first(if SEEDING.get() { seed() } else { current() });
        slot.get_or_insert_with(start).clone()
    })
}

/// What `call` gives, called with this thread's lexer and parser.
fn run<T>(call: impl FnOnce(&wire::Guest, &mut Store<()>) -> wasmtime::Result<T>) -> T {
    run_in(&running(), call)
}

fn run_in<T>(shared: &Shared, call: impl FnOnce(&wire::Guest, &mut Store<()>) -> wasmtime::Result<T>) -> T {
    let running = &mut *shared.borrow_mut();
    call(running.front.squire_parser_syntax(), &mut running.store).unwrap_or_else(|e| {
        // It cannot run again after that: the next call starts anew.
        RUNNING.set(None);
        panic!("the parser failed: {e:?}")
    })
}

/// A checker, and what it runs in.
pub struct Checker {
    shared: Shared,
    handle: ResourceAny,
    /// To make another that knows the same, for the prover.
    inputs: RefCell<Inputs>,
}

impl Checker {
    pub fn new() -> Checker {
        let shared = running();
        let handle = run_in(&shared, |syntax, store| syntax.checker().call_constructor(store));
        Checker {
            shared,
            handle,
            inputs: RefCell::default(),
        }
    }

    fn run<T>(
        &self,
        call: impl FnOnce(&wire::GuestChecker, &mut Store<()>, ResourceAny) -> wasmtime::Result<T>,
    ) -> T {
        run_in(&self.shared, |syntax, store| {
            call(&syntax.checker(), store, self.handle)
        })
    }

    /// [`Checker::run`] to give it `input`.
    fn give<T>(
        &self,
        input: Input,
        call: impl FnOnce(&wire::GuestChecker, &mut Store<()>, ResourceAny) -> wasmtime::Result<T>,
    ) -> T {
        let began = Instant::now();
        let made = self.run(call);
        self.inputs.borrow_mut().add(input, began.elapsed());
        made
    }

    pub fn code(&self, source: &str, line: u32, waits: Option<&[bool]>) -> Result<Encoded, Refusal> {
        let input = Input::Code {
            source: source.into(),
            line,
            waits: waits.map(Into::into),
        };
        self.give(input, |checker, store, this| {
            checker.call_code(store, this, source, line, waits)
        })
        .map(encoded)
        .map_err(refusal)
    }

    pub fn read(
        &self,
        sources: &Sources,
        world: &[&str],
        tests: bool,
        reader: &str,
    ) -> Result<Encoded, Vec<Problem>> {
        let sources = to_wire(sources);
        let world: Vec<String> = world.iter().map(|name| (*name).into()).collect();
        let input = Input::Read {
            sources: sources.clone(),
            world: world.clone(),
            tests,
            reader: reader.into(),
        };
        self.give(input, |checker, store, this| {
            checker.call_read(store, this, &sources, &world, tests, reader)
        })
        .map(encoded)
        .map_err(problems)
    }

    pub fn files(&self, world: Option<&World>, all: bool) -> Result<Encoded, Refusal> {
        let world = world.map(world_to_wire);
        let input = Input::Files {
            world: world.clone(),
            all,
        };
        self.give(input, |checker, store, this| {
            checker.call_files(store, this, world.as_ref(), all)
        })
        .map(encoded)
        .map_err(refusal)
    }

    pub fn fork(&self) -> Checker {
        let handle = self.run(|checker, store, this| checker.call_fork(store, this));
        let shared = self.shared.clone();
        let mut inputs = self.inputs.borrow().clone();
        inputs.add(Input::Fork, Duration::ZERO);
        Checker {
            shared,
            handle,
            inputs: RefCell::new(inputs),
        }
    }

    /// Whether it still runs: one that failed cannot run again.
    pub fn works(&self) -> bool {
        Rc::ptr_eq(&self.shared, &running())
    }

    pub fn undo(&self) {
        self.give(Input::Undo, |checker, store, this| checker.call_undo(store, this));
    }

    pub fn prove(&self, asked: &wire::Asked) -> Result<wire::Findings, String> {
        proving::prove(self, asked)
    }

    pub fn module(&self, given: &wire::Given) -> Result<Vec<u8>, String> {
        self.run(|checker, store, this| checker.call_module(store, this, given))
    }

    pub fn purity(&self, name: &str) -> Purity {
        purity(self.run(|checker, store, this| checker.call_is_pure(store, this, name)))
    }

    pub fn repeats(&self, lines: u32) -> Vec<wire::Repeat> {
        self.run(|checker, store, this| checker.call_repeats(store, this, lines))
    }

    pub fn problems(&self, called: Option<&[String]>, repeated: bool) -> Vec<Problem> {
        problems(self.run(|checker, store, this| checker.call_problems(store, this, called, repeated)))
    }

    pub fn expanded(&self) -> Vec<wire::Expanded> {
        self.run(|checker, store, this| checker.call_expanded(store, this))
    }

    pub fn api(&self, module: Option<&str>, package: Option<&str>) -> Result<wire::Api, Vec<Problem>> {
        self.run(|checker, store, this| checker.call_api(store, this, module, package))
            .map_err(problems)
    }

    pub fn type_of(&self, source: &str) -> Result<String, Problem> {
        self.run(|checker, store, this| checker.call_type_of(store, this, source))
            .map_err(problem)
    }

    pub fn run_input(&self, is_long: bool) -> (Vec<String>, bool) {
        self.inputs.borrow_mut().add_other();
        self.run(|checker, store, this| checker.call_run(store, this, is_long))
    }

    pub fn reset(&self) -> Vec<String> {
        self.inputs.borrow_mut().add_other();
        self.run(|checker, store, this| checker.call_reset(store, this))
    }

    pub fn shown(&self, name: &str) -> Option<String> {
        self.run(|checker, store, this| checker.call_shown(store, this, name))
    }

    pub fn build(&self, files: &[wire::Embedded], notes_ways: bool) -> Result<(), wire::Unbuilt> {
        let input = Input::Build {
            files: files.into(),
            notes_ways,
        };
        self.give(input, |checker, store, this| {
            checker.call_build(store, this, files, notes_ways)
        })
    }

    pub fn value(&self, name: &str) -> Option<wire::Values> {
        self.run(|checker, store, this| checker.call_value(store, this, name))
    }

    pub fn whole(&self, most_steps: i64) -> wire::Ran {
        self.run(|checker, store, this| checker.call_whole(store, this, most_steps))
    }

    pub fn test(&self, place: u32, imports: &[String]) -> wire::Ran {
        self.run(|checker, store, this| checker.call_test(store, this, place, imports))
    }

    pub fn tried(&self, only: Option<&str>, imports: &[String]) -> Result<Vec<wire::Tried>, String> {
        self.run(|checker, store, this| checker.call_tried(store, this, only, imports))
    }

    pub fn risks(&self) -> Vec<wire::Risk> {
        self.run(|checker, store, this| checker.call_risks(store, this))
    }

    pub fn untested(&self, exports: &[String]) -> Vec<Problem> {
        problems(self.run(|checker, store, this| checker.call_untested(store, this, exports)))
    }
}

impl Drop for Checker {
    fn drop(&mut self) {
        // One that failed cannot run again, not even for this.
        let _ = self.handle.resource_drop(&mut self.shared.borrow_mut().store);
    }
}

pub fn lex(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    from_wire(run(|syntax, store| syntax.call_lex(store, source, line)))
}

pub fn parse(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    from_wire(run(|syntax, store| syntax.call_parse(store, source, line)))
}

pub fn outline(sources: &Sources) -> Result<Encoded, Problem> {
    let sources = to_wire(sources);
    run(|syntax, store| syntax.call_outline(store, &sources))
        .map(encoded)
        .map_err(problem)
}

pub fn program(sources: &Sources, world: &[&str], tests: bool) -> Result<Encoded, Vec<Problem>> {
    let sources = to_wire(sources);
    let world: Vec<String> = world.iter().map(|name| (*name).into()).collect();
    run(|syntax, store| syntax.call_program(store, &sources, &world, tests))
        .map(encoded)
        .map_err(problems)
}

pub fn api_of(
    sources: &Sources,
    module: Option<&str>,
    package: Option<&str>,
) -> Result<wire::Api, Vec<Problem>> {
    let sources = to_wire(sources);
    run(|syntax, store| syntax.call_api_of(store, &sources, module, package)).map_err(problems)
}

pub fn api_text(api: &wire::Api) -> String {
    run(|syntax, store| syntax.call_api_text(store, api))
}

pub fn api_json(api: &wire::Api, name: &str, errors: i64) -> String {
    run(|syntax, store| syntax.call_api_json(store, api, name, errors))
}

pub fn fix_for(code: &str, message: &str, at: Pos, text: &str) -> Option<wire::Fix> {
    let at = wire::Pos {
        line: at.line,
        col: at.col,
    };
    run(|syntax, store| syntax.call_fix_for(store, code, message, at, text))
}

pub fn apply(text: &str, fixes: &[wire::Fix]) -> (String, Vec<i64>) {
    run(|syntax, store| syntax.call_apply(store, text, fixes))
}

pub fn classify(message: &str) -> String {
    run(|syntax, store| syntax.call_classify(store, message))
}

pub fn codes() -> Vec<(String, String)> {
    run(|syntax, store| syntax.call_codes(store))
}

pub fn explain(code: &str) -> Option<String> {
    run(|syntax, store| syntax.call_explain(store, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parser compiles itself to what it is: nothing in it is left from
    /// the seed. The first that is compiled with this source, which the seed
    /// does, may have other code, if the source changes what code is made.
    #[test]
    fn the_parser_compiles_itself() {
        let own = rebuilt(&component().expect("it compiles")).expect("it compiles");
        assert!(rebuilt(&own).expect("it compiles") == own);
    }

    /// Code too long for its heap is an error, not a crash.
    #[test]
    fn too_much_source_text_is_an_error() {
        use crate::front::{LONGEST, SourceFile, Sources, lex, outline, parse};
        let long = "1\n".repeat(LONGEST / 2);
        let message = "a program's source text can be at most 4 MiB";
        assert!(lex(&long[..LONGEST / 8], 1).is_ok());
        let refused = parse(&(long.clone() + "1"), 1).expect_err("it is too long");
        assert_eq!((refused.line, refused.message.as_str()), (1, message));
        let file = |line, text| SourceFile {
            path: "a.sq",
            package: 0,
            module: "",
            line,
            text,
        };
        let sources = Sources {
            files: vec![file(1, "1"), file(2, &long)],
            packages: Vec::new(),
            library: false,
        };
        let refused = outline(&sources).expect_err("they are too long");
        assert_eq!((refused.pos.line, refused.message.as_str()), (2, message));
    }

    #[test]
    fn no_file_is_left_out() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/parser");
        let mut found: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            // The folders hold what the tests read.
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| !name.starts_with("seed.") && !name.ends_with("_test.sq"))
            .collect();
        found.sort();
        let known: Vec<&str> = FILES.iter().map(|(name, _)| *name).collect();
        assert_eq!(found, known);
    }
}
