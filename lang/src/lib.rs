//! The Squire language: a REPL component (the language milestone's first
//! step).
//!
//! Squire is statically typed with familiar syntax (braces, `let`, `fn`),
//! designed to compile to WebAssembly GC; see the language section of the
//! planning doc. This first step interprets it: source is lexed
//! ([`lexer`]), parsed ([`parser`]), type-checked ([`check`]) and then
//! walked ([`interp`]), all inside this component, which exports
//! `squire:lang/repl` (`wit/lang.wit`) and imports nothing. The shell's
//! `squire` command opens a [`session::Session`] through it.
//!
//! The component also exports `squire:lang/compiler`: [`compile`] turns a
//! Squire program into a WebAssembly GC component, which the shell's
//! `squire build` command saves for `run` to start.
//!
//! A program can only compute for now: the component holds no capability
//! to pass it. Limits on steps, nesting and output keep a runaway program
//! from hanging the shell; if the component traps anyway, the kernel
//! restarts it and the shell opens a new session.

pub mod ast;
pub mod builtins;
pub mod check;
pub mod compile;
pub mod interp;
pub mod lexer;
pub mod parser;
pub mod session;
pub mod types;
pub mod value;

/// The component's stack, in bytes (set in `build.rs`).
pub const STACK_SIZE: usize = 8 << 20;

wit_bindgen::generate!({
    path: ["../wit/lang.wit"],
    world: "squire:lang/lang",
});

use exports::squire::lang::compiler;
use exports::squire::lang::repl::{self, Guest, GuestSession};
use std::cell::RefCell;

struct Lang;

impl compiler::Guest for Lang {
    fn build(source: String) -> Result<Vec<u8>, String> {
        compile::component(&source)
    }
}

impl Guest for Lang {
    type Session = SessionResource;

    fn open() -> Result<repl::Session, String> {
        Ok(repl::Session::new(SessionResource(RefCell::new(
            session::Session::default(),
        ))))
    }
}

/// A session, as a resource. Resource methods take `&self`.
pub struct SessionResource(RefCell<session::Session>);

impl GuestSession for SessionResource {
    fn eval(&self, source: String) -> Result<repl::Outcome, String> {
        Ok(match self.0.borrow_mut().eval(&source) {
            session::Outcome::Incomplete => repl::Outcome::Incomplete,
            session::Outcome::Done(lines) => repl::Outcome::Done(lines),
        })
    }
}

export!(Lang);

#[cfg(test)]
mod tests;
