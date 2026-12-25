//! Duplicate code: runs of statements that say the same thing twice.
//!
//! A file is checked once it has no other errors, so the checker has
//! chosen what each call and method means. Each run of statements in a
//! block (a function's whole body, the body of an `if`, the top-level
//! code between definitions) becomes a list of items: the shape of the
//! code, the callee the checker chose for each call and method, each
//! literal by its type (`1` is an `Int`, not a one) and each local name
//! by where it first appears in the run, so two copies that rename their
//! variables or change a literal look the same. Global names (functions,
//! types, fields, methods) stay as they are: two runs that call different
//! functions are not copies.
//!
//! Runs that look the same, do not overlap and are [`LIMIT`] code lines
//! or longer are an error (blank lines and comments do not count): every
//! copy after the first, which is the original. The fix is always a
//! function that both places call, with what differs as parameters, so
//! the message lists what differs. There is no setting and no way to
//! allow one: Squire has no old code to grandfather.
//!
//! `squire health` lists the shorter repeats too, so a file's distance
//! to the limit shows before it is reached.

use crate::ast::{
    Args, At, Block, Expr, FnDef, Maker, Node, Pattern, Piece, Stmt, StmtKind, Target, TypeExpr, walk,
};
use crate::diag::{Diagnostic, Kind};
use crate::lexer::{Pos, Tok, lex};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

/// The fewest code lines a repeat may have to be an error.
pub const LIMIT: u32 = 5;

/// A piece of code found more than once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repeat {
    /// The code lines in its shortest copy.
    pub lines: u32,
    /// Its copies: the original, then the others in line order. The
    /// original is the first copy, or the first that is part of a longer
    /// repeat (which the others copy).
    pub copies: Vec<Site>,
}

/// One copy of a repeat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    /// Its first and last line.
    pub line: u32,
    pub end: u32,
    /// What differs from the original, as `this vs that`: the names
    /// and literals a function shared by both would take as parameters
    /// (not the names defined in it, which it can rename).
    pub differs: Vec<String>,
    /// Whether it is new: not inside a copy of a longer repeat (and not
    /// the original). Only new copies are errors.
    pub new: bool,
}

/// The repeats in `program` (parsed from `source`, and checked) of
/// `min_lines` code lines or more, longest first.
pub fn repeats(source: &str, program: &Block, min_lines: u32) -> Vec<Repeat> {
    let code_lines = code_lines(source);
    let names = Names::of(program);
    let mut segments: Vec<&[Stmt]> = Vec::new();
    // The top level, between its definitions: they are checked by their
    // bodies, which are blocks of their own.
    for part in program.stmts.split(|s| is_definition(&s.kind)) {
        if !part.is_empty() {
            segments.push(part);
        }
    }
    for block in blocks(program) {
        segments.push(&block.stmts);
    }

    // Each statement's items, and its hash alone: a statement found
    // once cannot be part of a copy, so runs stop at one.
    let items: Vec<Vec<Vec<Item>>> = segments
        .iter()
        .map(|stmts| stmts.iter().map(|s| names.items(s)).collect())
        .collect();
    let alone: Vec<Vec<u64>> = items
        .iter()
        .map(|stmts| stmts.iter().map(|s| hash(s)).collect())
        .collect();
    let mut found: HashMap<u64, u32> = HashMap::new();
    for &h in alone.iter().flatten() {
        *found.entry(h).or_default() += 1;
    }

    // Every run long enough, by its hash.
    let mut runs: Vec<Run> = Vec::new();
    let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
    for (segment, stmts) in segments.iter().enumerate() {
        let items = &items[segment];
        for first in 0..stmts.len() {
            let mut hasher = Hashing::default();
            for last in first..stmts.len() {
                if found[&alone[segment][last]] < 2 {
                    break;
                }
                hasher.add(&items[last]);
                let (line, end) = (stmts[first].pos.line, stmts[last].end);
                let lines = code_lines.count(line, end);
                if lines >= min_lines {
                    by_hash
                        .entry(hasher.hasher.finish())
                        .or_default()
                        .push(runs.len());
                    runs.push(Run {
                        segment,
                        first,
                        last,
                        line,
                        end,
                        lines,
                    });
                }
            }
        }
    }

    // The groups of copies that do not overlap, longest first.
    let mut groups: Vec<Vec<&Run>> = by_hash
        .into_values()
        .filter(|found| found.len() > 1)
        .filter_map(|found| {
            let mut found: Vec<&Run> = found.iter().map(|&i| &runs[i]).collect();
            found.sort_by_key(|r| (r.line, r.end));
            let mut kept: Vec<&Run> = Vec::new();
            for run in found {
                if kept.last().is_none_or(|k| k.end < run.line) {
                    kept.push(run);
                }
            }
            (kept.len() > 1).then_some(kept)
        })
        .collect();
    let lines = |group: &[&Run]| group.iter().map(|r| r.lines).min().unwrap_or(0);
    groups.sort_by_key(|g| (std::cmp::Reverse(lines(g)), g[0].line));

    // A copy inside a copy of a longer repeat is part of that one.
    let mut taken: Vec<(u32, u32)> = Vec::new();
    let mut out = Vec::new();
    for group in groups {
        let inside = |run: &Run| taken.iter().any(|&(a, b)| a <= run.line && run.end <= b);
        if group.iter().all(|run| inside(run)) {
            continue;
        }
        // The original is the first copy that is part of a longer
        // repeat, if one is (the others copy it), else the first.
        let mut group = group;
        let first = group.iter().position(|run| inside(run)).unwrap_or(0);
        let original = group.remove(first);
        group.insert(0, original);
        let original_items = run_items(&names, &segments, original);
        let copies = group
            .iter()
            .enumerate()
            .map(|(i, run)| Site {
                line: run.line,
                end: run.end,
                differs: if i == 0 {
                    Vec::new()
                } else {
                    differences(&original_items, &run_items(&names, &segments, run))
                },
                new: i > 0 && !inside(run),
            })
            .collect();
        taken.extend(group.iter().map(|r| (r.line, r.end)));
        out.push(Repeat {
            lines: lines(&group),
            copies,
        });
    }
    out
}

/// An error for each new copy of a repeat of [`LIMIT`] code lines or
/// more in `program`, in line order.
pub fn diagnostics(source: &str, program: &Block) -> Vec<Diagnostic> {
    let mut out: Vec<Diagnostic> = repeats(source, program, LIMIT)
        .iter()
        .flat_map(|repeat| {
            let original = &repeat.copies[0];
            repeat.copies.iter().filter(|c| c.new).map(move |copy| {
                Diagnostic::new(
                    Kind::Type,
                    Pos::line(copy.line),
                    message(repeat.lines, original, copy),
                )
            })
        })
        .collect();
    out.sort_by_key(|d| d.line);
    out
}

/// What the error for `copy` of `original` says.
fn message(lines: u32, original: &Site, copy: &Site) -> String {
    let what = format!(
        "lines {}-{} repeat lines {}-{} ({lines} code lines; a repeat may have at most {})",
        copy.line,
        copy.end,
        original.line,
        original.end,
        LIMIT - 1
    );
    if copy.differs.is_empty() {
        format!("{what}: move them into a function and call it from both places")
    } else {
        format!(
            "{what}, differing only in {}: move them into a function that takes these as parameters",
            copy.differs.join(", ")
        )
    }
}

/// The hash of a statement's items alone, each local name by where it
/// first appears in it.
fn hash(stmt: &[Item]) -> u64 {
    let mut hasher = Hashing::default();
    hasher.add(stmt);
    hasher.hasher.finish()
}

/// A run's hash so far.
#[derive(Default)]
struct Hashing<'a> {
    hasher: DefaultHasher,
    renamed: HashMap<&'a Rc<str>, u32>,
}

impl<'a> Hashing<'a> {
    /// Add a statement's items.
    fn add(&mut self, stmt: &'a [Item]) {
        for item in stmt {
            match &item.norm {
                Norm::Label(label) => {
                    0u8.hash(&mut self.hasher);
                    label.hash(&mut self.hasher);
                }
                Norm::Local(name) => {
                    let next = self.renamed.len() as u32;
                    1u8.hash(&mut self.hasher);
                    self.renamed.entry(name).or_insert(next).hash(&mut self.hasher);
                }
            }
        }
        2u8.hash(&mut self.hasher);
    }
}

/// A run of statements: `first..=last` of a segment.
struct Run {
    segment: usize,
    first: usize,
    last: usize,
    line: u32,
    end: u32,
    lines: u32,
}

fn run_items(names: &Names, segments: &[&[Stmt]], run: &Run) -> Vec<Item> {
    segments[run.segment][run.first..=run.last]
        .iter()
        .flat_map(|s| names.items(s))
        .collect()
}

/// The names and literals that differ between two runs that look the
/// same, as `a vs b`, each once, the first few: what a function both
/// call would take as parameters. A name the run defines is left out:
/// the function names it as it likes.
fn differences(a: &[Item], b: &[Item]) -> Vec<String> {
    const MOST: usize = 4;
    let mut defined: HashMap<&str, bool> = HashMap::new();
    let mut out: Vec<String> = Vec::new();
    for (x, y) in a.iter().zip(b) {
        let renamed = match &x.norm {
            Norm::Local(name) => *defined.entry(name).or_insert(x.binds),
            Norm::Label(_) => false,
        };
        if x.raw == y.raw || renamed {
            continue;
        }
        let pair = format!(
            "{} vs {}",
            x.raw.as_deref().unwrap_or(""),
            y.raw.as_deref().unwrap_or("")
        );
        if !out.contains(&pair) {
            if out.len() == MOST {
                out.push("more".into());
                break;
            }
            out.push(pair);
        }
    }
    out
}

/// Which lines have code, to count them.
struct CodeLines(Vec<u32>);

/// The code lines in `source`, as a running count: `0[n]` is how many
/// of lines `1..=n` have a token.
fn code_lines(source: &str) -> CodeLines {
    let mut has = Vec::new();
    for token in lex(source).expect("the code was read already") {
        if !matches!(token.tok, Tok::Newline | Tok::Eof) {
            let line = token.line as usize;
            if has.len() <= line {
                has.resize(line + 1, false);
            }
            has[line] = true;
        }
    }
    let mut count = vec![0];
    for line in 1..has.len() {
        count.push(count[line - 1] + u32::from(has[line]));
    }
    CodeLines(count)
}

impl CodeLines {
    /// The code lines in `first..=last`.
    fn count(&self, first: u32, last: u32) -> u32 {
        let at = |n: u32| self.0[(n as usize).min(self.0.len() - 1)];
        at(last) - at(first.saturating_sub(1))
    }
}

fn is_definition(kind: &StmtKind) -> bool {
    matches!(
        kind,
        StmtKind::Fn(_) | StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) | StmtKind::Test(..)
    )
}

/// Every block in `program`: function bodies (methods' and closures' too)
/// and the blocks in them.
fn blocks(program: &Block) -> Vec<&Block> {
    let mut out = Vec::new();
    walk_blocks(program, &mut out, &mut Vec::new());
    out
}

fn walk_blocks<'a>(block: &'a Block, out: &mut Vec<&'a Block>, fns: &mut Vec<&'a FnDef>) {
    let mut defs: Vec<&'a FnDef> = Vec::new();
    walk(block, false, &mut |node, _| match node {
        Node::Stmt(StmtKind::Fn(def)) | Node::Expr(Expr::Fn(def)) => defs.push(def),
        Node::Stmt(StmtKind::Impl(imp)) => defs.extend(imp.methods.iter().map(|m| &**m)),
        Node::Stmt(StmtKind::Trait(t)) => {
            defs.extend(t.methods.iter().filter(|m| m.default).map(|m| &*m.def))
        }
        Node::Expr(Expr::Block(inner) | Expr::Body(inner)) => out.push(inner),
        Node::Expr(Expr::Defer(body, cleanup)) => out.extend([&**body, &**cleanup]),
        Node::Expr(Expr::If(_, then, _)) => out.push(then),
        Node::Expr(Expr::While(_, body) | Expr::WhileLet(_, _, body)) => out.push(body),
        Node::Expr(Expr::For(_, _, body, _)) => out.push(body),
        _ => {}
    });
    // Those that check a type's rules are not the program's own code, nor are the
    // copies of a function with a comptime type parameter: their code is its.
    for def in defs
        .into_iter()
        .filter(|def| !def.is_check() && !def.is_comptime_copy())
    {
        fns.push(def);
        out.push(&def.body);
        walk_blocks(&def.body, out, fns);
    }
}

/// An item of a statement, for comparing.
struct Item {
    norm: Norm,
    /// Whether it is a name being defined (by `let`, a parameter, a loop
    /// or a pattern).
    binds: bool,
    /// The name or literal as written, to say what differs.
    raw: Option<Rc<str>>,
}

enum Norm {
    /// The code's shape, a global name or a literal's type.
    Label(String),
    /// A local name, numbered per run where it first appears.
    Local(Rc<str>),
}

/// Which names are local: defined inside a function, and not at the top
/// level.
struct Names {
    locals: HashSet<Rc<str>>,
}

impl Names {
    fn of(program: &Block) -> Names {
        let mut top: HashSet<Rc<str>> = HashSet::new();
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Let(name, ..) => {
                    top.insert(name.clone());
                }
                StmtKind::Unpack(pattern, _) => top.extend(pattern.names().into_iter().cloned()),
                StmtKind::Fn(def) => top.extend(def.name.clone()),
                StmtKind::Type(def) => {
                    top.insert(def.name.clone());
                }
                StmtKind::Trait(def) => {
                    top.insert(def.name.clone());
                }
                _ => {}
            }
        }
        let mut locals: HashSet<Rc<str>> = HashSet::new();
        let mut fns: Vec<&FnDef> = Vec::new();
        walk_blocks(program, &mut Vec::new(), &mut fns);
        for def in fns {
            for param in &def.params {
                locals.insert(param.name.clone());
            }
            walk(&def.body, false, &mut |node, _| match node {
                Node::Stmt(StmtKind::Let(name, ..)) => {
                    locals.insert(name.clone());
                }
                Node::Stmt(StmtKind::Unpack(pattern, _)) => {
                    locals.extend(pattern.names().into_iter().cloned())
                }
                Node::Stmt(StmtKind::LetElse(pattern, ..)) => {
                    locals.extend(pattern.names().into_iter().cloned())
                }
                Node::Stmt(StmtKind::Fn(def)) => locals.extend(def.name.clone()),
                Node::Expr(Expr::For(name, ..)) => {
                    locals.insert(name.clone());
                }
                Node::Expr(Expr::WhileLet(pattern, ..)) => {
                    locals.extend(pattern.names().into_iter().cloned());
                }
                Node::Expr(Expr::Match(_, arms, _)) => {
                    for arm in arms {
                        locals.extend(arm.pattern.names().into_iter().cloned());
                    }
                }
                _ => {}
            });
        }
        locals.retain(|name| !top.contains(name));
        Names { locals }
    }

    /// The items of `stmt`.
    fn items(&self, stmt: &Stmt) -> Vec<Item> {
        let mut out = Items {
            names: self,
            out: Vec::new(),
        };
        out.stmt(&stmt.kind);
        out.out
    }
}

struct Items<'a> {
    names: &'a Names,
    out: Vec<Item>,
}

impl Items<'_> {
    fn label(&mut self, label: impl Into<String>) {
        self.out.push(Item {
            norm: Norm::Label(label.into()),
            binds: false,
            raw: None,
        });
    }

    /// A literal: its type, and its text to say what differs.
    fn literal(&mut self, ty: impl Into<String>, raw: String) {
        self.out.push(Item {
            norm: Norm::Label(ty.into()),
            binds: false,
            raw: Some(raw.into()),
        });
    }

    fn name(&mut self, name: &Rc<str>) {
        let norm = if self.names.locals.contains(name) {
            Norm::Local(name.clone())
        } else {
            Norm::Label(format!("global {name}"))
        };
        self.out.push(Item {
            norm,
            binds: false,
            raw: Some(name.clone()),
        });
    }

    /// A name being defined.
    fn bind(&mut self, name: &Rc<str>) {
        self.name(name);
        if let Some(item) = self.out.last_mut() {
            item.binds = true;
        }
    }

    fn ty(&mut self, ty: &Option<TypeExpr>) {
        match ty {
            Some(ty) => self.label(format!("type {ty:?}")),
            None => self.label("no type"),
        }
    }

    fn block(&mut self, block: &Block) {
        self.label(format!("block {}", block.stmts.len()));
        for stmt in &block.stmts {
            self.stmt(&stmt.kind);
        }
    }

    fn function(&mut self, def: &FnDef) {
        self.label(format!(
            "fn {:?} {:?} {:?} {}",
            def.receiver,
            def.generics,
            def.bounds,
            def.params.len()
        ));
        for param in &def.params {
            self.label(format!("param own={}", param.own));
            self.bind(&param.name);
            self.ty(&param.ty);
            if let Some(default) = &param.default {
                self.label("default");
                self.expr(default);
            }
        }
        self.ty(&def.ret);
        self.block(&def.body);
    }

    fn stmt(&mut self, kind: &StmtKind) {
        match kind {
            StmtKind::Let(name, ty, value, mutable) => {
                self.label(format!("let var={}", mutable.0));
                self.bind(name);
                self.ty(ty);
                self.expr(value);
            }
            StmtKind::Unpack(pattern, value) => {
                self.label("unpack");
                self.pattern(pattern);
                self.expr(value);
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                self.label("let else");
                self.expr(value);
                self.block(otherwise);
                self.pattern(pattern);
            }
            StmtKind::Type(def) => self.label(format!("type {}", def.name)),
            StmtKind::Trait(def) => self.label(format!("trait {}", def.name)),
            StmtKind::Impl(def) => self.label(format!("impl {}", def.title())),
            StmtKind::Fn(def) => {
                self.label("fn statement");
                if let Some(name) = &def.name {
                    self.bind(name);
                }
                self.function(def);
            }
            StmtKind::Assign(target, op, value) => {
                self.label(format!("assign {op:?}"));
                match target {
                    Target::Var(name) => self.name(name),
                    Target::Index(list, index) => {
                        self.label("index");
                        self.expr(list);
                        self.expr(index);
                    }
                    Target::Field(base, field) => {
                        self.label(format!("field {field}"));
                        self.expr(base);
                    }
                }
                self.expr(value);
            }
            StmtKind::Return(value) => {
                self.label(format!("return {}", value.is_some()));
                if let Some(value) = value {
                    self.expr(value);
                }
            }
            StmtKind::Yield(value) => {
                self.label("yield");
                self.expr(value);
            }
            StmtKind::Break => self.label("break"),
            StmtKind::Continue => self.label("continue"),
            StmtKind::ToElse => self.label("to else"),
            StmtKind::Contract(contract) => {
                self.label(format!("contract {}", contract.ensures));
                self.expr(&contract.condition);
            }
            StmtKind::Test(name, _) => self.label(format!("test {name}")),
            StmtKind::Expr(expr) => {
                self.label("expr");
                self.expr(expr);
            }
        }
    }

    fn exprs(&mut self, what: &str, exprs: &[At<Expr>]) {
        self.label(format!("{what} {}", exprs.len()));
        for expr in exprs {
            self.expr(expr);
        }
    }

    fn args(&mut self, args: &Args) {
        for name in args.names.iter().flatten() {
            self.label(format!("name {}", name.node));
        }
        self.exprs("args", &args.given);
    }

    fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Nil => self.label("nil"),
            Expr::Bool(b) => self.literal("Bool", b.to_string()),
            Expr::Int(n, width) => self.literal(format!("{:?}", width), n.to_string()),
            Expr::Float(x) => self.literal("Float", format!("{x:?}")),
            Expr::Char(c, byte) => {
                let ty = if *byte { "U8" } else { "Char" };
                self.literal(ty, format!("{c:?}"))
            }
            Expr::Str(s) => self.literal("Str", format!("{s:?}")),
            Expr::List(items, _) => self.exprs("list", items),
            Expr::Tuple(items) => self.exprs("tuple", items),
            Expr::Var(name) => self.name(name),
            Expr::Case(case) => self.label(format!("case {}", case.full())),
            Expr::Unary(op, e) => {
                self.label(format!("unary {op:?}"));
                self.expr(e);
            }
            Expr::Await(e) => {
                self.label("await");
                self.expr(e);
            }
            Expr::Start(e) => {
                self.label("start");
                self.expr(e);
            }
            Expr::Try(e) => {
                self.label("try");
                self.expr(e);
            }
            Expr::Field(e, field) => {
                self.label(format!("field {field}"));
                self.expr(e);
            }
            Expr::Binary(op, a, b) => {
                self.label(format!("binary {op}"));
                self.expr(a);
                self.expr(b);
            }
            Expr::And(a, b) => {
                self.label("and");
                self.expr(a);
                self.expr(b);
            }
            Expr::Or(a, b) => {
                self.label("or");
                self.expr(a);
                self.expr(b);
            }
            Expr::Range(a, b) => {
                self.label("range");
                self.expr(a);
                self.expr(b);
            }
            Expr::Index(a, b) => {
                self.label("index");
                self.expr(a);
                self.expr(b);
            }
            Expr::Call(callee, args, new) => {
                match new {
                    // `Counter(args)`: its static function `new`.
                    Some(f) => self.label(format!("call {f}")),
                    None => {
                        self.label("call");
                        self.expr(callee);
                    }
                }
                self.args(args);
            }
            Expr::Method(base, name, args, callee) => {
                self.label(format!("method {name} {:?}", callee));
                self.expr(base);
                self.args(args);
            }
            Expr::Block(block) | Expr::Body(block) => self.block(block),
            Expr::Defer(body, cleanup) => {
                self.label("defer");
                self.block(cleanup);
                self.block(body);
            }
            Expr::If(cond, then, otherwise) => {
                self.label(format!("if {}", otherwise.is_some()));
                self.expr(cond);
                self.block(then);
                if let Some(otherwise) = otherwise {
                    self.expr(otherwise);
                }
            }
            Expr::IfAll(all, otherwise) => {
                self.label("if all");
                self.expr(all);
                self.expr(otherwise);
            }
            Expr::While(cond, body) => {
                self.label("while");
                self.expr(cond);
                self.block(body);
            }
            Expr::WhileLet(pattern, value, body) => {
                self.label("while let");
                self.expr(value);
                self.pattern(pattern);
                self.block(body);
            }
            Expr::For(name, iter, body, _) => {
                self.label("for");
                self.bind(name);
                self.expr(iter);
                self.block(body);
            }
            Expr::Fn(def) => self.function(def),
            Expr::Interp(pieces) => {
                self.label(format!("interp {}", pieces.len()));
                for piece in pieces {
                    match piece {
                        Piece::Text(text) => self.literal("text", format!("{text:?}")),
                        Piece::Code(e) => self.expr(e),
                    }
                }
            }
            Expr::Record(name, fields, base, _) => {
                let name = made(name);
                self.label(format!("record {name} {} {}", fields.len(), base.is_some()));
                for (field, value) in fields {
                    self.label(format!("field {field}"));
                    self.expr(value);
                }
                if let Some(base) = base {
                    self.expr(base);
                }
            }
            Expr::Match(scrutinee, arms, form) => {
                self.label(format!("{form:?} {}", arms.len()));
                self.expr(scrutinee);
                for arm in arms {
                    self.pattern(&arm.pattern);
                    if let Some(guard) = &arm.guard {
                        self.label("guard");
                        self.expr(guard);
                    }
                    self.expr(&arm.body);
                }
            }
        }
    }

    fn pattern(&mut self, pattern: &Pattern) {
        match pattern {
            Pattern::Any => self.label("_"),
            Pattern::Bind(name) => {
                self.label("bind");
                self.bind(name);
            }
            Pattern::Int(n) => self.literal("pattern Int", n.to_string()),
            Pattern::Char(c) => self.literal("pattern Char", format!("{c:?}")),
            Pattern::Range(range) => self.literal("pattern range", range.to_string()),
            Pattern::Str(s) => self.literal("pattern Str", format!("{s:?}")),
            Pattern::Bool(b) => self.literal("pattern Bool", b.to_string()),
            Pattern::Const(name) => self.literal("pattern const", name.to_string()),
            Pattern::Case(case, inner) => {
                self.label(format!("case pattern {} {}", case.full(), inner.is_some()));
                if let Some(inner) = inner {
                    self.pattern(inner);
                }
            }
            Pattern::Fields(p) => {
                let name = made(&p.name);
                self.label(format!("fields pattern {name} {} {}", p.fields.len(), p.rest));
                for (field, pattern) in &p.fields {
                    self.label(format!("field {field}"));
                    self.pattern(pattern);
                }
            }
            Pattern::Tuple(parts) => {
                self.label(format!("tuple pattern {}", parts.len()));
                for part in parts {
                    self.pattern(part);
                }
            }
            Pattern::Or(either) => {
                self.label(format!("either pattern {}", either.len()));
                for pattern in either {
                    self.pattern(pattern);
                }
            }
        }
    }
}

/// The label of what a `Name { ... }` makes, or takes apart.
fn made(name: &Maker) -> String {
    match name {
        Maker::Record(name) => name.to_string(),
        Maker::Case(case) => format!("case {}", case.full()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::Checker;
    use crate::diag::check_program;
    use crate::session::PRELUDE;

    /// The errors in `source`: their lines and messages.
    fn errors(source: &str) -> Vec<(u32, String)> {
        check_program(source)
            .into_iter()
            .map(|d| {
                assert_eq!(d.code, "duplicate-code", "{d:?}");
                (d.line, d.message)
            })
            .collect()
    }

    /// The repeats of 2 code lines or more: lines, and each copy's first
    /// line.
    fn repeats_in(source: &str) -> Vec<(u32, Vec<u32>)> {
        let Ok(checked) = crate::diag::checked_program(source, false) else {
            panic!("it checks")
        };
        repeats(source, &checked.program, 2)
            .into_iter()
            .map(|r| (r.lines, r.copies.iter().map(|c| c.line).collect()))
            .collect()
    }

    const SUMS: &str = "\
fn total(xs: List<Int>) -> Int {
    var n = 0
    for x in xs {
        n += x
    }
    // a comment

    n
}
fn sum(ys: List<Int>) -> Int {
    var m = 0
    for y in ys {
        m += y
    }
    m
}
print(total([1]) + sum([2]))
";

    #[test]
    fn copies_with_names_renamed_are_found() {
        // The comment and blank line do not count: 5 code lines each.
        assert_eq!(
            errors(SUMS),
            [(
                11,
                "lines 11-15 repeat lines 2-8 (5 code lines; a repeat may have at most 4), differing only in xs vs ys: move them into a function that takes these as parameters".into()
            )]
        );
        // A literal changed is a parameter too.
        let changed = SUMS.replace("var m = 0", "var m = 10");
        let found = errors(&changed);
        assert_eq!(found.len(), 1);
        assert!(
            found[0].1.contains("differing only in 0 vs 10, xs vs ys"),
            "{found:?}"
        );
        // The same code, names and all: nothing to pass.
        let same = SUMS.replace("fn sum(ys: List<Int>) -> Int {\n    var m = 0\n    for y in ys {\n        m += y\n    }\n    m\n}", "fn sum(xs: List<Int>) -> Int {\n    var n = 0\n    for x in xs {\n        n += x\n    }\n    n\n}");
        let found = errors(&same);
        assert!(
            found[0]
                .1
                .ends_with("4): move them into a function and call it from both places"),
            "{found:?}"
        );
    }

    #[test]
    fn four_lines_are_not_an_error_and_show_in_health() {
        let short = SUMS
            .replace("    m += y\n", "    m += y }\n")
            .replace("    }\n    m\n}", "    m\n}");
        assert!(check_program(&short).is_empty(), "{:?}", check_program(&short));
        assert_eq!(repeats_in(&short), [(4, vec![2, 11])]);
    }

    #[test]
    fn copies_differ_in_what_they_call_or_their_shape() {
        // Another function called, or another operator: not a copy.
        let other = "\
fn double(x: Int) -> Int { x * 2 }
fn triple(x: Int) -> Int { x * 3 }
fn a(xs: List<Int>) -> Int {
    var n = 0
    for x in xs {
        n += double(x)
    }
    n
}
fn b(xs: List<Int>) -> Int {
    var n = 0
    for x in xs {
        n += triple(x)
    }
    n
}
print(a([1]) + b([2]))
";
        assert!(check_program(other).is_empty());
        assert!(check_program(other.replace("n += triple(x)", "n -= double(x)")).is_empty());
        // The same call: a copy.
        assert_eq!(
            errors(&other.replace("triple(x)\n    }", "double(x)\n    }")).len(),
            1
        );
    }

    #[test]
    fn methods_are_compared_as_the_checker_chose_them() {
        // p.size() is Box.size in one place and Bag.size in the other.
        let source = "\
record Box { w: Int }
record Bag { n: Int }
fn Box.size(self) -> Int { self.w }
fn Bag.size(self) -> Int { self.n }
fn a(p: Box) -> Int {
    var n = 0
    n += p.size()
    n += p.size()
    n += p.size()
    n
}
fn b(p: Bag) -> Int {
    var n = 0
    n += p.size()
    n += p.size()
    n += p.size()
    n
}
print(a(Box { w: 1 }) + b(Bag { n: 2 }))
";
        assert!(check_program(source).is_empty(), "{:?}", check_program(source));
        // Literals of different types are different too.
        let source = "\
fn a() -> U8 {
    var n: U8 = 0
    n += 1
    n += 2
    n += 3
    n
}
fn b() -> Int {
    var n: Int = 0
    n += 1
    n += 2
    n += 3
    n
}
print(int(a()) + b())
";
        assert!(check_program(source).is_empty());
        assert_eq!(
            errors(&source.replace("U8", "Int").replace("int(a())", "a()")).len(),
            1
        );
    }

    #[test]
    fn copies_in_one_block_do_not_overlap() {
        // Three copies of two statements, each a line: the first is the
        // original, and lines 2-7 are no copy of lines 4-9.
        let body = "    print(\"a\")\n    print(1)\n".repeat(6);
        let source = format!("fn f() {{\n{body}}}\nf()\n");
        // Two copies of 6 lines (each three pairs).
        assert_eq!(errors(&source).iter().map(|e| e.0).collect::<Vec<_>>(), [8]);
    }

    #[test]
    fn a_shorter_copy_outside_a_longer_repeat_is_its_own_error() {
        // Lines 2-7 and 11-16 are copies; lines 20-24 copy the end of
        // both. Only the new copies are errors.
        let source = "\
fn a(xs: List<Int>) -> Int {
    print(\"start\")
    var n = 0
    for x in xs {
        n += x
    }
    n
}
fn b(xs: List<Int>) -> Int {
    print(\"start\")
    var n = 0
    for x in xs {
        n += x
    }
    n
}
fn c(xs: List<Int>) -> Int {
    var n = 0
    for x in xs {
        n += x
    }
    n
}
print(a([1]) + b([2]) + c([3]))
";
        let found = errors(source);
        assert_eq!(
            found.iter().map(|e| e.0).collect::<Vec<_>>(),
            [10, 18],
            "{found:?}"
        );
        assert!(
            found[0]
                .1
                .starts_with("lines 10-15 repeat lines 2-7 (6 code lines"),
            "{found:?}"
        );
        assert!(
            found[1]
                .1
                .starts_with("lines 18-22 repeat lines 3-7 (5 code lines"),
            "{found:?}"
        );
    }

    #[test]
    fn closures_branches_and_top_level_code_are_checked() {
        // The two branches of an if.
        let branch = "    var n = 0\n    for x in xs {\n        n += x\n    }\n    print(n)\n";
        let source = format!(
            "fn f(xs: List<Int>, up: Bool) {{\n  if up {{\n{branch}  }} else {{\n{branch}  }}\n}}\nf([1], true)\n"
        );
        assert_eq!(errors(&source).len(), 1);
        // Top-level code, between definitions.
        let top = "var n = 0\nfor x in [1, 2] {\n    n += x\n}\nprint(n)\n";
        let source = format!(
            "{top}fn g() {{}}\ng()\n{}",
            top.replace("var n", "var m")
                .replace("n +=", "m +=")
                .replace("(n)", "(m)")
        );
        // Its names are globals, so renaming them makes no copy...
        assert!(check_program(&source).is_empty(), "{:?}", check_program(&source));
        // ...but the same names do.
        let again = "n = 0\nfor x in [3] {\n    n += x\n}\nprint(n)\n";
        let source = format!("var n = 0\n{again}fn g() {{}}\ng()\n{again}");
        assert_eq!(errors(&source).len(), 1);
        // A closure's body.
        let source = format!(
            "let f = fn(xs: List<Int>) {{\n{branch}}}\nlet g = fn(ys: List<Int>) {{\n{}}}\nf([1])\ng([2])\n",
            branch.replace("xs", "ys")
        );
        assert_eq!(errors(&source).len(), 1);
    }

    #[test]
    fn long_rules_of_two_types_are_no_repeat() {
        let of = |name: &str, base: &str, parts: [&str; 5]| {
            format!(
                "type {name} = {base}\n    where {}\n",
                parts.join(" &&\n        ")
            )
        };
        let low = of(
            "Low",
            "Int",
            ["self > 0", "self < 90", "self != 7", "self != 8", "self != 9"],
        );
        let word = of(
            "Word",
            "Str",
            [
                "self.byte_len() > 0",
                "!self.contains(\" \")",
                "self.char_len() < 9",
                "self != \"a\"",
                "!self.starts_with(\"-\")",
            ],
        );
        assert_eq!(errors(&format!("{low}{word}")).len(), 0);
    }

    #[test]
    fn todos_do_not_stop_the_check() {
        let source = SUMS.replace(
            "print(total",
            "fn later() -> Int { todo() }\nprint(later() + total",
        );
        let codes: Vec<&str> = check_program(&source).iter().map(|d| d.code).collect();
        assert_eq!(codes, ["duplicate-code", "todo"]);
    }

    #[test]
    fn the_prelude_has_no_repeats() {
        let (_, prelude) = Checker::new();
        assert_eq!(diagnostics(PRELUDE, &prelude.block), []);
    }
}
