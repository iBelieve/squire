//! The lexer in this process, run by Wasmtime.
//!
//! The seed (`lang/lexer/seed.wasm`) is the lexer as an earlier compiler
//! compiled it. If `lexer.sq` has changed since, the seed's only use is to
//! read `lexer.sq`: the compiler, with it, compiles the lexer that everything
//! else then goes through. So a change to the lexer needs no new seed, unless
//! its own source uses something the seed cannot read, or what it gives the
//! rest of the compiler (its `Tokens` interface) changes. `tools/seed.sh`
//! makes one.

use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Store};

wasmtime::component::bindgen!({
    inline: "
        package squire:front;

        world front {
          export squire:lexer/tokens@0.1.0;
        }
    ",
    path: ["../wit/gen/squire-lexer.wit"],
});

use exports::squire::lexer::tokens as wire;

super::from_wire!(wire);

/// The lexer, compiled earlier.
const SEED: &[u8] = include_bytes!("../../lexer/seed.wasm");
/// What the seed was made from (`tools/seed.sh`).
const MADE_FROM: &str = include_str!("../../lexer/seed.txt");
/// The lexer's source.
const SOURCE: &str = include_str!("../../lexer/lexer.sq");
/// The world every package's own is made from.
const CONSOLE: &str = include_str!("../../../wit/console.wit");

struct Lexer {
    store: Store<()>,
    front: Front,
}

thread_local! {
    /// This thread's lexer.
    static LEXER: RefCell<Option<Lexer>> = const { RefCell::new(None) };
    /// Whether this thread is compiling the lexer, and so uses the seed.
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
    Component::new(engine(), wasm).expect("the lexer is a component")
}

fn seed() -> &'static Component {
    static LOADED: OnceLock<Component> = OnceLock::new();
    LOADED.get_or_init(|| load(SEED))
}

/// The lexer to use: the seed if it was made from `lexer.sq` as it is, or
/// else `lexer.sq` compiled now.
fn current() -> &'static Component {
    static LOADED: OnceLock<Component> = OnceLock::new();
    LOADED.get_or_init(|| {
        if MADE_FROM.contains(&fingerprint(SOURCE)) {
            return seed().clone();
        }
        match component() {
            Ok(wasm) => load(&wasm),
            // Whoever changed it finds out from `squire check` or the tests,
            // which this lets run.
            Err(e) => {
                eprintln!("lang/lexer/lexer.sq does not compile, so its seed is used: {e}");
                seed().clone()
            }
        }
    })
}

/// `lexer.sq` compiled, by this compiler with the seed as its lexer.
pub fn component() -> Result<Vec<u8>, String> {
    compiled_with(None, false)
}

/// [`component`] for a browser's engine (`compile::plain`).
pub fn component_for_browsers() -> Result<Vec<u8>, String> {
    compiled_with(None, true)
}

/// `lexer.sq` compiled, by this compiler with [`component`] as its lexer:
/// the same bytes, if the two lexers read it the same.
#[cfg(test)]
fn rebuilt() -> Result<Vec<u8>, String> {
    compiled_with(Some(load(&component()?)), false)
}

fn compiled_with(lexer: Option<Component>, plain: bool) -> Result<Vec<u8>, String> {
    // On a thread of its own, whose lexer is that one.
    let compile = move || {
        SEEDING.set(true);
        if let Some(lexer) = lexer {
            LEXER.set(Some(start(&lexer)));
        }
        let mut wit = wit_parser::Resolve::default();
        wit.push_str("console.wit", CONSOLE)
            .map_err(|e| format!("{e:#}"))?;
        let (wit, world, desc, names) = crate::wit::world_in(SOURCE, wit, &[])?;
        let mut core = crate::compile::world_module(&desc, &names).map_err(|e| desc.source.locate(e))?;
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

/// The SHA-256 of `source`, in hex.
fn fingerprint(source: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(source);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn start(lexer: &Component) -> Lexer {
    let mut store = Store::new(engine(), ());
    let front = Front::instantiate(&mut store, lexer, &Linker::new(engine()))
        .expect("the lexer has the interface wit/gen/squire-lexer.wit (if that changed, run tools/seed.sh)");
    Lexer { store, front }
}

pub fn lex(source: &str, line: u32) -> Result<Vec<super::Token>, super::SyntaxError> {
    LEXER.with_borrow_mut(|slot| {
        let lexer = slot.get_or_insert_with(|| start(if SEEDING.get() { seed() } else { current() }));
        let tokens = lexer.front.squire_lexer_tokens();
        match tokens.call_lex(&mut lexer.store, source, line) {
            Ok(lexed) => from_wire(source, lexed),
            Err(e) => {
                // It cannot run again after that: the next call starts anew.
                *slot = None;
                panic!("the lexer failed: {e:?}")
            }
        }
    })
}

#[cfg(test)]
mod tests {
    /// The lexer, compiled with the seed as the compiler's lexer and then
    /// with the lexer that made, is the same: nothing in it is left from the
    /// seed.
    #[test]
    fn the_lexer_compiles_itself() {
        assert!(super::component().expect("it compiles") == super::rebuilt().expect("it compiles"));
    }
}
