//! The values of constants, which the interpreter works out as the build
//! checks them ([`crate::front::values`] reads them), and how numbers and
//! strings are written as source text.

use crate::package::own_name;
use crate::text;
use crate::types::Width;
use std::fmt::Write;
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

impl Value {
    /// It as code that makes it (`squire expand`), or why there is none.
    pub fn as_code(&self) -> Result<String, &'static str> {
        let mut code = String::new();
        match value_code(self, &mut code) {
            true => Ok(code),
            false if code.len() > LONGEST => Err("is too long to show"),
            false => Err("holds what code cannot write"),
        }
    }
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

/// How long a const's value can be, as code, to be shown.
const LONGEST: usize = 64 * 1024;

/// A value as code that makes it, written into `out`: false if it is too
/// long to show, or holds what code cannot write (a function, an object).
fn value_code(value: &Value, out: &mut String) -> bool {
    let shown = match value {
        Value::Nil => {
            out.push_str("nil");
            true
        }
        Value::Bool(yes) => {
            let _ = write!(out, "{yes}");
            true
        }
        Value::Int(Width::S64, n) => {
            let _ = write!(out, "{n}");
            true
        }
        Value::Int(width, n) => {
            let _ = write!(out, "{}({n})", width.name().to_lowercase());
            true
        }
        Value::Float(x) => {
            out.push_str(&float_text(*x));
            true
        }
        Value::Char(c) => {
            out.push_str(&quote_char(*c));
            true
        }
        Value::Range(start, end) => {
            let _ = write!(out, "{start}..{end}");
            true
        }
        Value::Str(text) => {
            let _ = write!(out, "\"{}\"", in_quotes(text));
            true
        }
        Value::Bytes(bytes) => {
            out.push_str("bytes([");
            for (i, byte) in bytes.iter().enumerate() {
                let _ = write!(out, "{}u8({byte})", if i > 0 { ", " } else { "" });
                if out.len() > LONGEST {
                    return false;
                }
            }
            out.push_str("])");
            true
        }
        Value::List(items) => {
            out.push('[');
            let shown = values_code(items.iter(), out);
            out.push(']');
            shown
        }
        Value::Tuple(parts) => {
            out.push('(');
            let shown = values_code(parts.iter(), out);
            out.push(')');
            shown
        }
        Value::Record(name, fields) => {
            out.push_str(own_name(name));
            fields_code(fields, out)
        }
        Value::Case(name, held) => {
            let (of, case) = name.rsplit_once('.').unwrap_or(("", name));
            match own_name(of) {
                "" | "Option" | "Result" => out.push_str(case),
                of => {
                    let _ = write!(out, "{of}.{case}");
                }
            }
            match held {
                Held::Nothing => true,
                Held::Fields(fields) => fields_code(fields, out),
                Held::One(held) => {
                    out.push('(');
                    let shown = value_code(held, out);
                    out.push(')');
                    shown
                }
            }
        }
    };
    shown && out.len() <= LONGEST
}

/// Values as code, with commas between.
fn values_code<'a>(values: impl Iterator<Item = &'a Value>, out: &mut String) -> bool {
    for (i, value) in values.enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if !value_code(value, out) || out.len() > LONGEST {
            return false;
        }
    }
    true
}

/// A record's fields as code: ` { x: 1, y: 2 }`.
fn fields_code(fields: &[(Rc<str>, Value)], out: &mut String) -> bool {
    out.push_str(" {");
    for (i, (name, value)) in fields.iter().enumerate() {
        out.push_str(if i > 0 { ", " } else { " " });
        let _ = write!(out, "{name}: ");
        if !value_code(value, out) {
            return false;
        }
    }
    out.push_str(if fields.is_empty() { "}" } else { " }" });
    true
}

/// The text of a string literal between its quotes: with `{` and `}` doubled, as they start
/// and end code in it.
fn in_quotes(text: &str) -> String {
    let quoted = format!("{text:?}");
    quoted[1..quoted.len() - 1].replace('{', "{{").replace('}', "}}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn consts_show_values_as_code() {
        let source = "record P { x: Int, y: Str }\nenum Kind { File, Folder { size: Int } }\nconst A = \"{{x}}\\n\"\nconst B: List<U32> = [u32(1), u32(2)]\nconst C = P { x: -1, y: \"\" }\nconst D = (Kind.Folder { size: 2 }, Kind.File, Some('a'), 1.5)\nconst E = bytes([u8(1), u8(255)])\nconst F = bytes(100000)\nprint(A, B, C, D, E, F)\n";
        let all = crate::testing::expanded(&source.into()).unwrap();
        let codes: Vec<String> = all.into_iter().map(|one| one.code).collect();
        assert_eq!(
            codes,
            [
                "const A = \"{{x}}\\n\"",
                "const B: List<U32> = [u32(1), u32(2)]",
                "const C = P { x: -1, y: \"\" }",
                "const D = (Kind.Folder { size: 2 }, Kind.File, Some('a'), 1.5)",
                "const E = bytes([u8(1), u8(255)])",
                "// F is too long to show",
            ]
        );
    }
}
