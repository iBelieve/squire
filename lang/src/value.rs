//! The values of constants, which the interpreter works out as the build
//! checks them ([`crate::front::values`] reads them), and how numbers and
//! strings are written as source text.

use crate::text;
use crate::types::Width;
use std::rc::Rc;

/// What a constant can be: plain data, which does not change.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(Width, i128),
    Float(f64),
    Char(char),
    Str(Rc<str>),
    Bytes(Rc<[u8]>),
    List(Rc<[Value]>),
    Tuple(Rc<[Value]>),
    /// `start..end`, end excluded.
    Range(i64, i64),
    /// A record's name and fields.
    Record(Rc<str>, Fields),
    /// An enum's case (`Kind.Folder`), and what it holds.
    Case(Rc<str>, Held),
}

pub type Fields = Rc<[(Rc<str>, Value)]>;

/// What a case of an enum holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Held {
    Nothing,
    One(Rc<Value>),
    /// `Rect { width: 1, height: 2 }`.
    Fields(Fields),
}

/// What a `text.rs` function writes into a buffer of `cap` bytes.
fn text_of(cap: usize, write: impl FnOnce(&mut text::Out)) -> String {
    let mut buf = vec![0u8; cap];
    let mut out = text::Out::new(&mut buf);
    write(&mut out);
    let len = out.len;
    buf.truncate(len);
    String::from_utf8(buf).expect("text.rs writes UTF-8")
}

/// A float as source text: always with a point or an exponent, so it
/// reads back as a float ([`text::float`], as compiled programs show it).
pub fn float_text(x: f64) -> String {
    text_of(32, |out| text::float(x, out))
}

/// A float as Rust's `{}` shows it: in full, never with an exponent.
pub fn float_plain(x: f64) -> String {
    text_of(330, |out| text::float_plain(x, out))
}

/// A character as a Squire literal: quoted, with escapes
/// ([`text::quote_char`]).
pub fn quote_char(c: char) -> String {
    text_of(16, |out| text::quote_char(u32::from(c), out))
}

/// A string as a Squire literal: quoted, with escapes ([`text::quote`]).
pub fn quote(s: &str) -> String {
    text_of(6 * s.len() + 2, |out| text::quote(s.as_bytes(), out))
}
