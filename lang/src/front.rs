//! The part of the compiler that is written in Squire (`lang/parser`): its
//! lexer and its parser. This is how the rest, in Rust, calls it, and reads
//! what it gives: `lexer.rs` its tokens, `parser.rs` its syntax tree.
//!
//! It is a component. On a computer Wasmtime runs it in this process
//! (`front/host.rs`); in the language's own component
//! (`services/language/lang.wasm` and the web REPL) it is an import that the
//! build joins it to (`front/guest.rs`).
//!
//! What compiles it, when the compiler needs it to read any source? A copy
//! compiled earlier and checked in: the seed (see `front/host.rs`).

#[cfg(target_arch = "wasm32")]
mod guest;
#[cfg(not(target_arch = "wasm32"))]
mod host;
#[cfg(target_arch = "wasm32")]
use guest as part;
#[cfg(not(target_arch = "wasm32"))]
use host as part;

#[cfg(not(target_arch = "wasm32"))]
pub use host::{component, component_for_browsers};

use crate::ast::FnDef;
use crate::lexer::{Pos, SyntaxError};
use std::rc::Rc;

/// The most source text it takes, in bytes: a Squire string holds no more,
/// nor does a list (of tokens).
const LONGEST: usize = (1 << 20) - 1;

/// What it gave for some source: `lang/parser/wire.sq` says how it is
/// written.
#[derive(Debug)]
pub struct Encoded {
    /// One list, in parts.
    numbers: Vec<Vec<u32>>,
    texts: Vec<String>,
    floats: Vec<f64>,
}

impl Encoded {
    fn new(numbers: Vec<Vec<u32>>, texts: Vec<String>, floats: Vec<f64>) -> Encoded {
        Encoded {
            numbers,
            texts,
            floats,
        }
    }

    /// It, to read from the start. `source` is what it was given for.
    pub fn reader<'a>(&'a self, source: &'a str) -> Reader<'a> {
        Reader {
            source,
            numbers: self.numbers.iter().flatten(),
            texts: &self.texts,
            read: vec![None; self.texts.len()],
            floats: &self.floats,
            made: Vec::new(),
            failed: None,
        }
    }
}

/// An [`Encoded`] being read.
pub struct Reader<'a> {
    source: &'a str,
    numbers: std::iter::Flatten<std::slice::Iter<'a, Vec<u32>>>,
    texts: &'a [String],
    /// Those already read, which share their text.
    read: Vec<Option<Rc<str>>>,
    floats: &'a [f64],
    /// The functions of the byte layout just read, to go after its record.
    pub made: Vec<Rc<FnDef>>,
    /// Why some of them could not be made.
    pub failed: Option<SyntaxError>,
}

/// The tokens of `source`, whose first line is number `line`.
pub fn lex(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    fits(source, line)?;
    part::lex(source, line)
}

/// The syntax tree of the file `source`, whose first line is number `line`.
/// If others can use what it defines (`shared`), it marks that `pub`.
pub fn parse(source: &str, line: u32, shared: bool) -> Result<Encoded, SyntaxError> {
    fits(source, line)?;
    part::parse(source, line, shared)
}

fn fits(source: &str, line: u32) -> Result<(), SyntaxError> {
    match source.len() > LONGEST {
        true => Err(SyntaxError {
            line,
            col: 1,
            message: format!("source text can be at most {LONGEST} bytes: split it into files"),
            incomplete: false,
        }),
        false => Ok(()),
    }
}

impl<'a> Reader<'a> {
    pub fn number(&mut self) -> u32 {
        *self.numbers.next().expect("all that was written is there")
    }

    pub fn flag(&mut self) -> bool {
        self.number() != 0
    }

    pub fn u64(&mut self) -> u64 {
        let low = u64::from(self.number());
        low | u64::from(self.number()) << 32
    }

    /// An integer's sign and its size.
    pub fn integer(&mut self) -> i128 {
        let negative = self.flag();
        let size = i128::from(self.u64());
        if negative { -size } else { size }
    }

    pub fn char(&mut self) -> char {
        char::from_u32(self.number()).expect("it was a character")
    }

    pub fn float(&mut self) -> f64 {
        let n = self.number();
        self.floats[n as usize]
    }

    pub fn text(&mut self) -> Rc<str> {
        let n = self.number() as usize;
        self.read[n]
            .get_or_insert_with(|| self.texts[n].as_str().into())
            .clone()
    }

    pub fn pos(&mut self) -> Pos {
        let line = self.number();
        Pos::new(line, self.number())
    }

    /// A piece of the source, by where it starts and ends.
    pub fn span(&mut self) -> &'a str {
        let start = self.number() as usize;
        &self.source[start..self.number() as usize]
    }

    pub fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> T) -> Vec<T> {
        (0..self.number()).map(|_| item(self)).collect()
    }

    pub fn optional<T>(&mut self, item: impl FnOnce(&mut Self) -> T) -> Option<T> {
        self.flag().then(|| item(self))
    }
}

/// The functions that make what `squire:parser/syntax` gave, whose generated
/// types the module `$wire` holds, into this module's types: the host and the
/// guest generate those types each for itself.
macro_rules! from_wire {
    ($wire:ident) => {
        fn from_wire(
            given: Result<$wire::Encoded, $wire::SyntaxError>,
        ) -> Result<super::Encoded, crate::lexer::SyntaxError> {
            match given {
                Ok($wire::Encoded {
                    numbers,
                    texts,
                    floats,
                }) => Ok(super::Encoded::new(numbers, texts, floats)),
                Err(e) => Err(crate::lexer::SyntaxError {
                    line: e.line,
                    col: e.col,
                    message: e.message,
                    incomplete: e.incomplete,
                }),
            }
        }
    };
}
use from_wire;
