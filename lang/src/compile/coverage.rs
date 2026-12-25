//! What the compiler compiled, for the test that the shared test programs
//! (`lang/programs`) cover the whole language: every form of syntax, and
//! every operator and built-in with every kind of type the checker lets
//! it take. Those programs run through the interpreter and the compiler
//! both, so a feature one of them lacks fails the tests.
//!
//! The compiler notes each thing it compiles here; outside tests that
//! does nothing.

use crate::ast::{Args, Callee, Expr, Form, Pattern, Piece, StmtKind, Target};
use crate::check::{Body, Checker};
use crate::types::Ty;

#[cfg(test)]
thread_local! {
    static SEEN: std::cell::RefCell<Option<std::collections::BTreeSet<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Note that the compiler compiled `what`, if a test is watching.
#[cfg(test)]
pub fn note(what: impl FnOnce() -> String) {
    SEEN.with(|seen| {
        if let Some(seen) = &mut *seen.borrow_mut() {
            seen.insert(what());
        }
    });
}

#[cfg(not(test))]
#[inline(always)]
pub fn note(_: impl FnOnce() -> String) {}

/// Watch what the compiler compiles (on this thread) from now on.
#[cfg(test)]
pub fn watch() {
    SEEN.with(|seen| *seen.borrow_mut() = Some(Default::default()));
}

/// What it compiled since [`watch`].
#[cfg(test)]
pub fn seen() -> std::collections::BTreeSet<String> {
    SEEN.with(|seen| seen.borrow_mut().take().unwrap_or_default())
}

/// The kind of a type, as coverage counts them: each type, but a list by
/// what it holds, a function as any function, and a named type by what
/// kind of type it is.
pub fn kind(checker: &Checker, ty: &Ty) -> String {
    match ty {
        Ty::Nil => "Nil".into(),
        Ty::Bool => "Bool".into(),
        Ty::Int => "Int".into(),
        Ty::Sized(width) => width.name().into(),
        Ty::Float => "Float".into(),
        Ty::Char => "Char".into(),
        Ty::Str => "Str".into(),
        Ty::Bytes => "Bytes".into(),
        Ty::U8x16 => "U8x16".into(),
        Ty::Mask16 => "Mask16".into(),
        Ty::Range => "Range".into(),
        Ty::Writer => "Writer".into(),
        Ty::Started => "Started".into(),
        Ty::List(item) => format!("List<{}>", kind(checker, item)),
        Ty::Secret(of) => format!("Secret<{}>", kind(checker, of)),
        Ty::Iter(item, _) => format!("Iter<{}>", kind(checker, item)),
        Ty::Tuple(_) => "tuple".into(),
        Ty::Fn(..) => "fn".into(),
        Ty::Named(name, _) if matches!(&**name, "Option" | "Result") => name.to_string(),
        Ty::Named(name, _) => match checker.type_info(name) {
            Some(info) if info.resource => "resource".into(),
            Some(info) if info.class => "class".into(),
            Some(info) => match info.body {
                Body::Record(_) => "record".into(),
                Body::Enum(_) => "enum".into(),
                Body::Refined(ref base) => unreachable!("code runs with {base:?}"),
            },
            None => format!("unknown type {name}"),
        },
        Ty::Lent(ty) => format!("lent {}", kind(checker, ty)),
        Ty::Var(_) | Ty::Param(_) => "unknown".into(),
    }
}

/// Note how a call gives its arguments.
pub fn args(args: &Args) {
    for name in &args.names {
        let form = if name.is_some() {
            "argument with a name"
        } else {
            "argument"
        };
        note(|| form.into());
    }
    if args.all().len() > args.given.len() {
        note(|| "argument left out".into());
    }
}

/// Every form of expression, statement, pattern and call: what
/// [`expr`], [`stmt`], [`pattern`], [`callee`] and [`piece`] name. Each of
/// those matches without a catch-all, so syntax added to the language
/// does not build until it is named, and listed here.
#[cfg_attr(not(test), allow(dead_code))]
pub const FORMS: &[&str] = &[
    "expr nil",
    "expr Bool",
    "expr integer",
    "expr Float",
    "expr Char",
    "expr Char for a U8",
    "expr Str",
    "expr list",
    "expr list of number literals",
    "expr name",
    "expr unary",
    "expr await",
    "expr binary",
    "expr and",
    "expr or",
    "expr range",
    "expr call",
    "expr constructor call",
    "expr method call",
    "expr index",
    "expr block",
    "expr if",
    "expr if else",
    "expr if let",
    "expr if let else",
    "expr ensures",
    "expr while",
    "expr while let",
    "expr for",
    "expr fn",
    "expr interpolation",
    "expr record",
    "expr record with base",
    "expr case with fields",
    "expr field",
    "expr tuple",
    "expr tuple part",
    "expr match",
    "expr match with a guard",
    "expr match with a guard that suspends",
    "expr ?",
    "stmt let",
    "stmt const",
    "stmt comptime assert",
    "stmt let tuple",
    "stmt let record",
    "stmt let else",
    "stmt var",
    "stmt type",
    "stmt trait",
    "stmt impl",
    "stmt fn",
    "stmt assign name",
    "stmt assign name op",
    "stmt assign index",
    "stmt assign index op",
    "stmt assign field",
    "stmt assign field op",
    "stmt return",
    "stmt return value",
    "stmt break",
    "stmt continue",
    "stmt expr",
    "pattern _",
    "pattern name",
    "pattern integer",
    "pattern Char",
    "pattern Char for a U8",
    "pattern range",
    "pattern range of characters",
    "pattern range of characters for a U8",
    "pattern Str",
    "pattern Bool",
    "pattern case",
    "pattern case holding",
    "pattern tuple",
    "pattern record",
    "pattern case with fields",
    "pattern |",
    "pattern | with names",
    "argument",
    "argument with a name",
    "argument left out",
    "callee built-in",
    "callee method",
    "callee static",
    "callee trait",
    "callee cases",
    "callee index of a case",
    "piece text",
    "piece code",
];

pub fn expr(e: &Expr) -> &'static str {
    match e {
        Expr::Nil => "expr nil",
        Expr::Bool(_) => "expr Bool",
        Expr::Int(..) => "expr integer",
        Expr::Float(_) => "expr Float",
        Expr::Char(_, true) => "expr Char for a U8",
        Expr::Char(..) => "expr Char",
        Expr::Str(_) => "expr Str",
        Expr::List(..) => "expr list",
        Expr::Var(_) => "expr name",
        Expr::Case(_) => "expr case",
        Expr::Unary(..) => "expr unary",
        Expr::Await(_) => "expr await",
        Expr::Start(_) => "expr start",
        Expr::Binary(..) => "expr binary",
        Expr::And(..) => "expr and",
        Expr::Or(..) => "expr or",
        Expr::Range(..) => "expr range",
        Expr::Call(_, _, Some(_)) => "expr constructor call",
        Expr::Call(..) => "expr call",
        Expr::Method(..) => "expr method call",
        Expr::Index(..) => "expr index",
        Expr::Block(_) => "expr block",
        Expr::Body(_) => "expr body",
        Expr::If(_, _, None) => "expr if",
        Expr::If(_, _, Some(_)) => "expr if else",
        Expr::IfAll(..) => "expr if with several conditions and an else",
        Expr::While(..) => "expr while",
        Expr::WhileLet(..) => "expr while let",
        Expr::For(..) => "expr for",
        Expr::Fn(_) => "expr fn",
        Expr::Interp(_) => "expr interpolation",
        Expr::Record(_, _, None, _) => "expr record",
        Expr::Record(_, _, Some(_), _) => "expr record with base",
        Expr::Field(_, field) if field.starts_with(|c: char| c.is_ascii_digit()) => "expr tuple part",
        Expr::Field(..) => "expr field",
        Expr::Tuple(_) => "expr tuple",
        Expr::Match(_, _, Form::Match) => "expr match",
        Expr::Match(_, _, Form::IfLet) => "expr if let",
        Expr::Match(_, _, Form::IfLetElse) => "expr if let else",
        Expr::Match(_, _, Form::Ensures) => "expr ensures",
        Expr::Match(_, _, Form::Is) => "expr is",
        Expr::Try(_) => "expr ?",
    }
}

pub fn stmt(kind: &StmtKind) -> &'static str {
    match kind {
        StmtKind::Let(_, _, _, mutable) if mutable.0 => "stmt var",
        StmtKind::Let(..) => "stmt let",
        StmtKind::Unpack(Pattern::Tuple(_), _) => "stmt let tuple",
        StmtKind::Unpack(..) => "stmt let record",
        StmtKind::LetElse(..) => "stmt let else",
        StmtKind::Type(_) => "stmt type",
        StmtKind::Trait(_) => "stmt trait",
        StmtKind::Impl(_) => "stmt impl",
        StmtKind::Fn(_) => "stmt fn",
        StmtKind::Assign(target, op, _) => match (target, op.is_some()) {
            (Target::Var(_), false) => "stmt assign name",
            (Target::Var(_), true) => "stmt assign name op",
            (Target::Index(..), false) => "stmt assign index",
            (Target::Index(..), true) => "stmt assign index op",
            (Target::Field(..), false) => "stmt assign field",
            (Target::Field(..), true) => "stmt assign field op",
        },
        StmtKind::Return(None) => "stmt return",
        StmtKind::Return(Some(_)) => "stmt return value",
        StmtKind::Yield(_) => "stmt yield",
        StmtKind::Break => "stmt break",
        StmtKind::Continue => "stmt continue",
        StmtKind::ToElse => "stmt to else",
        StmtKind::Expr(_) => "stmt expr",
        StmtKind::Contract(contract) if contract.ensures => "stmt ensures",
        StmtKind::Contract(_) => "stmt requires",
        StmtKind::Test(..) => "stmt test",
    }
}

pub fn pattern(p: &Pattern) -> &'static str {
    match p {
        Pattern::Any => "pattern _",
        Pattern::Bind(_) => "pattern name",
        Pattern::Int(_) => "pattern integer",
        Pattern::Char(_) => "pattern Char",
        Pattern::Range(range) if range.chars => "pattern range of characters",
        Pattern::Range(_) => "pattern range",
        Pattern::Str(_) => "pattern Str",
        Pattern::Bool(_) => "pattern Bool",
        Pattern::Const(_) => unreachable!("checked code has the const's value"),
        Pattern::Case(_, None) => "pattern case",
        Pattern::Case(_, Some(_)) => "pattern case holding",
        Pattern::Tuple(_) => "pattern tuple",
        // The compiler notes a case with fields too, by the type matched.
        Pattern::Fields(_) => "pattern record",
        Pattern::Or(either) if either[0].names().is_empty() => "pattern |",
        Pattern::Or(_) => "pattern | with names",
    }
}

pub fn callee(callee: &Callee) -> &'static str {
    match callee {
        Callee::Builtin => "callee built-in",
        Callee::Method(_) => "callee method",
        Callee::Static(_) => "callee static",
        Callee::Trait(_) => "callee trait",
        Callee::Cases(_) => "callee cases",
        Callee::CaseIndex => "callee index of a case",
    }
}

pub fn piece(piece: &Piece) -> &'static str {
    match piece {
        Piece::Text(_) => "piece text",
        Piece::Code(_) => "piece code",
    }
}
