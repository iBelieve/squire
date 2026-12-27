//! What a program uses of the language, for the test that the shared test
//! programs (`lang/programs`) cover all of it: every form of syntax, and
//! every operator and built-in with every kind of type the checker lets
//! it take. Those programs run through the interpreter and the compiler
//! both, so a feature one of them lacks fails the tests.
//!
//! [`Uses`] goes through a checked program's code from its top level: each
//! function it calls, once for each set of type arguments, as the code
//! generator does.

use crate::ast::{
    Args, At, BinOp, Block, Callee, Expr, FnDef, Form, Holds, Node, Pattern, Piece, Seen, StmtKind, Target,
    UnOp, walk, walk_expr, walk_stmt,
};
use crate::check::{Body, Checker, replace_params, type_key};
use crate::types::Ty;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

/// What programs use, as the test names it: `binary + Int Int`, `expr if`.
#[derive(Default)]
pub struct Uses {
    pub seen: BTreeSet<String>,
}

impl Uses {
    /// Add what the last of `blocks` uses, which are all of a program's.
    pub fn program(&mut self, checker: &Checker, blocks: &[&Block]) {
        let fns = functions(blocks);
        let mut code = Code {
            checker,
            fns: &fns,
            types: Vec::new(),
            seen: &mut self.seen,
            next: Vec::new(),
        };
        let program = blocks.last().expect("the program");
        code.top_level(program);
        // A trait's own code of a method, which a type without one gets: its
        // body's first type parameter is the type.
        let all = || blocks.iter().flat_map(|block| &block.stmts).map(|it| &it.kind);
        let trait_of = |def: &Rc<FnDef>| {
            all().find_map(|it| match it {
                StmtKind::Trait(it) if it.methods.iter().any(|m| Rc::ptr_eq(&m.def, def)) => Some(&it.name),
                _ => None,
            })
        };
        let impl_of = |name: &str, of: &Rc<str>| {
            all().find_map(|it| match it {
                StmtKind::Impl(it)
                    if it.trait_name == *of
                        && name.rsplit_once('.').is_some_and(|(of, _)| *of == *it.target) =>
                {
                    Some(it)
                }
                _ => None,
            })
        };
        let mut done = HashSet::new();
        while let Some((name, args)) = code.next.pop() {
            if done.insert((name.clone(), args.clone())) {
                let def = &fns[&name];
                code.types = match trait_of(def).and_then(|of| impl_of(&name, of)) {
                    Some(it) => {
                        let (own, rest) = args.split_at(it.generics.len());
                        let target = replace_params(&checker.impl_target(it), own);
                        [&[target][..], rest].concat()
                    }
                    None => args,
                };
                code.block(&def.body);
            }
        }
    }
}

/// The functions of `blocks`, by name (methods as `Type.name`, an impl's too, and those that
/// a type gets from a trait's default).
fn functions(blocks: &[&Block]) -> HashMap<Rc<str>, Rc<FnDef>> {
    let mut fns = HashMap::new();
    let mut traits = HashMap::new();
    let stmts = || blocks.iter().flat_map(|block| &block.stmts);
    for stmt in stmts() {
        match &stmt.kind {
            StmtKind::Fn(def) => _ = fns.insert(def.name.clone().expect("named"), def.clone()),
            StmtKind::Trait(def) => _ = traits.insert(def.name.clone(), def.clone()),
            _ => {}
        }
    }
    for stmt in stmts() {
        let StmtKind::Impl(def) = &stmt.kind else { continue };
        for method in &def.methods {
            fns.insert(method.name.clone().expect("named"), method.clone());
        }
        let methods = traits.get(&def.trait_name).map_or(&[][..], |t| &t.methods);
        for method in methods.iter().filter(|m| m.default) {
            let name = format!("{}.{}", def.target, method.def.method_name());
            fns.entry(name.into()).or_insert_with(|| method.def.clone());
        }
    }
    fns
}

/// The code of one function, with its type arguments.
struct Code<'a> {
    checker: &'a Checker,
    fns: &'a HashMap<Rc<str>, Rc<FnDef>>,
    types: Vec<Ty>,
    seen: &'a mut BTreeSet<String>,
    /// The functions that code calls, with their type arguments.
    next: Vec<(Rc<str>, Vec<Ty>)>,
}

impl Code<'_> {
    fn note(&mut self, what: impl Into<String>) {
        self.seen.insert(what.into());
    }

    fn concrete(&self, ty: &Ty) -> Ty {
        self.checker.plain(&replace_params(ty, &self.types))
    }

    fn ty(&self, e: &At<Expr>) -> Ty {
        self.concrete(e.ty())
    }

    fn kind(&self, e: &At<Expr>) -> String {
        kind(self.checker, &self.ty(e))
    }

    fn block(&mut self, block: &Block) {
        walk(block, true, &mut |node, seen| self.node(node, seen));
    }

    /// The code that runs as the program starts. A function's is looked at where
    /// it is called.
    fn top_level(&mut self, block: &Block) {
        for it in &block.stmts {
            match &it.kind {
                // The build runs it.
                StmtKind::Let(..) if it.comptime => self.note("stmt const"),
                _ if it.comptime => self.note("stmt comptime assert"),
                StmtKind::Fn(_) | StmtKind::Impl(_) | StmtKind::Trait(_) => self.stmt(&it.kind),
                _ => walk_stmt(it, true, &mut |node, seen| self.node(node, seen)),
            }
        }
    }

    fn node(&mut self, node: Node, seen: Seen) {
        match node {
            Node::Stmt(kind) => self.stmt(kind),
            Node::Expr(e) => self.expr(e, seen),
        }
    }

    fn stmt(&mut self, it: &StmtKind) {
        self.note(stmt(it));
        match it {
            StmtKind::Unpack(pattern, value) => self.pattern(pattern, &self.ty(value)),
            StmtKind::LetElse(pattern, value, _) => self.pattern(&pattern.node, &self.ty(value)),
            StmtKind::Assign(target, op, value) => {
                if let Target::Index(list, _) = target {
                    self.note(format!("index= {}", self.kind(list)));
                }
                if let Some(op) = op {
                    // The place has the type of what it is set to, but for a shift.
                    self.note(format!("binary {op} {0} {0}", self.kind(value)));
                }
            }
            _ => {}
        }
    }

    fn expr(&mut self, e: &Expr, seen: Seen) {
        self.note(expr(e));
        // What an unreached copy has may have no type.
        let ty = seen.ty.map(|ty| self.concrete(ty)).unwrap_or(Ty::Nil);
        match e {
            Expr::Int(_, width) => self.note(format!("integer {}", width.name())),
            Expr::List(items) if items.len() > 1 && items.iter().all(is_number) => {
                self.note("expr list of number literals");
            }
            Expr::Var(name) if self.fns.contains_key(name) => self.call(name, &ty),
            Expr::Unary(UnOp::Neg, of) => self.note(format!("unary - {}", self.kind(of))),
            Expr::Unary(UnOp::Not, of) => self.note(format!("unary ! {}", self.kind(of))),
            Expr::Binary(op, a, b) => {
                self.note(format!("binary {op} {} {}", self.kind(a), self.kind(b)));
                if matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
                    self.compared(&self.ty(a));
                }
            }
            Expr::Index(on, _) => self.note(format!("index {}", self.kind(on))),
            Expr::For(_, of, ..) => self.note(format!("for {}", self.kind(of))),
            Expr::Interp(pieces) => pieces.iter().for_each(|it| self.note(piece(it))),
            Expr::Record(..) if self.is_enum(&ty) => self.note("expr case with fields"),
            Expr::WhileLet(pattern, value, _) => self.pattern(pattern, &self.ty(value)),
            Expr::Match(value, arms, _) => {
                let ty = self.ty(value);
                for arm in arms {
                    self.pattern(&arm.pattern, &ty);
                    if let Some(guard) = &arm.guard {
                        self.note("expr match with a guard");
                        walk_expr(guard, false, &mut |node, _| {
                            if let Node::Expr(Expr::Await(_)) = node {
                                self.note("expr match with a guard that suspends");
                            }
                        });
                    }
                }
            }
            Expr::Call(callee, args, new) => {
                self.args(args);
                let callee_ty = seen.callee.map(|ty| self.concrete(ty));
                match (new, &callee.node, callee_ty) {
                    (Some(name), _, Some(ty)) => self.call(name, &ty),
                    (None, Expr::Var(name), Some(ty)) if self.fns.contains_key(name) => self.call(name, &ty),
                    (None, Expr::Var(name), _)
                        if crate::builtins::find(name).is_some()
                            || crate::builtins::is_place_form(name, args.given.len()) =>
                    {
                        self.builtin(name, &args.all());
                    }
                    _ => {}
                }
            }
            Expr::Method(on, name, args, chosen) => {
                self.args(args);
                self.note(callee(chosen));
                let to = match chosen {
                    Callee::Method(name) | Callee::Static(name) => name.clone(),
                    Callee::Trait(_) => {
                        let ty = self.ty(on);
                        format!("{}.{name}", type_key(&ty).expect("it has the method")).into()
                    }
                    Callee::Builtin => {
                        let mut all = vec![&**on];
                        all.extend(&args.given);
                        self.builtin(name, &all);
                        return;
                    }
                    Callee::Cases(_) | Callee::CaseIndex => return,
                };
                if let Some(ty) = seen.callee {
                    self.call(&to, &self.concrete(ty));
                }
            }
            _ => {}
        }
    }

    fn is_enum(&self, ty: &Ty) -> bool {
        let Ty::Named(name, _) = ty else { return false };
        matches!(self.checker.type_info(name), Some(info) if matches!(info.body, Body::Enum(_)))
    }

    /// Note how a call gives its arguments.
    fn args(&mut self, args: &Args) {
        for name in &args.names {
            let form = if name.is_some() {
                "argument with a name"
            } else {
                "argument"
            };
            self.note(form);
        }
        if args.all().len() > args.given.len() {
            self.note("argument left out");
        }
    }

    /// A call of the global function `name`, whose type there is `ty`.
    fn call(&mut self, name: &Rc<str>, ty: &Ty) {
        if self.fns.contains_key(name) {
            let scheme = &self.checker.globals()[name].scheme;
            let mut args = vec![None; scheme.params.len()];
            bind(&self.checker.plain(&scheme.ty), ty, &mut args);
            let args = args.into_iter().map(|arg| arg.unwrap_or(Ty::Nil)).collect();
            self.next.push((name.clone(), args));
        }
    }

    fn builtin(&mut self, name: &str, args: &[&At<Expr>]) {
        if crate::builtins::is_place_form(name, args.len()) {
            let place = match args[0].node {
                Expr::Field(..) => "field",
                Expr::Index(..) => "item",
                _ => "var",
            };
            self.note(format!("call {name} {place}"));
            return;
        }
        self.note(format!("call {name}/{}", args.len()));
        for (i, arg) in args.iter().enumerate() {
            self.note(format!("call {name}/{} {i} {}", args.len(), self.kind(arg)));
        }
        match (name, args.first().map(|arg| self.ty(arg))) {
            ("sort", Some(Ty::List(item))) => self.compared(&item),
            ("min" | "max" | "__key_order", Some(ty)) => self.compared(&ty),
            _ => {}
        }
    }

    /// Two values of type `ty` are put in order, and so what they hold.
    fn compared(&mut self, ty: &Ty) {
        if !self.seen.insert(format!("compare {}", kind(self.checker, ty))) {
            return;
        }
        let parts = match ty {
            Ty::List(item) => vec![(**item).clone()],
            Ty::Tuple(parts) => parts.to_vec(),
            Ty::Named(name, args) => match self.checker.type_info(name) {
                Some(info) => info.body.types().map(|ty| replace_params(ty, args)).collect(),
                None => return,
            },
            _ => return,
        };
        parts.iter().for_each(|part| self.compared(part));
    }

    /// `it`, which values of type `ty` are matched with.
    fn pattern(&mut self, it: &Pattern, ty: &Ty) {
        self.note(pattern(it));
        let is_byte = ty.width().is_some();
        match (it, ty) {
            (Pattern::Int(_), _) => self.note(format!("pattern integer {}", kind(self.checker, ty))),
            (Pattern::Char(_), _) if is_byte => self.note("pattern Char for a U8"),
            (Pattern::Range(range), _) if range.chars && is_byte => {
                self.note("pattern range of characters for a U8");
            }
            (Pattern::Or(either), _) => either.iter().for_each(|one| self.pattern(one, ty)),
            (Pattern::Tuple(parts), Ty::Tuple(types)) => {
                for (part, ty) in parts.iter().zip(types.iter()) {
                    self.pattern(part, ty);
                }
            }
            (Pattern::Case(case, Some(held)), Ty::Named(name, args)) => {
                let info = self.checker.type_info(name).expect("an enum");
                let full = case.full();
                let case = full.rsplit('.').next().expect("a name");
                let Body::Enum(cases) = &info.body else { return };
                if let Some((_, Holds::One(ty))) = cases.iter().find(|(name, _)| **name == *case) {
                    let ty = self.checker.plain(&replace_params(ty, args));
                    self.pattern(held, &ty);
                }
            }
            (Pattern::Fields(_), _) if self.is_enum(ty) => self.note("pattern case with fields"),
            _ => {}
        }
    }
}

/// Whether it is a number as written, maybe negative.
fn is_number(e: &At<Expr>) -> bool {
    match &e.node {
        Expr::Int(..) | Expr::Float(_) | Expr::Char(..) => true,
        Expr::Unary(_, e) => is_number(e),
        _ => false,
    }
}

/// Match `pattern`, a type in a function's scheme, with `actual`: note what each
/// type parameter is.
fn bind(pattern: &Ty, actual: &Ty, out: &mut [Option<Ty>]) {
    let mut all = |a: &[Ty], b: &[Ty]| a.iter().zip(b).for_each(|(a, b)| bind(a, b, out));
    match (pattern, actual) {
        (Ty::Param(i), _) => {
            if let Some(slot @ None) = out.get_mut(*i as usize) {
                *slot = Some(actual.clone());
            }
        }
        (Ty::List(a), Ty::List(b)) | (Ty::Iter(a, _), Ty::Iter(b, _)) => bind(a, b, out),
        (Ty::Tuple(a), Ty::Tuple(b)) | (Ty::Named(_, a), Ty::Named(_, b)) => all(a, b),
        (Ty::Fn(params, ret, _), Ty::Fn(given, given_ret, _)) => {
            all(params, given);
            bind(ret, given_ret, out);
        }
        _ => {}
    }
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

/// Every form of expression, statement, pattern and call: what
/// [`expr`], [`stmt`], [`pattern`], [`callee`] and [`piece`] name. Each of
/// those matches without a catch-all, so syntax added to the language
/// does not build until it is named, and listed here.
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
    "expr defer",
    "expr within",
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
        Expr::Defer(..) => "expr defer",
        Expr::If(_, _, None) => "expr if",
        Expr::If(_, _, Some(_)) => "expr if else",
        Expr::IfAll(..) => "expr if with several conditions and an else",
        Expr::Timed(..) => "expr within",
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
        // A case with fields is one of these too: the type matched says.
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
