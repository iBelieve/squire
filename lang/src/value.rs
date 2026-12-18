//! Values, and how they print.

use crate::ast::FnDef;
use crate::interp::Env;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;

/// The longest text a value prints as; longer text ends in `...`.
pub const MAX_TEXT: usize = 64 * 1024;

#[derive(Clone)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<str>),
    /// Lists are shared and can change: `let b = a` makes `b` the same list.
    List(Rc<RefCell<Vec<Value>>>),
    /// `start..end`, end excluded.
    Range(i64, i64),
    Fn(Rc<Closure>),
}

/// A function and the variables it closes over (none at the top level,
/// where it finds globals by name when it runs, so redefining a function
/// changes every caller).
pub struct Closure {
    pub def: Rc<FnDef>,
    pub env: Option<Env>,
}

impl Value {
    pub fn list(items: Vec<Value>) -> Value {
        Value::List(Rc::new(RefCell::new(items)))
    }

    pub fn str(s: &str) -> Value {
        Value::Str(s.into())
    }

    /// How `print` and `str` show the value: strings as they are.
    pub fn display(&self) -> String {
        match self {
            Value::Str(s) => s.to_string(),
            _ => self.repr(),
        }
    }

    /// How the REPL shows the value: strings quoted, as source text.
    pub fn repr(&self) -> String {
        let mut out = String::new();
        self.write_repr(&mut out, 0);
        if out.len() > MAX_TEXT {
            let mut end = MAX_TEXT;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            out.push_str("...");
        }
        out
    }

    fn write_repr(&self, out: &mut String, depth: u32) {
        if out.len() > MAX_TEXT {
            return;
        }
        match self {
            Value::Nil => out.push_str("nil"),
            Value::Bool(b) => _ = write!(out, "{b}"),
            Value::Int(n) => _ = write!(out, "{n}"),
            Value::Float(x) => out.push_str(&float_text(*x)),
            Value::Str(s) => _ = write!(out, "{:?}", &**s),
            Value::List(items) => {
                // A list may hold itself.
                if depth > 16 {
                    out.push_str("[...]");
                    return;
                }
                out.push('[');
                for (i, item) in items.borrow().iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.write_repr(out, depth + 1);
                    if out.len() > MAX_TEXT {
                        return;
                    }
                }
                out.push(']');
            }
            Value::Range(start, end) => _ = write!(out, "{start}..{end}"),
            Value::Fn(f) => {
                let params: Vec<_> = f.def.params.iter().map(|p| &*p.name).collect();
                match &f.def.name {
                    Some(name) => _ = write!(out, "fn {name}({})", params.join(", ")),
                    None => _ = write!(out, "fn({})", params.join(", ")),
                }
            }
        }
    }
}

/// A float as source text: always with a point or an exponent, so it
/// reads back as a float.
pub fn float_text(x: f64) -> String {
    if !x.is_finite() {
        return format!("{x}");
    }
    let magnitude = x.abs();
    if magnitude != 0.0 && !(1e-6..1e16).contains(&magnitude) {
        format!("{x:e}")
    } else if x.fract() == 0.0 {
        format!("{x:.1}")
    } else {
        format!("{x}")
    }
}

/// Whether `a` and `b` are equal: numbers by value (`1 == 1.0`), lists
/// element by element, functions only to themselves.
pub fn equal(a: &Value, b: &Value, depth: u32) -> Result<bool, String> {
    Ok(match (a, b) {
        (Value::Nil, Value::Nil) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a == b,
        (Value::Int(a), Value::Float(b)) | (Value::Float(b), Value::Int(a)) => *a as f64 == *b,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Range(a, b), Value::Range(c, d)) => (a, b) == (c, d),
        (Value::List(a), Value::List(b)) => {
            if Rc::ptr_eq(a, b) {
                return Ok(true);
            }
            if depth > 16 {
                return Err("lists nested too deeply to compare".into());
            }
            let (a, b) = (a.borrow(), b.borrow());
            if a.len() != b.len() {
                return Ok(false);
            }
            for (a, b) in a.iter().zip(b.iter()) {
                if !equal(a, b, depth + 1)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Fn(a), Value::Fn(b)) => Rc::ptr_eq(a, b),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_print_as_source() {
        assert_eq!(Value::Float(1.0).repr(), "1.0");
        assert_eq!(Value::Float(0.5).repr(), "0.5");
        assert_eq!(Value::Float(1e20).repr(), "1e20");
        assert_eq!(Value::Float(-2.5e-9).repr(), "-2.5e-9");
        assert_eq!(Value::Float(f64::NAN).repr(), "NaN");
        let list = Value::list(vec![Value::Int(1), Value::str("a\"b"), Value::Nil]);
        assert_eq!(list.repr(), r#"[1, "a\"b", nil]"#);
        assert_eq!(list.display(), list.repr());
        assert_eq!(Value::str("a\"b").display(), "a\"b");
        assert_eq!(Value::Range(0, 3).repr(), "0..3");
    }

    #[test]
    fn a_list_that_holds_itself_still_prints() {
        let list = Value::list(vec![]);
        let Value::List(items) = &list else { unreachable!() };
        items.borrow_mut().push(list.clone());
        assert!(list.repr().contains("[...]"));
        assert_eq!(equal(&list, &list.clone(), 0), Ok(true));
        // Break the cycle so the test does not leak.
        items.borrow_mut().clear();
    }

    #[test]
    fn long_text_is_cut() {
        let big = Value::list(vec![Value::Int(123456); 100_000]);
        let text = big.repr();
        assert!(text.len() <= MAX_TEXT + 3 && text.ends_with("..."));
    }

    #[test]
    fn equality() {
        assert_eq!(equal(&Value::Int(1), &Value::Float(1.0), 0), Ok(true));
        assert_eq!(equal(&Value::Int(1), &Value::str("1"), 0), Ok(false));
        let a = Value::list(vec![Value::Int(1), Value::list(vec![Value::Nil])]);
        let b = Value::list(vec![Value::Int(1), Value::list(vec![Value::Nil])]);
        assert_eq!(equal(&a, &b, 0), Ok(true));
    }
}
