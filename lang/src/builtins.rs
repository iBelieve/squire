//! Functions written in Rust: each with how the interpreter runs it and how
//! the compiler compiles it, in one entry, so that no built-in is in one and
//! not the other. Their type rules are in `lang/parser/builtins.sq`. The
//! test programs in `lang/programs` must call each with every kind of
//! argument its type rule takes, and run the same both ways
//! (`compile::tests`).

use crate::compile::builtins as compiled;
use crate::compile::{started, stream};
use crate::interp::{Interp, range_len};
use crate::types::Width;
use crate::value::{Floats, Held, Value, by_name, compare, copied, float_plain, graft, hash, quote, sorted};
use std::cmp::Ordering;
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
    /// What a call does besides giving a result, for the prover
    /// ([`crate::prove`]; `Builtin.does` in `lang/parser/builtins.sq` says it for the checker).
    pub effect: Does,
    /// Its signature and what it does, for `:help`.
    pub doc: &'static str,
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

/// Whether the method `name` changes the list or Bytes it is called on.
pub fn changes(name: &str) -> bool {
    matches!(
        name,
        "push"
            | "push_all"
            | "insert"
            | "pop"
            | "pop_first"
            | "push_str"
            | "push_bytes"
            | "set_be"
            | "set_le"
            | "set_bytes"
    )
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

pub fn find(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name)
}

/// Whether nothing else can be called `name`: it is a built-in's, and not a
/// method that only some types have (`only_on` in `lang/parser/builtins.sq`).
pub fn is_taken(name: &str) -> bool {
    const OF_SOME: [&str; 9] = [
        "equals",
        "less_than",
        "any_set",
        "before_first",
        "reveal",
        "pick",
        "low_u8",
        "low_u16",
        "low_u32",
    ];
    find(name).is_some() && !OF_SOME.contains(&name)
}

/// Whether the built-in `name` with these `args` calculates with a secret: it
/// is given what that is a secret of, and what it gives is a secret, unless
/// it is a length.
pub fn calculates_with_secret(name: &str, args: &[Value]) -> bool {
    let is_secret = |arg: Option<&Value>| matches!(arg, Some(Value::Secret(_)));
    match name {
        "print" | "drop" | "str" | "secret" | "reveal" | "pick" => false,
        "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "equals" | "less_than" => {
            is_secret(args.first()) || is_secret(args.get(1))
        }
        _ => is_secret(args.first()),
    }
}

/// Whether the built-in `name` is one only the prelude calls.
pub fn is_internal(name: &str) -> bool {
    name.starts_with("__")
}

/// Built-in functions that change the place their first argument names
/// (a `var`, a `var` field, or an item `xs[i]`), with how many arguments each takes:
/// `take(x.f)` gives back what is there and leaves None or an empty list
/// (Bytes, Map or Set), and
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
        run: |interp, mut args| {
            let item = args.pop().expect("two arguments");
            if let Value::Bytes(bytes) = &args[0] {
                let Value::Sized(Width::U8, byte) = item else {
                    return Err("bad argument".into());
                };
                let mut bytes = bytes.borrow_mut();
                let bytes = Rc::make_mut(&mut bytes);
                interp.check_len(bytes.len() + 1)?;
                bytes.push(byte as u8);
                return Ok(Value::Nil);
            }
            let Value::List(items) = &args[0] else {
                return Err("bad argument".into());
            };
            interp.changeable(items)?;
            let mut items = items.change();
            interp.check_len(items.len() + 1)?;
            items.push(item);
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "push_all",
        // It charges for the items it copies.
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::push_all,
        doc: "xs.push_all(more)   add a copy of each item of the list more to the end of the list xs",
        run: |interp, args| {
            let (Value::List(items), Value::List(more)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            interp.changeable(items)?;
            // A copy first: they can be the same list.
            let more = copied(&more.borrow());
            interp.charge_builtin(more.len())?;
            interp.check_len(items.borrow().len() + more.len())?;
            items.change().extend(more);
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
        run: |interp, mut args| {
            let item = args.pop().expect("three arguments");
            let (Value::List(items), Value::Int(i)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            interp.changeable(items)?;
            let len = items.borrow().len();
            let at = match usize::try_from(*i) {
                Ok(at) if at <= len => at,
                _ => return Err(format!("index {i} is out of range (the length is {len})")),
            };
            interp.charge_builtin(len - at)?;
            interp.check_len(len + 1)?;
            items.change().insert(at, item);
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
        run: |interp, args| {
            let (Value::Bytes(bytes), Value::Str(s)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            interp.charge_builtin(s.len())?;
            let mut bytes = bytes.borrow_mut();
            let bytes = Rc::make_mut(&mut bytes);
            interp.check_len(bytes.len() + s.len())?;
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
        run: |interp, args| {
            let (Value::Bytes(bytes), Value::Bytes(more)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            interp.charge_builtin(more.borrow().len())?;
            // A copy first: they can be the same Bytes.
            let more = more.borrow().clone();
            let mut bytes = bytes.borrow_mut();
            let bytes = Rc::make_mut(&mut bytes);
            interp.check_len(bytes.len() + more.len())?;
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
        run: |interp, args| match &args[0] {
            Value::List(items) => {
                interp.changeable(items)?;
                items.change().pop().ok_or_else(|| "the list is empty".into())
            }
            Value::Bytes(bytes) => match Rc::make_mut(&mut bytes.borrow_mut()).pop() {
                Some(byte) => Ok(Value::of_bits(Width::U8, byte.into())),
                None => Err("the Bytes are empty".into()),
            },
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "pop_first",
        // As insert, it charges for the items it moves.
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::pop_first,
        doc: "xs.pop_first() -> T take the first item off the list (or Bytes) xs, as from a queue",
        run: |interp, args| match &args[0] {
            Value::List(items) => {
                interp.changeable(items)?;
                if items.borrow().is_empty() {
                    return Err("the list is empty".into());
                }
                interp.charge_builtin(items.borrow().len())?;
                Ok(items.change().remove(0))
            }
            Value::Bytes(bytes) => {
                if bytes.borrow().is_empty() {
                    return Err("the Bytes are empty".into());
                }
                interp.charge_builtin(bytes.borrow().len())?;
                let byte = Rc::make_mut(&mut bytes.borrow_mut()).remove(0);
                Ok(Value::of_bits(Width::U8, byte.into()))
            }
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "list",
        walks: true,
        method: false,
        effect: Does::Nothing,
        compile: compiled::list,
        doc: "list(x) -> List     a new list of a range's Ints, a string's characters, a list's items or Bytes' U8s",
        run: |interp, args| {
            Ok(Value::list(match &args[0] {
                Value::Range(start, end) => {
                    let len = range_len(*start, *end);
                    interp.check_len(usize::try_from(len).unwrap_or(usize::MAX))?;
                    interp.charge_builtin(len as usize)?;
                    (*start..*end).map(Value::Int).collect()
                }
                Value::Str(s) => s.chars().map(Value::Char).collect(),
                Value::List(items) => copied(&items.borrow()),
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
        run: |interp, args| {
            let (Value::List(items), Value::Str(sep)) = (&args[0], &args[1]) else {
                return Err("bad arguments".into());
            };
            let mut out = String::new();
            for (i, item) in items.borrow().iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                out.push_str(&item.display());
                interp.check_len(out.len())?;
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
        doc: "min(a, b)           the smaller of two ordered values, like integers, Strs or tuples of them",
        run: |interp, args| pick(interp, args, true),
    },
    Builtin {
        name: "max",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::max,
        doc: "max(a, b)           the larger of two ordered values, like integers, Strs or tuples of them",
        run: |interp, args| pick(interp, args, false),
    },
    Builtin {
        name: "sqrt",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::sqrt,
        doc: "x.sqrt() -> Float   the square root of a Float",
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
        doc: "xs.sort() -> List   a sorted copy of a list of ordered values, like integers, Strs or tuples of them",
        run: |interp, args| {
            let Value::List(items) = &args[0] else {
                return Err("bad argument".into());
            };
            let mut work = 0;
            let sorted = sorted(&copied(&items.borrow()), &mut |a, b| {
                Ok(interp.compare(a, b, Floats::Placed, &mut work)? == Some(Ordering::Greater))
            });
            interp.charge_builtin(work)?;
            Ok(Value::list(sorted?))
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
                    Ok(Value::list(copied(&items[start..end])))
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
        run: |_, args| match args.first() {
            Some(note) => Err(note.display()),
            None => Err("not written yet".into()),
        },
    },
    Builtin {
        name: "embed_bytes",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::embedded,
        doc: "embed_bytes(path: Str) -> Bytes   in a const: the bytes of a file beside this one, read as the program is built",
        run: |interp, args| {
            let bytes = interp.embedded(&args[0].display())?;
            Ok(Value::Bytes(std::rc::Rc::new(std::cell::RefCell::new(
                std::rc::Rc::new(bytes),
            ))))
        },
    },
    Builtin {
        name: "embed_text",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::embedded,
        doc: "embed_text(path: Str) -> Str   in a const: the text of a file beside this one (UTF-8), read as the program is built",
        run: |interp, args| {
            let path = args[0].display();
            let bytes = interp.embedded(&path)?;
            match String::from_utf8(bytes) {
                Ok(text) => Ok(Value::Str(text.into())),
                Err(e) => Err(format!(
                    "{path} is not UTF-8 text (at byte {}): embed_bytes reads any file",
                    e.utf8_error().valid_up_to()
                )),
            }
        },
    },
    Builtin {
        name: "yield_now",
        walks: false,
        method: false,
        effect: Does::Waits,
        compile: compiled::yield_now,
        doc: "yield_now()         let the other tasks waiting to run run first (it suspends: await yield_now())",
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
        // The interpreter's scheduler runs it (`interp::Interp::at_once`).
        run: |_, _| Err("runs only in a task".into()),
    },
    Builtin {
        name: "__look",
        walks: false,
        method: false,
        effect: Does::Waits,
        compile: compiled::look,
        doc: "__look(is_first)    wait until another task ran, to look for something again; not is_first if this task only looked since the last time",
        // The interpreter's scheduler runs it (`interp::Interp::look`).
        run: |_, _| Err("runs only in a task".into()),
    },
    Builtin {
        name: "__written",
        walks: false,
        method: false,
        effect: Does::Waits,
        compile: stream::written,
        doc: "__written(w) -> Bool  run the Stream's writer w until it yields (true) or ends",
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
        // The interpreter runs it (`interp::Interp::call_builtin`).
        run: |_, _| Err("runs only in a Stream".into()),
    },
    Builtin {
        name: "__done",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: started::done,
        doc: "__done(t) -> Bool   whether the work t that start started is done",
        // The interpreter's scheduler knows (`interp::Interp::of_work`).
        run: |_, _| Err("runs only in a Task".into()),
    },
    Builtin {
        name: "__result",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: started::result,
        doc: "__result(t) -> T    what the work t, which is done, gave",
        // The interpreter's scheduler has it (`interp::Interp::of_work`).
        run: |_, _| Err("runs only in a Task".into()),
    },
    Builtin {
        name: "__end",
        walks: false,
        method: false,
        effect: Does::Runs,
        compile: started::end,
        doc: "__end(t)            ask the work t to stop where it waits",
        // The interpreter's scheduler does it (`interp::Interp::of_work`).
        run: |_, _| Err("runs only in a Task".into()),
    },
    Builtin {
        name: "__finish",
        walks: false,
        method: false,
        effect: Does::Runs,
        compile: started::finish,
        doc: "__finish(starts)    the running task does not stop from __finish(true) until __finish(false), and whether it is to stop where it waits next",
        // The interpreter's scheduler does it (`interp::Interp::finish_first`).
        run: |_, _| Err("runs only in a Lock".into()),
    },
    Builtin {
        name: "u8",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u8,
        doc: "u8(x) -> U8         an integer as a U8 (0 to 255); an error if it does not fit",
        run: |_, args| convert(&args[0], Width::U8),
    },
    Builtin {
        name: "u16",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u16,
        doc: "u16(x) -> U16       an integer as a U16; also u32, u64, s8, s16, s32 and int",
        run: |_, args| convert(&args[0], Width::U16),
    },
    Builtin {
        name: "u32",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u32,
        doc: "u32(x) -> U32       an integer as a U32",
        run: |_, args| convert(&args[0], Width::U32),
    },
    Builtin {
        name: "u64",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::u64,
        doc: "u64(x) -> U64       an integer as a U64",
        run: |_, args| convert(&args[0], Width::U64),
    },
    Builtin {
        name: "s8",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::s8,
        doc: "s8(x) -> S8         an integer as an S8 (-128 to 127)",
        run: |_, args| convert(&args[0], Width::S8),
    },
    Builtin {
        name: "s16",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::s16,
        doc: "s16(x) -> S16       an integer as an S16",
        run: |_, args| convert(&args[0], Width::S16),
    },
    Builtin {
        name: "s32",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::s32,
        doc: "s32(x) -> S32       an integer as an S32",
        run: |_, args| convert(&args[0], Width::S32),
    },
    Builtin {
        name: "char",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::char,
        doc: "char(n) -> Char     the character with code point n; an error if there is none",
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
        run: |_, args| wrap(&args, i128::wrapping_add),
    },
    Builtin {
        name: "wrapping_sub",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::wrapping_sub,
        doc: "a.wrapping_sub(b)   a - b, wrapping around instead of overflowing",
        run: |_, args| wrap(&args, i128::wrapping_sub),
    },
    Builtin {
        name: "wrapping_mul",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::wrapping_mul,
        doc: "a.wrapping_mul(b)   a * b, wrapping around instead of overflowing",
        run: |_, args| wrap(&args, i128::wrapping_mul),
    },
    Builtin {
        name: "hex",
        walks: true,
        method: true,
        effect: Does::Nothing,
        compile: compiled::hex,
        doc: "x.hex() -> Str      an integer's bits or Bytes in hex; a sized integer has all its digits",
        run: |interp, args| match &args[0] {
            Value::Int(n) => Ok(Value::str(&format!("{n:x}"))),
            Value::Sized(width, bits) => Ok(Value::str(&format!(
                "{bits:0digits$x}",
                digits = width.bits() as usize / 4
            ))),
            Value::Bytes(bytes) => {
                let bytes = bytes.borrow();
                interp.check_len(bytes.len() * 2)?;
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
        run: |interp, args| {
            let mut work = 0;
            let hash = hash(&args[0], &mut work)?;
            interp.charge_builtin(work)?;
            Ok(Value::Int(hash))
        },
    },
    Builtin {
        name: "__key_order",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::key_order,
        doc: "x.__key_order(y) -> Int   below 0, 0 or above 0: an order for a Map's keys, whatever their type",
        run: |interp, args| {
            let mut work = 0;
            let order = compare(&args[0], &args[1], Floats::Placed, &by_name, &mut work)?;
            interp.charge_builtin(work)?;
            Ok(Value::Int(order.ok_or("these keys have no order")? as i64))
        },
    },
    Builtin {
        name: "__graft",
        walks: false,
        method: false,
        effect: Does::Changes,
        compile: compiled::graft,
        doc: "__graft(tree, path, number)    put an entry in a Map's tree",
        run: |interp, args| {
            let [Value::List(tree), Value::Int(path), Value::Int(number)] = &args[..] else {
                return Err("bad argument".into());
            };
            interp.changeable(tree)?;
            graft(&mut tree.change(), *path, *number);
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "bytes",
        walks: true,
        method: false,
        effect: Does::Nothing,
        compile: compiled::bytes,
        doc: "bytes(x) -> Bytes   new Bytes: x zeros (an Int), a List<U8>'s, a Str's UTF-8, or a copy",
        run: |interp, args| {
            Ok(Value::bytes(match &args[0] {
                Value::Int(n) => {
                    let n = usize::try_from(*n).map_err(|_| format!("cannot make {n} bytes"))?;
                    interp.check_len(n)?;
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
                Value::Bytes(bytes) => bytes.borrow().to_vec(),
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
        run: |_, args| read(&args, Width::U16, true),
    },
    Builtin {
        name: "u16_le",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u16_le,
        doc: "b.u16_le(at) -> U16   the little-endian U16 at byte at of b; also u32_le, u64_le",
        run: |_, args| read(&args, Width::U16, false),
    },
    Builtin {
        name: "u32_be",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u32_be,
        doc: "b.u32_be(at) -> U32",
        run: |_, args| read(&args, Width::U32, true),
    },
    Builtin {
        name: "u32_le",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u32_le,
        doc: "b.u32_le(at) -> U32",
        run: |_, args| read(&args, Width::U32, false),
    },
    Builtin {
        name: "u64_be",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u64_be,
        doc: "b.u64_be(at) -> U64",
        run: |_, args| read(&args, Width::U64, true),
    },
    Builtin {
        name: "u64_le",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u64_le,
        doc: "b.u64_le(at) -> U64",
        run: |_, args| read(&args, Width::U64, false),
    },
    Builtin {
        name: "set_be",
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::set_be,
        doc: "b.set_be(at, x)     write the integer x into b at byte at, big-endian, in as many bytes as its type has",
        run: |_, args| write(&args, true),
    },
    Builtin {
        name: "set_le",
        walks: false,
        method: true,
        effect: Does::Changes,
        compile: compiled::set_le,
        doc: "b.set_le(at, x)     write x little-endian, like set_be",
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
        run: |interp, args| {
            let (Value::Bytes(bytes), Value::Bytes(from)) = (&args[0], &args[2]) else {
                return Err("bad arguments".into());
            };
            interp.charge_builtin(from.borrow().len())?;
            // A copy first: they can be the same Bytes.
            let from = from.borrow().clone();
            let mut bytes = bytes.borrow_mut();
            let bytes = Rc::make_mut(&mut bytes);
            let at = place(bytes, &args[1], from.len())?;
            bytes[at].copy_from_slice(&from);
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "u8x16_at",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::u8x16_at,
        doc: "s.u8x16_at(i) -> U8x16   the 16 bytes from byte i on of s, a string or Bytes",
        run: |_, args| {
            let sixteen = |bytes: &[u8]| {
                let at = place(bytes, &args[1], 16)?;
                Ok(Value::U8x16(Rc::new(bytes[at].try_into().expect("16 bytes"))))
            };
            match &args[0] {
                Value::Str(s) => sixteen(s.as_bytes()),
                Value::Bytes(bytes) => sixteen(&bytes.borrow()),
                _ => Err("bad argument".into()),
            }
        },
    },
    Builtin {
        name: "secret",
        walks: false,
        method: false,
        effect: Does::Nothing,
        compile: compiled::secret,
        doc: "secret(x)           an integer, a Bool or Bytes as a Secret, which code can calculate with but not show, not even by how long it takes",
        run: |_, mut args| Ok(Value::secret(args.remove(0))),
    },
    Builtin {
        name: "reveal",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::reveal,
        doc: "x.reveal()          what the Secret x is a secret of, once it is no secret any more",
        run: |_, args| Ok(args[0].open().clone()),
    },
    Builtin {
        name: "pick",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::pick,
        doc: "cond.pick(yes: a, no: b)   a if the Secret<Bool> cond is true, or b, without showing which: numbers, Bools, or records and tuples of secret ones",
        run: |_, mut args| {
            let Value::Bool(yes) = *args[0].open() else {
                return Err("bad argument".into());
            };
            let picked = args.swap_remove(if yes { 1 } else { 2 });
            Ok(match picked {
                Value::Bool(_) | Value::Int(_) | Value::Sized(..) => Value::secret(picked),
                picked => picked,
            })
        },
    },
    Builtin {
        name: "low_u8",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::low_u8,
        doc: "x.low_u8() -> U8    the low 8 bits of an integer",
        run: |_, args| low_bits(&args[0], Width::U8),
    },
    Builtin {
        name: "low_u16",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::low_u16,
        doc: "x.low_u16() -> U16  the low 16 bits of an integer",
        run: |_, args| low_bits(&args[0], Width::U16),
    },
    Builtin {
        name: "low_u32",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::low_u32,
        doc: "x.low_u32() -> U32  the low 32 bits of an integer",
        run: |_, args| low_bits(&args[0], Width::U32),
    },
    Builtin {
        name: "equals",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::equals,
        doc: "v.equals(b)         which of the 16 bytes v are the U8 b, as a Mask16; or whether two secrets are equal, as a Secret<Bool>",
        run: |_, args| match (&args[0], &args[1]) {
            (Value::U8x16(_), _) => mask(&args, |byte, than| byte == than),
            (Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a == b)),
            (a, b) => Ok(Value::Bool(a.int() == b.int())),
        },
    },
    Builtin {
        name: "less_than",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::less_than,
        doc: "v.less_than(b)      which of the 16 bytes v are less than the U8 b, as a Mask16; or whether one secret is less than another, as a Secret<Bool>",
        run: |_, args| match (&args[0], &args[1]) {
            (Value::U8x16(_), _) => mask(&args, |byte, than| byte < than),
            (a, b) => match (a.int(), b.int()) {
                (Some((_, a)), Some((_, b))) => Ok(Value::Bool(a < b)),
                _ => Err("bad arguments".into()),
            },
        },
    },
    Builtin {
        name: "any_set",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::any_set,
        doc: "m.any_set() -> Bool   whether the Mask16 m holds for any byte",
        run: |_, args| match &args[0] {
            Value::Mask16(bits) => Ok(Value::Bool(*bits != 0)),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "before_first",
        walks: false,
        method: true,
        effect: Does::Nothing,
        compile: compiled::before_first,
        doc: "m.before_first() -> Int   how many bytes come before the first that the Mask16 m holds for: 16 if there is none",
        run: |_, args| match &args[0] {
            Value::Mask16(bits) => Ok(Value::Int(bits.trailing_zeros().into())),
            _ => Err("bad argument".into()),
        },
    },
];
/// The first Float above every Int.
const TWO_TO_63: f64 = 9223372036854775808.0;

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

/// As many of the low bits of an integer as `width` has.
fn low_bits(value: &Value, width: Width) -> Result<Value, String> {
    let (_, n) = value.int().ok_or("bad argument")?;
    Ok(Value::of_bits(width, width.bits_of(n)))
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

/// For which of 16 bytes `holds` says so, given each and the byte to compare it with.
fn mask(args: &[Value], holds: fn(u8, u8) -> bool) -> Result<Value, String> {
    let (Value::U8x16(bytes), Value::Sized(Width::U8, than)) = (&args[0], &args[1]) else {
        return Err("bad arguments".into());
    };
    let set = |(i, byte): (usize, &u8)| u16::from(holds(*byte, *than as u8)) << i;
    Ok(Value::Mask16(bytes.iter().enumerate().map(set).sum()))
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

/// Write an integer into Bytes, in as many bytes as its type has.
fn write(args: &[Value], big: bool) -> Result<Value, String> {
    let (Value::Bytes(bytes), Some((width, bits))) = (&args[0], args[2].bits()) else {
        return Err("bad arguments".into());
    };
    let mut bytes = bytes.borrow_mut();
    let bytes = Rc::make_mut(&mut bytes);
    let size = width.bits() as usize / 8;
    let at = place(bytes, &args[1], size)?;
    if big {
        bytes[at].copy_from_slice(&bits.to_be_bytes()[8 - size..]);
    } else {
        bytes[at].copy_from_slice(&bits.to_le_bytes()[..size]);
    }
    Ok(Value::Nil)
}

/// The smaller (or larger) of two values of one ordered type.
fn pick(interp: &Interp, mut args: Vec<Value>, smaller: bool) -> Result<Value, String> {
    let b = args.pop().expect("two arguments");
    let a = args.pop().expect("two arguments");
    let mut work = 0;
    let order = interp.compare(&a, &b, Floats::Numbers, &mut work);
    interp.charge_builtin(work)?;
    let less = order?.is_some_and(Ordering::is_le);
    // It has the name it was given by too.
    Ok(if less == smaller { a } else { b }.second_name())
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
            assert!(b.doc.contains(')'), "{}", b.name);
            assert!(BUILTINS[..i].iter().all(|other| other.name != b.name));
        }
    }
}
