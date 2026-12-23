//! The lexer and the parser in this process, run by Wasmtime.
//!
//! The seed (`lang/parser/seed.wasm`) is them as an earlier compiler compiled
//! them. If their source has changed since, the seed's only use is to read
//! it: the compiler, with it, compiles the lexer and the parser that
//! everything else then goes through. So a change to them needs no new seed,
//! unless their own source uses something the seed cannot read, or how they
//! write what they give (`lang/parser/wire.sq`) changes. `tools/seed.sh`
//! makes one.

use super::{Encoded, Problem, Sources};
use crate::compile::Profile;
use crate::lexer::SyntaxError;
use crate::package::Source;
use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Store};

wasmtime::component::bindgen!({
    inline: "
        package squire:front;

        world front {
          export squire:parser/syntax@0.1.0;
        }
    ",
    path: ["../wit/gen/squire-parser.wit"],
});

use exports::squire::parser::syntax as wire;

super::from_wire!(wire);

/// The seed.
const SEED: &[u8] = include_bytes!("../../parser/seed.wasm");
/// What the seed was made from (`tools/seed.sh`).
const MADE_FROM: &str = include_str!("../../parser/seed.txt");
/// The files of `lang/parser`, by name.
const FILES: &[(&str, &str)] = &[
    ("claims.sq", include_str!("../../parser/claims.sq")),
    ("header.sq", include_str!("../../parser/header.sq")),
    ("layout.sq", include_str!("../../parser/layout.sq")),
    ("lexer.sq", include_str!("../../parser/lexer.sq")),
    ("main.sq", include_str!("../../parser/main.sq")),
    ("names.sq", include_str!("../../parser/names.sq")),
    ("package.sq", include_str!("../../parser/package.sq")),
    ("package.sqd", include_str!("../../parser/package.sqd")),
    ("package_tests.sq", include_str!("../../parser/package_tests.sq")),
    ("parser.sq", include_str!("../../parser/parser.sq")),
    ("rules.sq", include_str!("../../parser/rules.sq")),
    ("tests.sq", include_str!("../../parser/tests.sq")),
    ("tree.sq", include_str!("../../parser/tree.sq")),
    ("wire.sq", include_str!("../../parser/wire.sq")),
];
/// The world every package's own is made from.
const CONSOLE: &str = include_str!("../../../wit/console.wit");

struct Running {
    store: Store<()>,
    front: Front,
}

thread_local! {
    /// This thread's lexer and parser.
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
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

/// The lexer and the parser to use: the seed if it was made from their source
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

/// `lang/parser` compiled, by this compiler with [`component`] as its parser:
/// the same bytes, if the two read it the same.
#[cfg(test)]
fn rebuilt() -> Result<Vec<u8>, String> {
    compiled_with(Some(load(&component()?)), false)
}

fn compiled_with(parser: Option<Component>, plain: bool) -> Result<Vec<u8>, String> {
    // On a thread of its own, whose parser is that one.
    let compile = move || {
        SEEDING.set(true);
        if let Some(parser) = parser {
            RUNNING.set(Some(start(&parser)));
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

fn start(parser: &Component) -> Running {
    let mut store = Store::new(engine(), ());
    let front = Front::instantiate(&mut store, parser, &Linker::new(engine())).expect(
        "the parser has the interface wit/gen/squire-parser.wit (if that changed, run tools/seed.sh)",
    );
    Running { store, front }
}

/// What `call` gives, called with this thread's lexer and parser.
fn run<T>(call: impl FnOnce(&wire::Guest, &mut Store<()>) -> wasmtime::Result<T>) -> T {
    RUNNING.with_borrow_mut(|slot| {
        let running = slot.get_or_insert_with(|| start(if SEEDING.get() { seed() } else { current() }));
        call(running.front.squire_parser_syntax(), &mut running.store).unwrap_or_else(|e| {
            // It cannot run again after that: the next call starts anew.
            *slot = None;
            panic!("the parser failed: {e:?}")
        })
    })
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
        .map_err(|all| all.into_iter().map(problem).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parser, compiled with the seed as the compiler's parser and then
    /// with the parser that made, is the same: nothing in it is left from the
    /// seed.
    #[test]
    fn the_parser_compiles_itself() {
        assert!(component().expect("it compiles") == rebuilt().expect("it compiles"));
    }

    #[test]
    fn no_file_is_left_out() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/parser");
        let mut found: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.starts_with("seed."))
            .collect();
        found.sort();
        let known: Vec<&str> = FILES.iter().map(|(name, _)| *name).collect();
        assert_eq!(found, known);
    }
}
