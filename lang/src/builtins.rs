//! Functions written in Rust: each with its type rule, how the interpreter
//! runs it, and how the compiler compiles it, in one entry, so that no
//! built-in is in one and not the other. The test programs in
//! `lang/programs` must call each with every kind of argument its type
//! rule takes, and run the same both ways (`compile::tests`).

use crate::auto_traits::Auto;
use crate::check::{Checker, Slot, Slots};
use crate::compile::builtins as compiled;
use crate::compile::stream;
use crate::interp::{Interp, range_len};
use crate::types::{Ty, Width};
use crate::value::{Held, Value, float_plain, hash, quote};
use std::rc::Rc;

/// A built-in function.
///
/// A call to one that `walks` its arguments is charged steps for their
/// size (see `Interp::charge`), so walking a big list or string costs its
/// share; one that does other work charges for it itself.
pub struct Builtin {
    pub name: &'static str,
    /// Whether it walks its arguments: false for constant-time ones like
    /// `push`, which must stay cheap on a long list.
    pub walks: bool,
    /// Whether it is a method, called on its first argument (`xs.len()`),
    /// rather than a function (`print(x)`). Only special forms, `min` and
    /// `max` (which treat their arguments alike) and conversions named
    /// after the type they make (`u8(x)`, `str(x)`) are functions; a call in the other form is a type error, so each
    /// has one way to write it.
    pub method: bool,
    /// What a call does besides giving a result, for [`crate::purity`].
    pub effect: Does,
    /// Its signature and what it does, for `:help`.
    pub doc: &'static str,
    /// Its type rule: the argument types to the result type.
    pub check: fn(&mut Checker, &[Ty]) -> Result<Ty, String>,
    pub run: fn(&Interp, Vec<Value>) -> Result<Value, String>,
    /// How the compiler compiles a call of it (`compile::builtins`): every
    /// built-in has all three, so the interpreter and the compiler cannot
    /// differ in which there are.
    pub compile: compiled::Compile,
}

/// What a call of a built-in does, besides giving a result or failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Does {
    Nothing,
    /// It changes its first argument, and puts the others in it.
    Changes,
    /// It calls the functions in its first argument.
    Runs,
    /// It prints.
    Prints,
    /// It lets other code run: other tasks, or what writes a Stream.
    Waits,
}

/// Whether the built-in `name` takes its argument `i` for good, rather
/// than being lent it: `push` and `insert` their item.
pub fn owns(name: &str, i: usize) -> bool {
    item_of(name) == Some(i)
}

/// Which argument of the built-in `name` is the item it puts in the list
/// that is its first, if it does.
pub fn item_of(name: &str) -> Option<usize> {
    match name {
        "push" => Some(1),
        "insert" => Some(2),
        _ => None,
    }
}

impl Builtin {
    /// How a call of it is written, for errors: `xs.len()`, `print(a, b, ...)`.
    pub fn usage(&self) -> &'static str {
        match self.doc.find(')') {
            Some(end) => &self.doc[..=end],
            None => self.doc,
        }
    }
}

pub fn find(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name)
}

/// The arguments of the built-in `name` that a call has to name, like any
/// function's that are side by side and of one type: `xs.slice(start: 1,
/// end: 3)`. The other built-ins' have no names.
pub fn slots(name: &str) -> Slots {
    if !matches!(name, "slice" | "byte_slice" | "substring") {
        return None;
    }
    let slot = |name: &str, twin: &str| Slot {
        name: name.into(),
        twin: Some(twin.into()),
        default: None,
    };
    Some([slot("start", "end"), slot("end", "start")].into())
}

/// How many arguments the built-in function `name` takes where it is
/// passed as a value (`xs.iter().map(u32)`), if it can be: not a method,
/// nor one that is only for the call written with it.
pub fn arity_as_value(name: &str) -> Option<usize> {
    let builtin = find(name).filter(|b| !b.method)?;
    match builtin.name {
        "min" | "max" => Some(2),
        "drop" | "assert" | "todo" | "yield_now" | "at_once" => None,
        name if is_internal(name) => None,
        _ => Some(1),
    }
}

/// Whether the built-in `name` is one only the prelude calls.
pub fn is_internal(name: &str) -> bool {
    name.starts_with("__")
}

/// Built-in functions that change the place their first argument names
/// (a `var`, or a `var` field), with how many arguments each takes:
/// `take(x.f)` gives back an Option's value and leaves None, and
/// `replace(x.f, v)` gives back the old value and puts `v` there. They
/// are not in [`BUILTINS`], so a program may define its own.
pub const PLACE_FORMS: &[(&str, usize)] = &[("take", 1), ("replace", 2)];

/// Whether a call of `name` with `args` arguments is one of [`PLACE_FORMS`].
pub fn is_place_form(name: &str, args: usize) -> bool {
    PLACE_FORMS.contains(&(name, args))
}

pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "print",
        walks: true,
        method: false,
        effect: Does::Prints,
        compile: compiled::print,
        doc: "print(a, b, ...)    print values, separated by spaces",
        check: |_, _| Ok(Ty::Nil),
        run: |interp, args| {
            let text: Vec<String> = args.iter().map(Value::display).collect();
            let text = text.join(" ");
            interp.charge_builtin(text.len())?;
            interp.print(&text)?;
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "drop",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::drop,
        doc: "drop(x)             end the resource x now (its drop method runs)",
        check: |_, args| {
            arity(args, 1)?;
            Ok(Ty::Nil)
        },
        // The interpreter drops it before it gets here; anything else has
        // nothing to end.
        run: |_, _| Ok(Value::Nil),
    },
    Builtin {
        name: "str",
        walks: true,
        method: false,
        effect: Does::Nothing,
        compile: compiled::str,
        doc: "str(x) -> Str       x as text",
        check: |_, args| {
            arity(args, 1)?;
            Ok(Ty::Str)
        },
        run: |interp, args| {
            let text = args[0].display();
            interp.charge_builtin(text.len())?;
            Ok(Value::str(&text))
        },
    },
    Builtin {
        name: "len",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::len,
        doc: "xs.len() -> Int     the length of a list, Bytes or range (a string has byte_len and char_len)",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::List(_) | Ty::Bytes | Ty::Range => Ok(Ty::Int),
                Ty::Str => Err(STR_UNITS.into()),
                ty => Err(format!("takes a list, Bytes or range, not {}", c.display(&ty))),
            }
        },
        run: |_, args| {
            let len = match &args[0] {
                Value::List(items) => items.borrow().len() as i64,
                Value::Bytes(bytes) => bytes.borrow().len() as i64,
                Value::Range(start, end) => range_len(*start, *end),
                _ => return Err("bad argument".into()),
            };
            Ok(Value::Int(len))
        },
    },
    Builtin {
        name: "byte_len",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::byte_len,
        doc: "s.byte_len() -> Int  how many bytes the string s's UTF-8 takes",
        check: |c, args| {
            arity(args, 1)?;
            c.want(&args[0], &Ty::Str, "the string")?;
            Ok(Ty::Int)
        },
        run: |_, args| match &args[0] {
            Value::Str(s) => Ok(Value::Int(s.len() as i64)),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "char_len",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::char_len,
        doc: "s.char_len() -> Int  how many characters the string s holds (walks it)",
        check: |c, args| {
            arity(args, 1)?;
            c.want(&args[0], &Ty::Str, "the string")?;
            Ok(Ty::Int)
        },
        run: |_, args| match &args[0] {
            Value::Str(s) => Ok(Value::Int(s.chars().count() as i64)),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "byte_at",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::byte_at,
        doc: "s.byte_at(i) -> U8  byte i of the string s's UTF-8",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::Str, "the string")?;
            c.want(&args[1], &Ty::Int, "the index")?;
            Ok(Ty::Sized(Width::U8))
        },
        run: |_, args| {
            let (Value::Str(s), Value::Int(i)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            let i = in_range(*i, s.len())?;
            Ok(Value::of_bits(Width::U8, s.as_bytes()[i].into()))
        },
    },
    Builtin {
        name: "char_at",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::char_at,
        doc: "s.char_at(i) -> Char   character i of the string s (walks it)",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::Str, "the string")?;
            c.want(&args[1], &Ty::Int, "the index")?;
            Ok(Ty::Char)
        },
        run: |_, args| {
            let (Value::Str(s), Value::Int(i)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            let i = in_range(*i, s.chars().count())?;
            Ok(Value::Char(s.chars().nth(i).expect("in range")))
        },
    },
    Builtin {
        name: "char_at_byte",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::char_at_byte,
        doc: "s.char_at_byte(i) -> Char   the character starting at byte i of the string s",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::Str, "the string")?;
            c.want(&args[1], &Ty::Int, "the index")?;
            Ok(Ty::Char)
        },
        run: |_, args| {
            let (Value::Str(s), Value::Int(i)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            let i = in_range(*i, s.len())?;
            at_char(s, i)?;
            Ok(Value::Char(s[i..].chars().next().expect("a character")))
        },
    },
    Builtin {
        name: "byte_slice",
        // It charges for the part it copies, not the whole string.
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::byte_slice,
        doc: "s.byte_slice(start: a, end: b) -> Str   bytes a to b (not included) of the string s",
        check: str_slice,
        run: |interp, args| {
            let (Value::Str(s), Value::Int(start), Value::Int(end)) = (&args[0], &args[1], &args[2]) else {
                return Err("bad arguments".into());
            };
            let (start, end) = within(*start, *end, s.len())?;
            interp.charge_builtin(end - start)?;
            at_char(s, start)?;
            at_char(s, end)?;
            Ok(Value::str(&s[start..end]))
        },
    },
    Builtin {
        name: "substring",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::substring,
        doc: "s.substring(start: a, end: b) -> Str   characters a to b (not included) of the string s",
        check: str_slice,
        run: |_, args| {
            let (Value::Str(s), Value::Int(start), Value::Int(end)) = (&args[0], &args[1], &args[2]) else {
                return Err("bad arguments".into());
            };
            let (start, end) = within(*start, *end, s.chars().count())?;
            Ok(Value::str(
                &s.chars().skip(start).take(end - start).collect::<String>(),
            ))
        },
    },
    Builtin {
        name: "push",
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::push,
        doc: "xs.push(x)          add x to the end of the list (or Bytes) xs",
        check: |c, args| {
            arity(args, 2)?;
            if c.resolve(&args[0]) == Ty::Bytes {
                c.want(&args[1], &Ty::Sized(Width::U8), "the byte")?;
                return Ok(Ty::Nil);
            }
            c.want(&args[0], &Ty::list(args[1].clone()), "the list")?;
            Ok(Ty::Nil)
        },
        run: |_, mut args| {
            let item = args.pop().expect("two arguments");
            if let Value::Bytes(bytes) = &args[0] {
                let Value::Sized(Width::U8, byte) = item else {
                    return Err("bad argument".into());
                };
                let mut bytes = bytes.borrow_mut();
                Interp::check_len(bytes.len() + 1)?;
                bytes.push(byte as u8);
                return Ok(Value::Nil);
            }
            let Value::List(items) = &args[0] else {
                return Err("bad argument".into());
            };
            items.changeable()?;
            let mut items = items.borrow_mut();
            Interp::check_len(items.len() + 1)?;
            items.push(item);
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "insert",
        // It charges for the items it moves: few near the end.
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::insert,
        doc: "xs.insert(i, x)     put x in the list xs before item i (or at the end, if i is its length)",
        check: |c, args| {
            arity(args, 3)?;
            c.want(&args[0], &Ty::list(args[2].clone()), "the list")?;
            c.want(&args[1], &Ty::Int, "the index")?;
            Ok(Ty::Nil)
        },
        run: |interp, mut args| {
            let item = args.pop().expect("three arguments");
            let (Value::List(items), Value::Int(i)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            items.changeable()?;
            let mut items = items.borrow_mut();
            let len = items.len();
            let at = match usize::try_from(*i) {
                Ok(at) if at <= len => at,
                _ => return Err(format!("index {i} is out of range (the length is {len})")),
            };
            interp.charge_builtin(len - at)?;
            Interp::check_len(len + 1)?;
            items.insert(at, item);
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "push_str",
        // It charges for what it copies: not for the Bytes, which can be
        // long, so that building a string costs what is pushed.
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::push_str,
        doc: "b.push_str(s)       add the UTF-8 bytes of the string s to the end of the Bytes b",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::Bytes, "the Bytes")?;
            c.want(&args[1], &Ty::Str, "the string")?;
            Ok(Ty::Nil)
        },
        run: |interp, args| {
            let (Value::Bytes(bytes), Value::Str(s)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            interp.charge_builtin(s.len())?;
            let mut bytes = bytes.borrow_mut();
            Interp::check_len(bytes.len() + s.len())?;
            bytes.extend_from_slice(s.as_bytes());
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "push_bytes",
        // As push_str, it charges for what it copies.
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::push_bytes,
        doc: "b.push_bytes(more)  add a copy of the Bytes more to the end of the Bytes b",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::Bytes, "the Bytes")?;
            c.want(&args[1], &Ty::Bytes, "the Bytes to add")?;
            Ok(Ty::Nil)
        },
        run: |interp, args| {
            let (Value::Bytes(bytes), Value::Bytes(more)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            interp.charge_builtin(more.borrow().len())?;
            // A copy first: they can be the same Bytes.
            let more = more.borrow().clone();
            let mut bytes = bytes.borrow_mut();
            Interp::check_len(bytes.len() + more.len())?;
            bytes.extend_from_slice(&more);
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "pop",
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::pop,
        doc: "xs.pop() -> T       take the last item off the list (or Bytes) xs",
        check: |c, args| {
            arity(args, 1)?;
            if c.resolve(&args[0]) == Ty::Bytes {
                return Ok(Ty::Sized(Width::U8));
            }
            let item = c.fresh();
            c.want(&args[0], &Ty::list(item.clone()), "the list")?;
            Ok(item)
        },
        run: |_, args| match &args[0] {
            Value::List(items) => {
                items.changeable()?;
                items.borrow_mut().pop().ok_or_else(|| "the list is empty".into())
            }
            Value::Bytes(bytes) => match bytes.borrow_mut().pop() {
                Some(byte) => Ok(Value::of_bits(Width::U8, byte.into())),
                None => Err("the Bytes are empty".into()),
            },
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "cursor",
        walks: false,
        method: true,
        // The Iter's code counts where the Iter is made.
        effect: Does::Nothing,
        compile: compiled::cursor,
        doc: "it.cursor() -> Cursor<T>  the Iter it, to ask for its items one at a time: let c = it.cursor(), then c.next()",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::Iter(item, eff) => {
                    c.iter_never_suspends(&eff)?;
                    Ok(Ty::Cursor(item))
                }
                ty => Err(format!("takes an Iter, not {}", c.display(&ty))),
            }
        },
        run: |_, args| match &args[0] {
            Value::Iter(it) => Ok(Value::Cursor(Rc::new(crate::interp::Pull::new(it.clone())))),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "next",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::next,
        doc: "c.next() -> Option<T>  the next item of the cursor c (from it.cursor()), or None once its Iter is done",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::Cursor(item) => Ok(Ty::option((*item).clone())),
                ty => Err(format!("takes a cursor (it.cursor()), not {}", c.display(&ty))),
            }
        },
        // A cursor runs its Iter's code: the interpreter does that itself.
        run: |_, _| Err("bad argument".into()),
    },
    Builtin {
        name: "list",
        walks: true,
        method: false,
        effect: Does::Nothing,
        compile: compiled::list,
        doc: "list(x) -> List     a new list of a range's Ints, a string's characters, a list's items or Bytes' U8s",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::Range => Ok(Ty::list(Ty::Int)),
                Ty::Bytes => Ok(Ty::list(Ty::Sized(Width::U8))),
                Ty::Str => Ok(Ty::list(Ty::Char)),
                ty @ Ty::List(_) => Ok(ty),
                ty => Err(format!("takes a range, string or list, not {}", c.display(&ty))),
            }
        },
        run: |interp, args| {
            Ok(Value::list(match &args[0] {
                Value::Range(start, end) => {
                    let len = range_len(*start, *end);
                    Interp::check_len(usize::try_from(len).unwrap_or(usize::MAX))?;
                    interp.charge_builtin(len as usize)?;
                    (*start..*end).map(Value::Int).collect()
                }
                Value::Str(s) => s.chars().map(Value::Char).collect(),
                Value::List(items) => items.borrow().clone(),
                Value::Bytes(bytes) => bytes
                    .borrow()
                    .iter()
                    .map(|b| Value::of_bits(Width::U8, (*b).into()))
                    .collect(),
                _ => return Err("bad argument".into()),
            }))
        },
    },
    Builtin {
        name: "int",
        walks: true,
        method: false,
        effect: Does::Nothing,
        compile: compiled::int,
        doc: "int(x) -> Int       an integer, a Float (rounded toward zero), a Char's code point or a Str as an Int",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                _ if c.is_integer(&args[0]) => Ok(Ty::Int),
                _ if c.is_char(&args[0]) => Ok(Ty::Int),
                Ty::Float | Ty::Str => Ok(Ty::Int),
                ty => Err(format!(
                    "takes an integer, Float, Char or Str, not {}",
                    c.display(&ty)
                )),
            }
        },
        run: |_, args| match &args[0] {
            Value::Int(n) => Ok(Value::Int(*n)),
            Value::Sized(..) | Value::Char(_) => convert(&args[0], Width::S64),
            // From -2^63 to the last Float before 2^63.
            Value::Float(x) if (-TWO_TO_63..TWO_TO_63).contains(x) => Ok(Value::Int(*x as i64)),
            Value::Float(x) => Err(format!("{} does not fit in an Int", float_plain(*x))),
            Value::Str(s) => crate::text::parse_int(s.as_bytes())
                .map(Value::Int)
                .ok_or_else(|| format!("{} is not an Int", quote(s))),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "float",
        walks: true,
        method: false,
        effect: Does::Nothing,
        compile: compiled::float,
        doc: "float(x) -> Float   an integer or a Str as a Float",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                _ if c.is_integer(&args[0]) => Ok(Ty::Float),
                Ty::Float | Ty::Str => Ok(Ty::Float),
                ty => Err(format!("takes an integer or Str, not {}", c.display(&ty))),
            }
        },
        run: |_, args| match &args[0] {
            Value::Int(n) => Ok(Value::Float(*n as f64)),
            Value::Sized(width, bits) => Ok(Value::Float(width.value(*bits) as f64)),
            Value::Float(x) => Ok(Value::Float(*x)),
            Value::Str(s) => crate::text::parse_float(s.as_bytes())
                .map(Value::Float)
                .ok_or_else(|| format!("{} is not a Float", quote(s))),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "join",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::join,
        doc: "xs.join(sep) -> Str   the strings in xs with sep between",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::list(Ty::Str), "the list")?;
            c.want(&args[1], &Ty::Str, "the separator")?;
            Ok(Ty::Str)
        },
        run: |_, args| {
            let (Value::List(items), Value::Str(sep)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            let mut out = String::new();
            for (i, item) in items.borrow().iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                out.push_str(&item.display());
                Interp::check_len(out.len())?;
            }
            Ok(Value::str(&out))
        },
    },
    Builtin {
        name: "split",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::split,
        doc: "s.split(sep) -> List<Str>   s cut at each sep",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::Str, "the string")?;
            c.want(&args[1], &Ty::Str, "the separator")?;
            Ok(Ty::list(Ty::Str))
        },
        run: |_, args| {
            let (Value::Str(s), Value::Str(sep)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            if sep.is_empty() {
                return Err("the separator is empty".into());
            }
            Ok(Value::list(s.split(&**sep).map(Value::str).collect()))
        },
    },
    Builtin {
        name: "abs",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::abs,
        doc: "x.abs()             the size of an integer or Float",
        check: |c, args| {
            arity(args, 1)?;
            number(c, &args[0])
        },
        run: |_, args| match &args[0] {
            value @ (Value::Int(_) | Value::Sized(..)) => {
                let (width, n) = value.int().expect("an integer");
                Value::of_int(width, n.abs()).ok_or_else(|| format!("{} overflow", width.name()))
            }
            Value::Float(x) => Ok(Value::Float(x.abs())),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "min",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::min,
        doc: "min(a, b)           the smaller of two integers, Floats, Chars or Strs",
        check: |c, args| ordered_pair(c, args),
        run: |_, args| Ok(pick(args, true)),
    },
    Builtin {
        name: "max",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::max,
        doc: "max(a, b)           the larger of two integers, Floats, Chars or Strs",
        check: |c, args| ordered_pair(c, args),
        run: |_, args| Ok(pick(args, false)),
    },
    Builtin {
        name: "sqrt",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::sqrt,
        doc: "x.sqrt() -> Float   the square root of a Float",
        check: |c, args| {
            arity(args, 1)?;
            c.want(&args[0], &Ty::Float, "the argument")?;
            Ok(Ty::Float)
        },
        run: |_, args| match &args[0] {
            Value::Float(x) => Ok(Value::Float(x.sqrt())),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "sort",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::sort,
        doc: "xs.sort() -> List   a sorted copy of a list of integers, Floats, Chars or Strs",
        check: |c, args| {
            arity(args, 1)?;
            let item = c.fresh();
            c.want(&args[0], &Ty::list(item.clone()), "the argument")?;
            match c.resolve(&item) {
                _ if c.is_integer(&item) => Ok(args[0].clone()),
                ty if c.is_ordered(&ty) => Ok(args[0].clone()),
                ty @ Ty::Param(_) => c.require(&ty, Auto::Ord).map(|()| args[0].clone()),
                Ty::Var(_) => Err("cannot tell what the list holds: add a type".into()),
                ty => Err(format!("cannot sort {}s", c.display(&ty))),
            }
        },
        run: |_, args| {
            let Value::List(items) = &args[0] else {
                return Err("bad argument".into());
            };
            let mut items = items.borrow().clone();
            items.sort_by(|a, b| match (a, b) {
                (Value::Int(a), Value::Int(b)) => a.cmp(b),
                (Value::Sized(..), Value::Sized(..)) => a.int().map(|i| i.1).cmp(&b.int().map(|i| i.1)),
                (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
                (Value::Str(a), Value::Str(b)) => a.cmp(b),
                (Value::Char(a), Value::Char(b)) => a.cmp(b),
                _ => std::cmp::Ordering::Equal,
            });
            Ok(Value::list(items))
        },
    },
    Builtin {
        name: "slice",
        // It charges for the part it copies, not the whole list.
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::slice,
        doc: "xs.slice(start: a, end: b)   items a to b (not included) of a list or Bytes, also written xs[a..b]",
        check: |c, args| {
            arity(args, 3)?;
            c.want(&args[1], &Ty::Int, "the start")?;
            c.want(&args[2], &Ty::Int, "the end")?;
            match c.resolve(&args[0]) {
                ty @ (Ty::List(_) | Ty::Bytes) => Ok(ty),
                Ty::Str => Err(STR_UNITS.into()),
                ty => Err(format!("takes a list or Bytes, not {}", c.display(&ty))),
            }
        },
        run: |interp, args| {
            let (Value::Int(start), Value::Int(end)) = (&args[1], &args[2]) else {
                return Err("bad arguments".into());
            };
            let bounds = |len: usize| {
                let (start, end) = within(*start, *end, len)?;
                interp.charge_builtin(end - start)?;
                Ok::<_, String>((start, end))
            };
            match &args[0] {
                Value::List(items) => {
                    let items = items.borrow();
                    let (start, end) = bounds(items.len())?;
                    Ok(Value::list(items[start..end].to_vec()))
                }
                Value::Bytes(bytes) => {
                    let bytes = bytes.borrow();
                    let (start, end) = bounds(bytes.len())?;
                    Ok(Value::bytes(bytes[start..end].to_vec()))
                }
                _ => Err("bad argument".into()),
            }
        },
    },
    Builtin {
        name: "assert",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::assert,
        doc: "assert(ok: Bool, why: Str)   stop with an error unless ok",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::Bool, "the condition")?;
            c.want(&args[1], &Ty::Str, "the message")?;
            Ok(Ty::Nil)
        },
        run: |_, args| match (&args[0], &args[1]) {
            (Value::Bool(true), _) => Ok(Value::Nil),
            (_, why) => Err(why.display()),
        },
    },
    Builtin {
        name: "todo",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::todo,
        doc: "todo() or todo(note: Str)   code not written yet: fits any type and fails when it runs; squire check lists it, and CI refuses it",
        check: |c, args| {
            if args.len() > 1 {
                return Err(format!("takes a note or nothing, not {} arguments", args.len()));
            }
            if let Some(note) = args.first() {
                c.want(note, &Ty::Str, "the note")?;
            }
            Ok(c.note_todo())
        },
        run: |_, args| match args.first() {
            Some(note) => Err(note.display()),
            None => Err("not written yet".into()),
        },
    },
    Builtin {
        name: "yield_now",
        walks: false,
        method: false,
        effect: Does::Waits,
        compile: compiled::yield_now,
        doc: "yield_now()         let the other tasks waiting to run run first (it suspends: await yield_now())",
        check: |c, args| {
            arity(args, 0)?;
            c.suspends_here("yield_now")?;
            Ok(Ty::Nil)
        },
        // The interpreter's scheduler runs it (`interp::Interp::yield_now`).
        run: |_, _| Err("runs only in a task".into()),
    },
    Builtin {
        name: "at_once",
        walks: false,
        method: false,
        effect: Does::Runs,
        compile: compiled::at_once,
        doc: "at_once(fs) -> List<T>  run the functions fs at once, for their results in order: each runs until it first waits, in turn, then all wait for the slowest (await it if any can suspend)",
        check: |c, args| {
            arity(args, 1)?;
            let result = c.fresh();
            let task = c.fresh_fn(vec![], result.clone());
            c.want(&args[0], &Ty::list(task.clone()), "the functions")?;
            if c.affine(&result) {
                return Err(format!(
                    "the functions give back {}, a resource: at_once cannot hold them (not yet)",
                    c.display(&result)
                ));
            }
            c.calls(&task, "at_once")?;
            Ok(Ty::list(result))
        },
        // The interpreter's scheduler runs it (`interp::Interp::at_once`).
        run: |_, _| Err("runs only in a task".into()),
    },
    Builtin {
        name: "__written",
        walks: false,
        method: false,
        effect: Does::Waits,
        compile: stream::written,
        doc: "__written(w) -> Bool  run the Stream's writer w until it yields (true) or ends",
        check: |c, args| {
            of_writer(c, args)?;
            c.suspends_here("a Stream")?;
            Ok(Ty::Bool)
        },
        // The interpreter runs it (`interp::Interp::call_builtin`).
        run: |_, _| Err("runs only in a Stream".into()),
    },
    Builtin {
        name: "__item",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: stream::given,
        doc: "__item(w) -> T      what the writer w yielded",
        check: |c, args| {
            of_writer(c, args)?;
            Ok(c.fresh())
        },
        // The interpreter runs it (`interp::Interp::call_builtin`).
        run: |_, _| Err("runs only in a Stream".into()),
    },
    Builtin {
        name: "__outcome",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: stream::given,
        doc: "__outcome(w) -> Result<Nil, E>  how the writer w, which ended, did",
        check: |c, args| {
            of_writer(c, args)?;
            Ok(Ty::result(Ty::Nil, c.fresh()))
        },
        // The interpreter runs it (`interp::Interp::call_builtin`).
        run: |_, _| Err("runs only in a Stream".into()),
    },
    Builtin {
        name: "__stop",
        walks: false,
        method: false,
        effect: Does::Waits,
        compile: stream::stop,
        doc: "__stop(w)           end the writer w at the yield where it waits",
        check: |c, args| {
            of_writer(c, args)?;
            Ok(Ty::Nil)
        },
        // The interpreter runs it (`interp::Interp::call_builtin`).
        run: |_, _| Err("runs only in a Stream".into()),
    },
    Builtin {
        name: "u8",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u8,
        doc: "u8(x) -> U8         an integer as a U8 (0 to 255); an error if it does not fit",
        check: |c, args| to_width(c, args, Width::U8),
        run: |_, args| convert(&args[0], Width::U8),
    },
    Builtin {
        name: "u16",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u16,
        doc: "u16(x) -> U16       an integer as a U16; also u32, u64, s8, s16, s32 and int",
        check: |c, args| to_width(c, args, Width::U16),
        run: |_, args| convert(&args[0], Width::U16),
    },
    Builtin {
        name: "u32",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u32,
        doc: "u32(x) -> U32       an integer as a U32",
        check: |c, args| to_width(c, args, Width::U32),
        run: |_, args| convert(&args[0], Width::U32),
    },
    Builtin {
        name: "u64",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u64,
        doc: "u64(x) -> U64       an integer as a U64",
        check: |c, args| to_width(c, args, Width::U64),
        run: |_, args| convert(&args[0], Width::U64),
    },
    Builtin {
        name: "s8",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::s8,
        doc: "s8(x) -> S8         an integer as an S8 (-128 to 127)",
        check: |c, args| to_width(c, args, Width::S8),
        run: |_, args| convert(&args[0], Width::S8),
    },
    Builtin {
        name: "s16",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::s16,
        doc: "s16(x) -> S16       an integer as an S16",
        check: |c, args| to_width(c, args, Width::S16),
        run: |_, args| convert(&args[0], Width::S16),
    },
    Builtin {
        name: "s32",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::s32,
        doc: "s32(x) -> S32       an integer as an S32",
        check: |c, args| to_width(c, args, Width::S32),
        run: |_, args| convert(&args[0], Width::S32),
    },
    Builtin {
        name: "char",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::char,
        doc: "char(n) -> Char     the character with code point n; an error if there is none",
        check: |c, args| {
            arity(args, 1)?;
            integer(c, &args[0], "the code point")?;
            Ok(Ty::Char)
        },
        run: |_, args| {
            let Value::Int(n) = convert(&args[0], Width::S64)? else {
                return Err("bad argument".into());
            };
            u32::try_from(n)
                .ok()
                .and_then(char::from_u32)
                .map(Value::Char)
                .ok_or_else(|| format!("{n} is not a character's code point"))
        },
    },
    Builtin {
        name: "signed",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::reinterpret,
        doc: "x.signed()          the same bits as a signed integer: S8 for a U8, Int for a U64",
        check: |c, args| {
            arity(args, 1)?;
            match c.concrete(&args[0]).width() {
                Some(w) if !w.signed() => Ok(w.flip().ty()),
                _ => Err(format!("takes an unsigned integer, not {}", c.display(&args[0]))),
            }
        },
        run: |_, args| match args[0].bits() {
            Some((width, bits)) => Ok(Value::of_bits(width.flip(), bits)),
            None => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "unsigned",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::reinterpret,
        doc: "x.unsigned()        the same bits as an unsigned integer: U8 for an S8, U64 for an Int",
        check: |c, args| {
            arity(args, 1)?;
            match c.concrete(&args[0]).width() {
                Some(w) if w.signed() => Ok(w.flip().ty()),
                _ => Err(format!("takes a signed integer, not {}", c.display(&args[0]))),
            }
        },
        run: |_, args| match args[0].bits() {
            Some((width, bits)) => Ok(Value::of_bits(width.flip(), bits)),
            None => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "wrapping_add",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::wrapping_add,
        doc: "a.wrapping_add(b)   a + b, wrapping around instead of overflowing",
        check: wrapping,
        run: |_, args| wrap(&args, i128::wrapping_add),
    },
    Builtin {
        name: "wrapping_sub",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::wrapping_sub,
        doc: "a.wrapping_sub(b)   a - b, wrapping around instead of overflowing",
        check: wrapping,
        run: |_, args| wrap(&args, i128::wrapping_sub),
    },
    Builtin {
        name: "wrapping_mul",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::wrapping_mul,
        doc: "a.wrapping_mul(b)   a * b, wrapping around instead of overflowing",
        check: wrapping,
        run: |_, args| wrap(&args, i128::wrapping_mul),
    },
    Builtin {
        name: "hex",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::hex,
        doc: "x.hex() -> Str      an integer's bits or Bytes in hex; a sized integer has all its digits",
        check: |c, args| {
            arity(args, 1)?;
            if c.resolve(&args[0]) == Ty::Bytes {
                return Ok(Ty::Str);
            }
            integer(c, &args[0], "the argument")?;
            Ok(Ty::Str)
        },
        run: |interp, args| match &args[0] {
            Value::Int(n) => Ok(Value::str(&format!("{n:x}"))),
            Value::Sized(width, bits) => Ok(Value::str(&format!(
                "{bits:0digits$x}",
                digits = width.bits() as usize / 4
            ))),
            Value::Bytes(bytes) => {
                let bytes = bytes.borrow();
                Interp::check_len(bytes.len() * 2)?;
                interp.charge_builtin(bytes.len())?;
                let mut text = String::with_capacity(bytes.len() * 2);
                for byte in bytes.iter() {
                    text.push_str(&format!("{byte:02x}"));
                }
                Ok(Value::str(&text))
            }
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "hash",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::hash,
        doc: "x.hash() -> Int     a number that is the same for equal values: what a Map finds its keys by",
        check: |c, args| {
            arity(args, 1)?;
            if let Ty::Var(_) = c.resolve(&args[0]) {
                return Err("cannot tell the type of this: add a type".into());
            }
            c.require(&args[0], Auto::Hash)?;
            Ok(Ty::Int)
        },
        run: |interp, args| {
            let mut work = 0;
            let hash = hash(&args[0], &mut work)?;
            interp.charge_builtin(work)?;
            Ok(Value::Int(hash))
        },
    },
    Builtin {
        name: "bytes",
        walks: true,
        method: false,
        effect: Does::Nothing,
        compile: compiled::bytes,
        doc: "bytes(x) -> Bytes   new Bytes: x zeros (an Int), a List<U8>'s, a Str's UTF-8, or a copy",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::Str | Ty::Bytes => {}
                Ty::List(_) => c.want(&args[0], &Ty::list(Ty::Sized(Width::U8)), "the list")?,
                _ if c.is_integer(&args[0]) => c.want(&args[0], &Ty::Int, "the length")?,
                Ty::Var(_) if !c.is_char(&args[0]) => {
                    return Err("cannot tell what to make Bytes of: add a type".into());
                }
                ty => {
                    return Err(format!(
                        "takes an Int, a List<U8>, a Str or Bytes, not {}",
                        c.display(&ty)
                    ));
                }
            }
            Ok(Ty::Bytes)
        },
        run: |interp, args| {
            Ok(Value::bytes(match &args[0] {
                Value::Int(n) => {
                    let n = usize::try_from(*n).map_err(|_| format!("cannot make {n} bytes"))?;
                    Interp::check_len(n)?;
                    interp.charge_builtin(n)?;
                    vec![0; n]
                }
                Value::List(items) => items
                    .borrow()
                    .iter()
                    .map(|item| match item {
                        Value::Sized(Width::U8, byte) => Ok(*byte as u8),
                        _ => Err("bad argument".to_string()),
                    })
                    .collect::<Result<_, _>>()?,
                Value::Str(s) => s.as_bytes().to_vec(),
                Value::Bytes(bytes) => bytes.borrow().clone(),
                _ => return Err("bad argument".into()),
            }))
        },
    },
    Builtin {
        name: "utf8",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::utf8,
        doc: "b.utf8() -> Option<Str>   Bytes as text, or None if they are not UTF-8",
        check: |c, args| {
            arity(args, 1)?;
            c.want(&args[0], &Ty::Bytes, "the argument")?;
            Ok(Ty::option(Ty::Str))
        },
        run: |_, args| {
            let Value::Bytes(bytes) = &args[0] else {
                return Err("bad argument".into());
            };
            Ok(match std::str::from_utf8(&bytes.borrow()) {
                Ok(text) => Value::Case("Option.Some".into(), Some(Held::new(Value::str(text)))),
                Err(_) => Value::Case("Option.None".into(), None),
            })
        },
    },
    Builtin {
        name: "u16_be",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u16_be,
        doc: "b.u16_be(at) -> U16   the big-endian U16 at byte at of b; also u32_be, u64_be",
        check: |c, args| read_check(c, args, Width::U16),
        run: |_, args| read(&args, Width::U16, true),
    },
    Builtin {
        name: "u16_le",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u16_le,
        doc: "b.u16_le(at) -> U16   the little-endian U16 at byte at of b; also u32_le, u64_le",
        check: |c, args| read_check(c, args, Width::U16),
        run: |_, args| read(&args, Width::U16, false),
    },
    Builtin {
        name: "u32_be",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u32_be,
        doc: "b.u32_be(at) -> U32",
        check: |c, args| read_check(c, args, Width::U32),
        run: |_, args| read(&args, Width::U32, true),
    },
    Builtin {
        name: "u32_le",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u32_le,
        doc: "b.u32_le(at) -> U32",
        check: |c, args| read_check(c, args, Width::U32),
        run: |_, args| read(&args, Width::U32, false),
    },
    Builtin {
        name: "u64_be",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u64_be,
        doc: "b.u64_be(at) -> U64",
        check: |c, args| read_check(c, args, Width::U64),
        run: |_, args| read(&args, Width::U64, true),
    },
    Builtin {
        name: "u64_le",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u64_le,
        doc: "b.u64_le(at) -> U64",
        check: |c, args| read_check(c, args, Width::U64),
        run: |_, args| read(&args, Width::U64, false),
    },
    Builtin {
        name: "set_be",
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::set_be,
        doc: "b.set_be(at, x)     write the integer x into b at byte at, big-endian, in as many bytes as its type has",
        check: write_check,
        run: |_, args| write(&args, true),
    },
    Builtin {
        name: "set_le",
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::set_le,
        doc: "b.set_le(at, x)     write x little-endian, like set_be",
        check: write_check,
        run: |_, args| write(&args, false),
    },
    Builtin {
        name: "set_bytes",
        // It charges for what it copies.
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::set_bytes,
        doc: "b.set_bytes(at, from)   write the Bytes from over those of b from byte at on",
        check: |c, args| {
            arity(args, 3)?;
            c.want(&args[0], &Ty::Bytes, "the Bytes")?;
            c.want(&args[1], &Ty::Int, "where to write")?;
            c.want(&args[2], &Ty::Bytes, "the Bytes to write")?;
            Ok(Ty::Nil)
        },
        run: |interp, args| {
            let (Value::Bytes(bytes), Value::Bytes(from)) = (&args[0], &args[2]) else {
                return Err("bad arguments".into());
            };
            interp.charge_builtin(from.borrow().len())?;
            // A copy first: they can be the same Bytes.
            let from = from.borrow().clone();
            let mut bytes = bytes.borrow_mut();
            let at = place(&bytes, &args[1], from.len())?;
            bytes[at].copy_from_slice(&from);
            Ok(Value::Nil)
        },
    },
];
/// Why `s.len()` and `s.slice(...)` take no string: it has two units.
/// The first Float above every Int.
const TWO_TO_63: f64 = 9223372036854775808.0;

const STR_UNITS: &str = "a string counts in bytes or in characters: say which, with s.byte_len() or s.char_len(), s.byte_slice(start: a, end: b) or s.substring(start: a, end: b)";

/// `i` as an index into something `len` long, if it is one.
fn in_range(i: i64, len: usize) -> Result<usize, String> {
    match usize::try_from(i) {
        Ok(i) if i < len => Ok(i),
        _ => Err(format!("index {i} is out of range (the length is {len})")),
    }
}

/// `start..end` within `0..len`, if it is.
fn within(start: i64, end: i64, len: usize) -> Result<(usize, usize), String> {
    if 0 <= start && start <= end && end as u64 <= len as u64 {
        Ok((start as usize, end as usize))
    } else {
        Err(format!("{start}..{end} is not within 0..{len}"))
    }
}

/// That byte `i` of `s` starts a character (or is its end).
fn at_char(s: &str, i: usize) -> Result<(), String> {
    match s.is_char_boundary(i) {
        true => Ok(()),
        false => Err(format!("byte {i} is inside a character")),
    }
}

/// The type rule of `byte_slice` and `substring`.
fn str_slice(c: &mut Checker, args: &[Ty]) -> Result<Ty, String> {
    arity(args, 3)?;
    c.want(&args[0], &Ty::Str, "the string")?;
    c.want(&args[1], &Ty::Int, "the start")?;
    c.want(&args[2], &Ty::Int, "the end")?;
    Ok(Ty::Str)
}

fn arity(args: &[Ty], n: usize) -> Result<(), String> {
    if args.len() == n {
        return Ok(());
    }
    Err(format!(
        "takes {n} argument{}, not {}",
        if n == 1 { "" } else { "s" },
        args.len()
    ))
}

fn number(c: &mut Checker, ty: &Ty) -> Result<Ty, String> {
    match c.resolve(ty) {
        _ if c.is_integer(ty) => Ok(ty.clone()),
        ty @ Ty::Float => Ok(ty),
        ty => Err(format!("takes an integer or Float, not {}", c.display(&ty))),
    }
}

/// An integer type, or an unknown that must be one.
fn integer(c: &mut Checker, ty: &Ty, what: &str) -> Result<Ty, String> {
    if c.is_integer(ty) {
        return Ok(c.resolve(ty));
    }
    let int = c.fresh_int();
    if c.unify(ty, &int) {
        return Ok(int);
    }
    Err(format!("{what} should be an integer, not {}", c.display(ty)))
}

/// The type rule of a conversion to `width`: from any integer, or a
/// Char (its code point).
fn to_width(c: &mut Checker, args: &[Ty], width: Width) -> Result<Ty, String> {
    arity(args, 1)?;
    if c.is_char(&args[0]) {
        return Ok(width.ty());
    }
    // (A literal argument was checked as a `width` already.)
    integer(c, &args[0], "the argument or a Char")?;
    Ok(width.ty())
}

/// The integer `value` (or a Char's code point) as a `width`, if it fits.
fn convert(value: &Value, width: Width) -> Result<Value, String> {
    let n = match value {
        Value::Char(c) => i128::from(u32::from(*c)),
        value => match value.int() {
            Some((_, n)) => n,
            None => return Err("bad argument".into()),
        },
    };
    Value::of_int(width, n).ok_or_else(|| {
        format!(
            "{n} does not fit in {} ({} to {})",
            width.a_name(),
            width.min(),
            width.max()
        )
    })
}

/// The type rule of `wrapping_add` and the like: two of one integer type.
fn wrapping(c: &mut Checker, args: &[Ty]) -> Result<Ty, String> {
    arity(args, 2)?;
    c.want(&args[1], &args[0], "the second argument")?;
    integer(c, &args[0], "the first argument")
}

/// `a op b` in `a`'s type, wrapping around (two's complement) instead of
/// overflowing.
fn wrap(args: &[Value], op: fn(i128, i128) -> i128) -> Result<Value, String> {
    let (Some((width, a)), Some((_, b))) = (args[0].int(), args[1].int()) else {
        return Err("bad arguments".into());
    };
    // Wrapping in 128 bits keeps the low 64 right.
    Ok(Value::of_bits(width, width.bits_of(op(a, b))))
}

/// The type rule of a read of a `width` out of Bytes, at an Int.
fn read_check(c: &mut Checker, args: &[Ty], width: Width) -> Result<Ty, String> {
    arity(args, 2)?;
    c.want(&args[0], &Ty::Bytes, "the Bytes")?;
    c.want(&args[1], &Ty::Int, "where to read")?;
    Ok(width.ty())
}

/// Where in `bytes` a `size`-byte number at `at` is, if it is all there.
fn place(bytes: &[u8], at: &Value, size: usize) -> Result<std::ops::Range<usize>, String> {
    let Value::Int(at) = at else {
        return Err("bad argument".into());
    };
    match usize::try_from(*at) {
        Ok(start) if start <= bytes.len() && bytes.len() - start >= size => Ok(start..start + size),
        _ => Err(format!(
            "{size} bytes at {at} are not within the {} there are",
            bytes.len()
        )),
    }
}

/// Read a `width` out of Bytes: big-endian or little-endian.
fn read(args: &[Value], width: Width, big: bool) -> Result<Value, String> {
    let Value::Bytes(bytes) = &args[0] else {
        return Err("bad argument".into());
    };
    let bytes = bytes.borrow();
    let size = width.bits() as usize / 8;
    let at = place(&bytes, &args[1], size)?;
    let mut buf = [0; 8];
    if big {
        buf[8 - size..].copy_from_slice(&bytes[at]);
        Ok(Value::of_bits(width, u64::from_be_bytes(buf)))
    } else {
        buf[..size].copy_from_slice(&bytes[at]);
        Ok(Value::of_bits(width, u64::from_le_bytes(buf)))
    }
}

/// The type rule of `set_be` and `set_le`: the value's type says how many
/// bytes it takes, so it must be known.
fn write_check(c: &mut Checker, args: &[Ty]) -> Result<Ty, String> {
    arity(args, 3)?;
    c.want(&args[0], &Ty::Bytes, "the Bytes")?;
    c.want(&args[1], &Ty::Int, "where to write")?;
    if c.is_int_var(&args[2]) {
        return Err("cannot tell how many bytes to write: give the value a type, like u16(x)".into());
    }
    integer(c, &args[2], "the value")?;
    Ok(Ty::Nil)
}

/// Write an integer into Bytes, in as many bytes as its type has.
fn write(args: &[Value], big: bool) -> Result<Value, String> {
    let (Value::Bytes(bytes), Some((width, bits))) = (&args[0], args[2].bits()) else {
        return Err("bad arguments".into());
    };
    let mut bytes = bytes.borrow_mut();
    let size = width.bits() as usize / 8;
    let at = place(&bytes, &args[1], size)?;
    if big {
        bytes[at].copy_from_slice(&bits.to_be_bytes()[8 - size..]);
    } else {
        bytes[at].copy_from_slice(&bits.to_le_bytes()[..size]);
    }
    Ok(Value::Nil)
}

fn ordered_pair(c: &mut Checker, args: &[Ty]) -> Result<Ty, String> {
    arity(args, 2)?;
    c.want(&args[1], &args[0], "the second argument")?;
    match c.resolve(&args[0]) {
        _ if c.is_integer(&args[0]) => Ok(args[0].clone()),
        ty if c.is_ordered(&ty) => Ok(ty),
        ty @ Ty::Param(_) => c.require(&ty, Auto::Ord).map(|()| ty),
        ty => Err(format!(
            "takes integers, Floats, Chars or Strs, not {}",
            c.display(&ty)
        )),
    }
}

/// The smaller (or larger) of two values of one ordered type.
fn pick(mut args: Vec<Value>, smaller: bool) -> Value {
    let b = args.pop().expect("two arguments");
    let a = args.pop().expect("two arguments");
    let less = match (&a, &b) {
        (Value::Int(x), Value::Int(y)) => x <= y,
        (Value::Sized(..), Value::Sized(..)) => a.int().map(|i| i.1) <= b.int().map(|i| i.1),
        (Value::Float(x), Value::Float(y)) => x <= y,
        (Value::Str(x), Value::Str(y)) => x <= y,
        (Value::Char(x), Value::Char(y)) => x <= y,
        _ => true,
    };
    if less == smaller { a } else { b }
}

/// The type rule of the built-ins the prelude's Stream is made of: they
/// take its writer, and only the prelude calls them.
fn of_writer(c: &mut Checker, args: &[Ty]) -> Result<(), String> {
    if !c.in_prelude() {
        return Err("only the prelude's Stream uses this".into());
    }
    arity(args, 1)?;
    c.want(&args[0], &Ty::Writer, "the writer")
}

#[cfg(test)]
mod tests {
    use super::BUILTINS;

    #[test]
    fn names_are_unique_and_documented() {
        for (i, b) in BUILTINS.iter().enumerate() {
            // Documented the way it is called: `xs.len()`, `print(...)`.
            let usage = match b.method {
                true => b.doc.split_once('.').map(|(_, call)| call).unwrap_or(""),
                false => b.doc,
            };
            assert!(usage.starts_with(&format!("{}(", b.name)), "{}", b.name);
            assert!(b.usage().ends_with(')'), "{}", b.name);
            assert!(BUILTINS[..i].iter().all(|other| other.name != b.name));
        }
    }
}
