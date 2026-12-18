//! Functions written in Rust: each with its type rule and its code.

use crate::check::Checker;
use crate::interp::{Interp, range_len};
use crate::types::Ty;
use crate::value::Value;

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
    /// Its signature and what it does, for `:help`.
    pub doc: &'static str,
    /// Its type rule: the argument types to the result type.
    pub check: fn(&mut Checker, &[Ty]) -> Result<Ty, String>,
    pub run: fn(&mut Interp, Vec<Value>) -> Result<Value, String>,
}

pub fn find(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name)
}

pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "print",
        walks: true,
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
        doc: "len(x) -> Int       the length of a list, string or range",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::List(_) | Ty::Str | Ty::Range => Ok(Ty::Int),
                ty => Err(format!("takes a list, string or range, not {}", c.display(&ty))),
            }
        },
        run: |interp, args| {
            let len = match &args[0] {
                Value::List(items) => items.borrow().len() as i64,
                Value::Str(s) => {
                    interp.charge_builtin(s.len())?;
                    s.chars().count() as i64
                }
                Value::Range(start, end) => range_len(*start, *end),
                _ => return Err("bad argument".into()),
            };
            Ok(Value::Int(len))
        },
    },
    Builtin {
        name: "push",
        walks: false,
        doc: "push(xs, x)         add x to the end of the list xs",
        check: |c, args| {
            arity(args, 2)?;
            c.want(&args[0], &Ty::list(args[1].clone()), "the list")?;
            Ok(Ty::Nil)
        },
        run: |_, mut args| {
            let item = args.pop().expect("two arguments");
            let Value::List(items) = &args[0] else {
                return Err("bad argument".into());
            };
            let mut items = items.borrow_mut();
            Interp::check_len(items.len() + 1)?;
            items.push(item);
            Ok(Value::Nil)
        },
    },
    Builtin {
        name: "pop",
        walks: false,
        doc: "pop(xs) -> T        take the last item off the list xs",
        check: |c, args| {
            arity(args, 1)?;
            let item = c.fresh();
            c.want(&args[0], &Ty::list(item.clone()), "the list")?;
            Ok(item)
        },
        run: |_, args| {
            let Value::List(items) = &args[0] else {
                return Err("bad argument".into());
            };
            items.borrow_mut().pop().ok_or_else(|| "the list is empty".into())
        },
    },
    Builtin {
        name: "list",
        walks: true,
        doc: "list(x) -> List     a new list of a range's Ints, a string's characters or a list's items",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::Range => Ok(Ty::list(Ty::Int)),
                Ty::Str => Ok(Ty::list(Ty::Str)),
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
                Value::Str(s) => s.chars().map(|c| Value::str(&c.to_string())).collect(),
                Value::List(items) => items.borrow().clone(),
                _ => return Err("bad argument".into()),
            }))
        },
    },
    Builtin {
        name: "int",
        walks: true,
        doc: "int(x) -> Int       a Float (rounded toward zero) or a Str as an Int",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::Int | Ty::Float | Ty::Str => Ok(Ty::Int),
                ty => Err(format!("takes a Float or Str, not {}", c.display(&ty))),
            }
        },
        run: |_, args| match &args[0] {
            Value::Int(n) => Ok(Value::Int(*n)),
            Value::Float(x) if x.is_finite() && x.abs() < 9.2e18 => Ok(Value::Int(*x as i64)),
            Value::Float(x) => Err(format!("{x} does not fit in an Int")),
            Value::Str(s) => s
                .trim()
                .parse()
                .map(Value::Int)
                .map_err(|_| format!("{s:?} is not an Int")),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "float",
        walks: true,
        doc: "float(x) -> Float   an Int or a Str as a Float",
        check: |c, args| {
            arity(args, 1)?;
            match c.resolve(&args[0]) {
                Ty::Int | Ty::Float | Ty::Str => Ok(Ty::Float),
                ty => Err(format!("takes an Int or Str, not {}", c.display(&ty))),
            }
        },
        run: |_, args| match &args[0] {
            Value::Int(n) => Ok(Value::Float(*n as f64)),
            Value::Float(x) => Ok(Value::Float(*x)),
            Value::Str(s) => s
                .trim()
                .parse()
                .map(Value::Float)
                .map_err(|_| format!("{s:?} is not a Float")),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "join",
        walks: true,
        doc: "join(xs, sep) -> Str   the strings in xs with sep between",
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
        doc: "split(s, sep) -> List<Str>   s cut at each sep",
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
        doc: "abs(x)              the size of an Int or Float",
        check: |c, args| {
            arity(args, 1)?;
            number(c, &args[0])
        },
        run: |_, args| match &args[0] {
            Value::Int(n) => n
                .checked_abs()
                .map(Value::Int)
                .ok_or_else(|| "Int overflow".into()),
            Value::Float(x) => Ok(Value::Float(x.abs())),
            _ => Err("bad argument".into()),
        },
    },
    Builtin {
        name: "min",
        walks: false,
        doc: "min(a, b)           the smaller of two Ints, Floats or Strs",
        check: |c, args| ordered_pair(c, args),
        run: |_, args| Ok(pick(args, true)),
    },
    Builtin {
        name: "max",
        walks: false,
        doc: "max(a, b)           the larger of two Ints, Floats or Strs",
        check: |c, args| ordered_pair(c, args),
        run: |_, args| Ok(pick(args, false)),
    },
    Builtin {
        name: "sqrt",
        walks: false,
        doc: "sqrt(x: Float) -> Float",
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
        doc: "sort(xs) -> List    a sorted copy of a list of Ints, Floats or Strs",
        check: |c, args| {
            arity(args, 1)?;
            let item = c.fresh();
            c.want(&args[0], &Ty::list(item.clone()), "the argument")?;
            match c.resolve(&item) {
                Ty::Int | Ty::Float | Ty::Str => Ok(args[0].clone()),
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
                (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
                (Value::Str(a), Value::Str(b)) => a.cmp(b),
                _ => std::cmp::Ordering::Equal,
            });
            Ok(Value::list(items))
        },
    },
    Builtin {
        name: "slice",
        walks: true,
        doc: "slice(x, start, end)   items start to end (not included) of a list or string",
        check: |c, args| {
            arity(args, 3)?;
            c.want(&args[1], &Ty::Int, "the start")?;
            c.want(&args[2], &Ty::Int, "the end")?;
            match c.resolve(&args[0]) {
                ty @ (Ty::List(_) | Ty::Str) => Ok(ty),
                ty => Err(format!("takes a list or string, not {}", c.display(&ty))),
            }
        },
        run: |_, args| {
            let (Value::Int(start), Value::Int(end)) = (&args[1], &args[2]) else {
                return Err("bad arguments".into());
            };
            let bounds = |len: usize| -> Result<(usize, usize), String> {
                if 0 <= *start && start <= end && *end as u64 <= len as u64 {
                    Ok((*start as usize, *end as usize))
                } else {
                    Err(format!("{start}..{end} is not within 0..{len}"))
                }
            };
            match &args[0] {
                Value::List(items) => {
                    let items = items.borrow();
                    let (start, end) = bounds(items.len())?;
                    Ok(Value::list(items[start..end].to_vec()))
                }
                Value::Str(s) => {
                    let (start, end) = bounds(s.chars().count())?;
                    Ok(Value::str(
                        &s.chars().skip(start).take(end - start).collect::<String>(),
                    ))
                }
                _ => Err("bad argument".into()),
            }
        },
    },
    Builtin {
        name: "assert",
        walks: false,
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
];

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
        ty @ (Ty::Int | Ty::Float) => Ok(ty),
        ty => Err(format!("takes an Int or Float, not {}", c.display(&ty))),
    }
}

fn ordered_pair(c: &mut Checker, args: &[Ty]) -> Result<Ty, String> {
    arity(args, 2)?;
    c.want(&args[1], &args[0], "the second argument")?;
    match c.resolve(&args[0]) {
        ty @ (Ty::Int | Ty::Float | Ty::Str) => Ok(ty),
        ty => Err(format!("takes Ints, Floats or Strs, not {}", c.display(&ty))),
    }
}

/// The smaller (or larger) of two values of one ordered type.
fn pick(mut args: Vec<Value>, smaller: bool) -> Value {
    let b = args.pop().expect("two arguments");
    let a = args.pop().expect("two arguments");
    let less = match (&a, &b) {
        (Value::Int(x), Value::Int(y)) => x <= y,
        (Value::Float(x), Value::Float(y)) => x <= y,
        (Value::Str(x), Value::Str(y)) => x <= y,
        _ => true,
    };
    if less == smaller { a } else { b }
}

#[cfg(test)]
mod tests {
    use super::BUILTINS;

    #[test]
    fn names_are_unique_and_documented() {
        for (i, b) in BUILTINS.iter().enumerate() {
            assert!(b.doc.starts_with(b.name), "{}", b.name);
            assert!(BUILTINS[..i].iter().all(|other| other.name != b.name));
        }
    }
}
