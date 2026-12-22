//! Records with a byte layout: `record Extent le { block: U32 at 0, ... }`.
//!
//! `le` or `be` after the record's name is the order of its numbers' bytes,
//! and each field says where it is: a number at a byte (`at 4`), Bytes in a
//! range of them (`at 8..24`). Bytes that no field has are left alone.
//!
//! The parser gives such a record these functions, which are plain Squire
//! code, so everything after it (the checker, the interpreter, the
//! compiler) knows nothing of layouts:
//!
//! - `Extent.size() -> Int`: up to the end of its last field.
//! - `Extent.from_bytes(raw, at) -> Result<Extent, Str>`: the one that
//!   starts at byte `at` of `raw`, or an Err if it does not fit there.
//! - `extent.write_to(raw, at)`: write its fields into `raw`, from byte
//!   `at` on. It changes `raw`, as `raw.set_le` does.
//! - `extent.to_bytes() -> Bytes`: its bytes, with zeros in between fields.

use crate::ast::TypeExpr;
use crate::types::Width;
use std::fmt::Write;
use std::ops::Range;
use std::rc::Rc;

/// The parameter of `write_to` that it changes.
pub const CHANGED: &str = "raw";

/// Where the last field can end: the most Bytes can hold.
pub const MAX_SIZE: u64 = 1 << 20;

/// The order of a number's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Little,
    Big,
}

impl Order {
    pub fn named(name: &str) -> Option<Order> {
        match name {
            "le" => Some(Order::Little),
            "be" => Some(Order::Big),
            _ => None,
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Order::Little => "le",
            Order::Big => "be",
        }
    }
}

/// What a field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holds {
    Number(Width),
    Bytes,
}

impl Holds {
    pub fn of(ty: &TypeExpr) -> Option<Holds> {
        match ty {
            TypeExpr::Named(name, args) if args.is_empty() => match &**name {
                "Bytes" => Some(Holds::Bytes),
                name => Width::named(name).map(Holds::Number),
            },
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Field {
    pub name: Rc<str>,
    pub holds: Holds,
    pub bytes: Range<u64>,
}

/// The functions of the record `name`, as source on one line.
pub fn functions(name: &str, order: Order, fields: &[Field]) -> String {
    let size = fields.iter().map(|f| f.bytes.end).max().unwrap_or(0);
    let order = order.suffix();
    let mut reads = String::new();
    let mut writes = String::new();
    for Field {
        name: field,
        holds,
        bytes,
    } in fields
    {
        let (start, end) = (bytes.start, bytes.end);
        let read = match holds {
            Holds::Bytes => format!("raw.slice(at + {start}, at + {end})"),
            Holds::Number(width) => {
                let bits = width.bits();
                let unsigned = match bits {
                    8 => format!("raw[at + {start}]"),
                    _ => format!("raw.u{bits}_{order}(at + {start})"),
                };
                if width.signed() {
                    format!("{unsigned}.signed()")
                } else {
                    unsigned
                }
            }
        };
        let write = match holds {
            Holds::Bytes => {
                let len = end - start;
                format!(
                    "assert(self.{field}.len() == {len}, \"{name}.{field} takes {len} bytes, not {{self.{field}.len()}}\"); \
                     for i in 0..{len} {{ raw[at + {start} + i] = self.{field}[i] }}"
                )
            }
            Holds::Number(_) => format!("raw.set_{order}(at + {start}, self.{field})"),
        };
        write!(reads, "{field}: {read}, ").expect("a String takes all");
        write!(writes, "{write}; ").expect("a String takes all");
    }
    format!(
        "fn {name}.size() -> Int {{ {size} }}; \
         fn {name}.from_bytes(raw: Bytes, at: Int) -> Result<{name}, Str> {{ \
         if at < 0 || at > raw.len() - {size} {{ \
         return Err(\"{name} takes {size} bytes, which do not fit at byte {{at}} of {{raw.len()}}\") }}; \
         Ok({name} {{ {reads} }}) }}; \
         fn {name}.write_to(self, {CHANGED}: Bytes, at: Int) -> Nil {{ \
         assert(at >= 0 && at <= raw.len() - {size}, \"{name} takes {size} bytes, which do not fit at byte {{at}} of {{raw.len()}}\"); \
         {writes} }}; \
         fn {name}.to_bytes(self) -> Bytes {{ var raw = bytes({size}); self.write_to(raw, 0); raw }}"
    )
}
