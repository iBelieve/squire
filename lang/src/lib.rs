//! The Squire language: its interpreter and compiler, and the REPL
//! component. The lexer, the parser, the checker, the code generator and the
//! interpreter are written in Squire (`lang/parser`).
//!
//! Squire is statically typed with familiar syntax (braces, `let`, `fn`),
//! designed to compile to WebAssembly GC. The REPL interprets it: source is
//! lexed, parsed, type-checked ([`check`]) and then run a step at a time
//! (`lang/parser/run_machine.sq`), all inside this component, which exports
//! `squire:lang/repl` (`wit/lang.wit`) and imports nothing. The shell's
//! `squire` command opens a [`session::Session`] through it.
//!
//! The component also exports `squire:lang/compiler`: [`compile`] turns a
//! Squire program into a WebAssembly GC component, which the shell's
//! `squire build` command saves for `run` to start.
//!
//! A program in the REPL can only compute: the component holds no
//! capability to pass it. Limits on steps, nesting and output keep a runaway program
//! from hanging the shell; if the component traps anyway, the kernel
//! restarts it and the shell opens a new session.
//!
//! Squire has no `async fn`: the checker works out which functions can
//! suspend (`lang/parser/effects.sq`), and a function type says so (`fn(), suspends`).
//! A call that can suspend must be marked, `await f(x)`, and an `await`
//! with nothing that can suspend after it is an error, so the code shows
//! every place other tasks may run. A generic function marks its calls of
//! what it is passed (`await f(x)` in `map`), which suspend only when
//! that does. `yield_now()` suspends; `at_once(fs)` runs a list of
//! closures as tasks, each until it is done or suspends, in turn, and
//! gives their results in order; a world's async import suspends too, and
//! the component's other tasks run until it is done. In the
//! interpreter each call has a frame, which can wait at any step, and the
//! compiler makes only the functions that can suspend resumable
//! (`lang/parser/sites.sq`). A
//! world's async export may suspend; its sync exports and its top-level
//! code may not. While a call of an async export waits, the component
//! takes other calls, each with tasks of its own: another call may run,
//! and change the program's globals, at any `await` and nowhere else.
//!
//! `await until ready` waits for other tasks and calls to make something true,
//! and a `Lock` holds what one task at a time may use, also as it waits.
//! Both look again each time code ran that may have changed something
//! (`$look` in rt.wat). Code that has a lock cannot take another, which the
//! checker makes sure of, so tasks cannot wait for each other's.
//!
//! `start f(x)` makes the call a task of its own (`lang/parser/start.sq`),
//! which goes on beside the code that starts it and can outlive it, and
//! gives a `Task`, a resource: dropping it stops the work at the `await`
//! where it waits, with all that it holds dropped
//! (`lang/parser/run_stops.sq`, and `sites.sq` for the compiler). A task
//! that a call of an export started goes on once that has given its result,
//! and one that a world's top-level code started runs from when the component
//! launches (the kernel keeps the instance running for them, `crates/link`).
//! `pipe()` gives a `Sender` and the
//! `Stream` of what it sends, for a task that reads what another makes.
//!
//! What code is using stays as it was meanwhile. A loop that waits goes on
//! with its list as it was, though other tasks change it (its own task
//! cannot), and a resource that is replaced or taken out while a call, a
//! match or a loop uses it drops once they are done
//! (`lang/parser/run_owners.sq`).
//!
//! The cases of an enum are numbered from 0, in the order it defines them.
//! If they all hold nothing, `side.index()` is a case's number, and
//! `Side.cases()` a list of them all. So a list with an item for each case
//! is `[0].repeat(Side.cases().len())`, and `xs[side.index()]` is the
//! item for one. `<` and `sort` go by that order too. An enum with a case
//! that holds a value has no order, but for `Option`: `None < Some(1)`.
//!
//! A Squire file that names a WIT world, that starts with `use` lines
//! naming the interfaces it imports, or that is a package file defining its
//! contracts and serving them in Squire ([`export`]), is a component of
//! its own:
//! `squire-mkimage` compiles it ([`compile::world_module`]), as [`module`]
//! describes its world.
//!
//! The checker also works out which functions are pure, when something asks,
//! as the REPL does to show it with a function's type (`lang/parser/purity.sq`).
//!
//! What a package or a WIT interface offers other code, with its signatures,
//! is what `squire api` prints: see `lang/parser/api.sq`.
//!
//! `test "name" { ... }` blocks beside the code are its unit tests, which
//! `squire test` runs both ways and builds leave out: see [`testing`]. It
//! also tries functions that have contracts with made-up arguments (see
//! [`property`]), and says which code the tests leave too risky: see [`risk`].
//!
//! A check that is sure to pass, of a contract, an index or a number, is made
//! only by the interpreter:
//! compiled code leaves it out, and `squire prove` lists which. See
//! [`prove`].
//!
//! A program can be a folder of files, its modules, and use libraries:
//! see [`package`]. Its records also say what a data file (`.sqd`) holds:
//! see [`data`].

pub mod abi;
pub mod ast;
pub mod builtins;
pub mod check;
pub mod compile;
pub mod comptime;
pub mod data;
pub mod diag;
pub mod export;
pub mod front;
pub mod lexer;
pub mod module;
pub mod package;
pub mod parser;
pub mod property;
pub mod prove;
pub mod risk;
pub mod rules;
pub mod session;
pub mod sqd;
pub mod testing;
/// Numbers and strings as text, shared with compiled programs' runtime.
#[path = "../rt/text.rs"]
pub mod text;
pub mod types;
pub mod value;
#[cfg(not(target_arch = "wasm32"))]
pub mod wit;

/// The component's stack, in bytes (set in `build.rs`).
pub const STACK_SIZE: usize = 8 << 20;

#[cfg(feature = "repl")]
wit_bindgen::generate!({
    inline: "
        package squire:parts;

        // The build joins the parser to this, so the language component is
        // of the world `squire:lang/lang`.
        world parts {
          include squire:lang/lang@0.1.0;
          import squire:parser/syntax@0.1.0;
        }
    ",
    path: ["../wit/lang.wit", "../wit/gen/squire-parser.wit"],
    generate_all,
});

#[cfg(feature = "repl")]
use exports::squire::lang::compiler;
#[cfg(feature = "repl")]
use exports::squire::lang::repl::{self, Guest, GuestSession};
#[cfg(feature = "repl")]
use std::cell::RefCell;

#[cfg(feature = "repl")]
struct Lang;

#[cfg(feature = "repl")]
impl compiler::Guest for Lang {
    fn build(source: String) -> Result<Vec<u8>, String> {
        compile::component(&source)
    }
}

#[cfg(feature = "repl")]
impl Guest for Lang {
    type Session = SessionResource;

    fn open() -> Result<repl::Session, String> {
        Ok(repl::Session::new(SessionResource(RefCell::new(
            session::Session::default(),
        ))))
    }
}

/// A session, as a resource. Resource methods take `&self`.
#[cfg(feature = "repl")]
pub struct SessionResource(RefCell<session::Session>);

#[cfg(feature = "repl")]
impl GuestSession for SessionResource {
    fn eval(&self, source: String) -> Result<repl::Outcome, String> {
        Ok(match self.0.borrow_mut().eval(&source) {
            session::Outcome::Incomplete => repl::Outcome::Incomplete,
            session::Outcome::Done(lines) => repl::Outcome::Done(lines),
        })
    }
}

#[cfg(feature = "repl")]
export!(Lang);

#[cfg(test)]
mod purity_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod text_tests;
