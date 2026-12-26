//! What is true of every value of a type (`lang/parser/rules.sq`): a
//! record's `where`, a class's `invariant`s, and `type Port = U16 where
//! self != 0`. The checks run as the program does, but whether a literal is
//! a Port is known before that: [`holds`].
//! It takes no running code, so a condition that calls a function says
//! nothing here.

use crate::ast::{Args, At, BinOp, Block, Contract, Expr, FnDef, Form, Pattern, StmtKind, UnOp};
use std::rc::Rc;

/// The variable of a loop that walks its list from the last item to the
/// first: the prelude's `List.rev` has one.
pub const BACKWARDS: &str = "__backwards";

/// The method that fails if a value of the type breaks its rules.
pub const KEEPER: &str = "(rules)";

/// What makes a value of a type with a `where` of one of its base type, or
/// fails.
pub const MAKER: &str = "new";

/// Whether two types' rules, each in the function that checks them, say the
/// same.
pub fn same(a: Option<&FnDef>, b: Option<&FnDef>) -> bool {
    let titles = |def: Option<&FnDef>| -> Vec<Rc<str>> {
        def.into_iter()
            .flat_map(rules)
            .map(|rule| rule.title.clone())
            .collect()
    };
    titles(a) == titles(b)
}

/// The rules that the function `def` checks.
pub fn rules(def: &FnDef) -> impl Iterator<Item = &Contract> {
    def.body.stmts.iter().filter_map(|stmt| match &stmt.kind {
        StmtKind::Contract(contract) => Some(&**contract),
        _ => None,
    })
}

/// What the rules that the function `def` checks say: each side of an `&&` by
/// itself, with the rule that it is of.
pub fn parts(def: &FnDef) -> Vec<(&Contract, &At<Expr>)> {
    fn split<'a>(rule: &'a Contract, condition: &'a At<Expr>, parts: &mut Vec<(&'a Contract, &'a At<Expr>)>) {
        match &condition.node {
            Expr::And(a, b) => {
                split(rule, a, parts);
                split(rule, b, parts);
            }
            _ => parts.push((rule, condition)),
        }
    }
    let mut parts = Vec::new();
    for rule in rules(def) {
        split(rule, &rule.condition, &mut parts);
    }
    parts
}

/// A value known before the program runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Fixed {
    Int(i128),
    Float(f64),
    Char(char),
    Str(String),
    Bool(bool),
    /// A record, of those of its fields whose values are known.
    Record(Vec<(Rc<str>, Fixed)>),
}

impl Fixed {
    /// The value of a literal.
    pub fn literal(expr: &Expr) -> Option<Fixed> {
        Some(match expr {
            Expr::Int(n, _) => Fixed::Int(*n),
            Expr::Float(x) => Fixed::Float(*x),
            Expr::Char(c, _) => Fixed::Char(*c),
            Expr::Str(s) => Fixed::Str(s.to_string()),
            Expr::Unary(UnOp::Neg, inner) => match Fixed::literal(inner)? {
                Fixed::Int(n) => Fixed::Int(-n),
                Fixed::Float(x) => Fixed::Float(-x),
                _ => return None,
            },
            _ => return None,
        })
    }
}

/// Whether `condition` is true of `value`, its `self`. None if telling takes
/// running code: a call of a function, or a sum too big.
pub fn holds(condition: &Expr, value: &Fixed) -> Option<bool> {
    match work_out(condition, value)? {
        Fixed::Bool(b) => Some(b),
        _ => None,
    }
}

fn work_out(expr: &Expr, value: &Fixed) -> Option<Fixed> {
    use Fixed::{Bool, Char, Float, Int, Str};
    let of = |expr: &Expr| work_out(expr, value);
    Some(match expr {
        Expr::Var(name) if &**name == "self" => value.clone(),
        Expr::Bool(b) => Bool(*b),
        Expr::And(left, right) => match of(left)? {
            Bool(false) => Bool(false),
            _ => of(right)?,
        },
        Expr::Or(left, right) => match of(left)? {
            Bool(true) => Bool(true),
            _ => of(right)?,
        },
        Expr::Unary(UnOp::Not, inner) => match of(inner)? {
            Bool(b) => Bool(!b),
            _ => return None,
        },
        Expr::Binary(op, left, right) => {
            let (left, right) = (of(left)?, of(right)?);
            let order = match (&left, &right) {
                (Int(a), Int(b)) => a.partial_cmp(b),
                (Float(a), Float(b)) => a.partial_cmp(b),
                (Char(a), Char(b)) => a.partial_cmp(b),
                (Str(a), Str(b)) => a.partial_cmp(b),
                _ => return None,
            };
            match (op, left, right) {
                (BinOp::Eq, a, b) => Bool(a == b),
                (BinOp::Ne, a, b) => Bool(a != b),
                (BinOp::Lt, ..) => Bool(order.is_some_and(|o| o.is_lt())),
                (BinOp::Le, ..) => Bool(order.is_some_and(|o| o.is_le())),
                (BinOp::Gt, ..) => Bool(order.is_some_and(|o| o.is_gt())),
                (BinOp::Ge, ..) => Bool(order.is_some_and(|o| o.is_ge())),
                // What is left of a division, and one bit of a number, are
                // never too big for its type. A sum can be.
                (BinOp::Rem, Int(a), Int(b)) => Int(a.checked_rem(b)?),
                (BinOp::Div, Int(a), Int(b)) => Int(a.checked_div(b)?),
                (BinOp::BitAnd, Int(a), Int(b)) => Int(a & b),
                _ => return None,
            }
        }
        Expr::Field(base, field) => match of(base)? {
            Fixed::Record(fields) => fields.into_iter().find(|(f, _)| f == field)?.1,
            _ => return None,
        },
        Expr::Match(subject, arms, Form::Is) => Bool(fits(&arms[0].pattern, &of(subject)?)?),
        Expr::Method(base, name, args, _) => method(&of(base)?, name, args, value)?,
        Expr::Block(Block { stmts }) => match &stmts[..] {
            [only] => match &only.kind {
                StmtKind::Expr(expr) => of(expr)?,
                _ => return None,
            },
            _ => return None,
        },
        expr => Fixed::literal(expr)?,
    })
}

/// Whether `value` fits `pattern`, the one of an `is`.
fn fits(pattern: &Pattern, value: &Fixed) -> Option<bool> {
    let number = match value {
        Fixed::Int(n) => Some(*n),
        Fixed::Char(c) => Some(u32::from(*c).into()),
        _ => None,
    };
    Some(match pattern {
        Pattern::Any => true,
        Pattern::Int(n) => number? == *n,
        Pattern::Char(c) => number? == u32::from(*c).into(),
        Pattern::Range(range) => range.contains(number?),
        Pattern::Str(s) => *value == Fixed::Str(s.to_string()),
        Pattern::Bool(b) => *value == Fixed::Bool(*b),
        Pattern::Or(any) => any
            .iter()
            .try_fold(false, |found, one| Some(found || fits(one, value)?))?,
        _ => return None,
    })
}

/// `base.name(args)`, for what a rule of a string is likely to ask.
fn method(base: &Fixed, name: &str, args: &Args, value: &Fixed) -> Option<Fixed> {
    let Fixed::Str(text) = base else {
        return None;
    };
    Some(match (name, &args.given[..]) {
        ("char_len", []) => Fixed::Int(text.chars().count() as i128),
        ("byte_len", []) => Fixed::Int(text.len() as i128),
        ("starts_with" | "ends_with" | "contains", [part]) => {
            let Fixed::Str(part) = work_out(part, value)? else {
                return None;
            };
            Fixed::Bool(match name {
                "starts_with" => text.starts_with(&part),
                "ends_with" => text.ends_with(&part),
                _ => text.contains(&part),
            })
        }
        _ => return None,
    })
}
