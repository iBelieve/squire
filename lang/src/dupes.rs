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
//! Two runs that are the same but for one statement are copies too: one
//! has it changed, or has one that the other lacks. It can be anywhere in
//! them, such as in the body of a loop. Only the lines that are the same
//! count, and the statement has to be shorter than they are.
//!
//! `squire health` lists the shorter repeats too, so a file's distance
//! to the limit shows before it is reached.

use crate::ast::{
    Args, At, Block, Expr, FnDef, Maker, Node, Pattern, Piece, Stmt, StmtKind, Target, TypeExpr, walk,
};
use crate::diag::{Diagnostic, Kind};
use crate::lexer::{Pos, Tok, lex};
use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

/// The fewest code lines a repeat may have to be an error.
pub const LIMIT: u32 = 5;

/// A piece of code found more than once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repeat {
    /// The code lines in its shortest copy, without a statement that
    /// differs.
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
    /// The one statement that is not the same as in the original, if the
    /// rest is.
    pub changed: Option<Change>,
    /// Whether it is new: not inside a copy of a longer repeat (and not
    /// the original). Only new copies are errors.
    pub new: bool,
}

/// The one statement in which two runs differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    /// Its first and last line in the original, if it is there.
    pub from: Option<(u32, u32)>,
    /// And in the copy.
    pub to: Option<(u32, u32)>,
}

impl fmt::Display for Change {
    /// What the copy has: `line 9 changed from line 3`.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let lines = |(line, end)| match line == end {
            true => format!("line {line}"),
            false => format!("lines {line}-{end}"),
        };
        match (self.from, self.to) {
            (Some(from), Some(to)) => write!(f, "{} changed from {}", lines(to), lines(from)),
            (Some(from), None) => write!(f, "{} left out", lines(from)),
            (None, Some(to)) => write!(f, "{} added", lines(to)),
            (None, None) => Ok(()),
        }
    }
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

    // Each statement, and its hash alone: a statement found once cannot
    // be part of an exact copy, so those runs stop at one.
    let code: Vec<Vec<Code>> = segments
        .iter()
        .map(|stmts| stmts.iter().map(|s| names.code(s)).collect())
        .collect();
    let alone: Vec<Vec<u64>> = code
        .iter()
        .map(|stmts| stmts.iter().map(|s| hash(s, true)).collect())
        .collect();
    let mut found: HashMap<u64, u32> = HashMap::new();
    for &h in alone.iter().flatten() {
        *found.entry(h).or_default() += 1;
    }

    // Every run long enough, by its hash.
    let mut runs: Vec<Run> = Vec::new();
    let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
    for (segment, stmts) in code.iter().enumerate() {
        for first in 0..stmts.len() {
            let mut hasher = Hashing::default();
            for last in first..stmts.len() {
                if found[&alone[segment][last]] < 2 {
                    break;
                }
                hasher.add(&stmts[last], true);
                let (line, end) = (stmts[first].line, stmts[last].end);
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

    // The groups of copies that do not overlap.
    let mut groups: Vec<Group> = by_hash
        .into_values()
        .filter(|found| found.len() > 1)
        .filter_map(|found| {
            let mut found: Vec<Run> = found.iter().map(|&i| runs[i]).collect();
            found.sort_by_key(|r| (r.line, r.end));
            let mut kept: Vec<Run> = Vec::new();
            for run in found {
                if kept.last().is_none_or(|k| k.end < run.line) {
                    kept.push(run);
                }
            }
            (kept.len() > 1).then_some(Group {
                runs: kept,
                near: false,
            })
        })
        .collect();
    groups.extend(near_copies(&code, &code_lines, min_lines));
    // The longest first, but exact copies that are errors before the
    // near ones, which are harder to fix.
    groups.sort_by_key(|g| {
        let lines = g.lines();
        (
            g.near || lines < LIMIT,
            Reverse(lines),
            g.near,
            g.runs[0].line,
            g.runs[1].line,
        )
    });

    // A copy inside a copy of a longer repeat is part of that one. So is
    // a near copy where both sides overlap one: the ends of the two
    // differ only in which statement they leave out.
    let mut taken: Vec<(u32, u32)> = Vec::new();
    let mut out = Vec::new();
    for Group { mut runs, near } in groups {
        let lines = runs.iter().map(|r| r.lines).min().unwrap_or(0);
        let inside = |run: &Run| taken.iter().any(|&(a, b)| a <= run.line && run.end <= b);
        let overlaps = |run: &Run| taken.iter().any(|&(a, b)| a <= run.end && run.line <= b);
        if runs
            .iter()
            .all(|run| if near { overlaps(run) } else { inside(run) })
        {
            continue;
        }
        // The original is the first copy that is part of a longer
        // repeat, if one is (the others copy it), else the first.
        let first = runs.iter().position(inside).unwrap_or(0);
        let original = runs.remove(first);
        runs.insert(0, original);
        let copies = runs
            .iter()
            .enumerate()
            .map(|(i, run)| {
                let both = (i > 0)
                    .then(|| Pairing::default().align(original.of(&code), run.of(&code), true))
                    .flatten()
                    .map(|(both, ..)| both);
                Site {
                    line: run.line,
                    end: run.end,
                    differs: both.as_ref().map_or_else(Vec::new, |b| differences(&b.items)),
                    changed: both.and_then(|b| b.change),
                    new: i > 0 && !inside(run),
                }
            })
            .collect();
        taken.extend(runs.iter().map(|r| (r.line, r.end)));
        out.push(Repeat { lines, copies });
    }
    out.sort_by_key(|r| Reverse(r.lines));
    out
}

/// The pairs of runs that are the same but for one statement, with
/// `min_lines` code lines or more that are the same.
fn near_copies(code: &[Vec<Code>], code_lines: &CodeLines, min_lines: u32) -> Vec<Group> {
    // Both runs start with the same statement, or with one that differs
    // only inside its blocks.
    let mut starts: HashMap<u64, Vec<(usize, usize)>> = HashMap::new();
    let heads: Vec<Vec<u64>> = code
        .iter()
        .map(|stmts| stmts.iter().map(|s| hash(s, false)).collect())
        .collect();
    for (segment, heads) in heads.iter().enumerate() {
        for (i, &head) in heads.iter().enumerate() {
            starts.entry(head).or_default().push((segment, i));
        }
    }
    let mut out = Vec::new();
    // The starts inside a longer pair of runs, which has them.
    let mut covered: HashSet<[(usize, usize); 2]> = HashSet::new();
    for (segment, heads) in heads.iter().enumerate() {
        for (i, head) in heads.iter().enumerate() {
            let a = &code[segment][i..];
            for &(other, j) in &starts[head] {
                let b = &code[other][j..];
                if b[0].line <= a[0].line || covered.contains(&[(segment, i), (other, j)]) {
                    continue;
                }
                // The first run ends before the second starts.
                let a = &a[..a.iter().take_while(|s| s.end < b[0].line).count()];
                let both = Pairing::default();
                let clash = both.clash.clone();
                let same = both.clone().same_start(a, b);
                let aligned = both.align(a, b, false);
                // A later start gives more only if the names paired before
                // it are in the way.
                if !clash.get() {
                    covered.extend((1..same).map(|n| [(segment, i + n), (other, j + n)]));
                }
                let Some((both, count_a, count_b)) = aligned else {
                    continue;
                };
                let Some(change) = both.change else { continue };
                let run = |segment: usize, first: usize, count: usize, changed: Option<(u32, u32)>| {
                    let last = first + count - 1;
                    let (line, end) = (code[segment][first].line, code[segment][last].end);
                    let changed = changed.map_or(0, |(line, end)| code_lines.count(line, end));
                    let lines = code_lines.count(line, end).saturating_sub(changed);
                    let run = Run {
                        segment,
                        first,
                        last,
                        line,
                        end,
                        lines,
                    };
                    (run, changed)
                };
                let (a, changed_a) = run(segment, i, count_a, change.from);
                let (b, changed_b) = run(other, j, count_b, change.to);
                let group = Group {
                    runs: vec![a, b],
                    near: true,
                };
                if group.lines() >= min_lines && changed_a.max(changed_b) < group.lines() {
                    out.push(group);
                }
            }
        }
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
    let places = |how: &str, same: &str| {
        format!(
            "lines {}-{} {how} lines {}-{} ({lines} {same}code lines; a repeat may have at most {})",
            copy.line,
            copy.end,
            original.line,
            original.end,
            LIMIT - 1
        )
    };
    let differs = copy.differs.join(", ");
    match copy.changed {
        Some(change) => {
            let differs = match differs.as_str() {
                "" => String::new(),
                _ => format!(", and {differs}"),
            };
            format!(
                "{}, differing in one statement ({change}){differs}: move what is the same into a function that takes what differs as parameters",
                places("nearly repeat", "equal ")
            )
        }
        None if differs.is_empty() => format!(
            "{}: move them into a function and call it from both places",
            places("repeat", "")
        ),
        None => format!(
            "{}, differing only in {differs}: move them into a function that takes these as parameters",
            places("repeat", "")
        ),
    }
}

/// The hash of a statement alone, each local name by where it first
/// appears in it; with what is in its blocks, or without.
fn hash(stmt: &Code, blocks: bool) -> u64 {
    let mut hasher = Hashing::default();
    hasher.add(stmt, blocks);
    hasher.hasher.finish()
}

/// A run's hash so far.
#[derive(Default)]
struct Hashing<'a> {
    hasher: DefaultHasher,
    renamed: HashMap<&'a Rc<str>, u32>,
}

impl<'a> Hashing<'a> {
    /// Add a statement, with what is in its blocks or without.
    fn add(&mut self, stmt: &'a Code, blocks: bool) {
        for part in &stmt.parts {
            match part {
                Part::Item(Item {
                    norm: Norm::Label(label),
                    ..
                }) => {
                    0u8.hash(&mut self.hasher);
                    label.hash(&mut self.hasher);
                }
                Part::Item(Item {
                    norm: Norm::Local(name),
                    ..
                }) => {
                    let next = self.renamed.len() as u32;
                    1u8.hash(&mut self.hasher);
                    self.renamed.entry(name).or_insert(next).hash(&mut self.hasher);
                }
                Part::Block(stmts) => {
                    3u8.hash(&mut self.hasher);
                    if blocks {
                        stmts.len().hash(&mut self.hasher);
                        for stmt in stmts {
                            self.add(stmt, blocks);
                        }
                    }
                }
            }
        }
        2u8.hash(&mut self.hasher);
    }
}

/// Runs that are copies of each other, in line order.
struct Group {
    runs: Vec<Run>,
    /// Whether they differ in a statement (then there are two).
    near: bool,
}

impl Group {
    /// The code lines in the shortest.
    fn lines(&self) -> u32 {
        self.runs.iter().map(|r| r.lines).min().unwrap_or(0)
    }
}

/// A run of statements: `first..=last` of a segment.
#[derive(Clone, Copy)]
struct Run {
    segment: usize,
    first: usize,
    last: usize,
    line: u32,
    end: u32,
    /// Its code lines, without a statement that differs.
    lines: u32,
}

impl Run {
    /// Its statements, of all the `code`.
    fn of<'a>(&self, code: &'a [Vec<Code>]) -> &'a [Code] {
        &code[self.segment][self.first..=self.last]
    }
}

/// Two runs, compared so far: what is the same in both, and the one
/// statement that is not.
#[derive(Clone, Default)]
struct Pairing<'a> {
    items: Vec<(&'a Item, &'a Item)>,
    /// Each local name of the first run and what the second calls it.
    names: Vec<(&'a str, &'a str)>,
    change: Option<Change>,
    /// Whether a statement was not the same because of the names paired
    /// before it, in any way that was tried.
    clash: Rc<Cell<bool>>,
}

impl<'a> Pairing<'a> {
    /// Whether two items are the same, given the names so far.
    fn item(&mut self, a: &'a Item, b: &'a Item) -> bool {
        let same = match (&a.norm, &b.norm) {
            (Norm::Label(a), Norm::Label(b)) => a == b,
            (Norm::Local(a), Norm::Local(b)) => {
                let (a, b): (&str, &str) = (a, b);
                match self.names.iter().find(|n| n.0 == a || n.1 == b) {
                    Some(&known) => {
                        if known != (a, b) {
                            self.clash.set(true);
                        }
                        known == (a, b)
                    }
                    None => {
                        self.names.push((a, b));
                        true
                    }
                }
            }
            _ => false,
        };
        if same {
            self.items.push((a, b));
        }
        same
    }

    /// Whether two statements are the same. If not, nothing is added.
    fn same(&mut self, a: &'a Code, b: &'a Code) -> bool {
        let (items, names) = (self.items.len(), self.names.len());
        let same = a.parts.len() == b.parts.len()
            && a.parts.iter().zip(&b.parts).all(|parts| match parts {
                (Part::Item(a), Part::Item(b)) => self.item(a, b),
                (Part::Block(a), Part::Block(b)) => a.len() == b.len() && self.same_start(a, b) == a.len(),
                _ => false,
            });
        if !same {
            self.items.truncate(items);
            self.names.truncate(names);
        }
        same
    }

    /// How many statements two runs start with that are the same.
    fn same_start(&mut self, a: &'a [Code], b: &'a [Code]) -> usize {
        a.iter().zip(b).take_while(|(a, b)| self.same(a, b)).count()
    }

    /// Compare two statements that differ only inside their blocks, by
    /// one statement there.
    fn inside(mut self, a: &'a Code, b: &'a Code) -> Option<Self> {
        if a.parts.len() != b.parts.len() {
            return None;
        }
        for parts in a.parts.iter().zip(&b.parts) {
            match parts {
                (Part::Item(a), Part::Item(b)) => {
                    if !self.item(a, b) {
                        return None;
                    }
                }
                (Part::Block(a), Part::Block(b)) => self = self.align(a, b, true)?.0,
                _ => return None,
            }
        }
        Some(self)
    }

    /// Compare two runs, skipping one statement that differs unless one
    /// was skipped before: the best way to do so, and how many statements
    /// of each run it takes. That is as far as they are the same, or if
    /// `whole`, all of both or nothing.
    fn align(mut self, a: &'a [Code], b: &'a [Code], whole: bool) -> Option<(Self, usize, usize)> {
        // Where a statement pairs new names, and how much was before it.
        let mut pairs_names = Vec::new();
        let mut same = 0;
        while same < a.len().min(b.len()) {
            let (items, names) = (self.items.len(), self.names.len());
            if !self.same(&a[same], &b[same]) {
                break;
            }
            if self.names.len() > names {
                pairs_names.push((same, items, names));
            }
            same += 1;
        }
        let ended = same == a.len() && same == b.len();
        if ended || self.change.is_some() {
            return (ended || !whole).then_some((self, same, same));
        }
        let mut ways = Vec::new();
        if let (Some(next_a), Some(next_b)) = (a.get(same), b.get(same))
            && let Some(both) = self.clone().inside(next_a, next_b)
        {
            let at = same + 1;
            let way = both.align(&a[at..], &b[at..], whole);
            ways.extend(way.map(|(both, more_a, more_b)| (both, at + more_a, at + more_b)));
        }
        self.skip(a, b, same, whole, &mut ways);
        // The statement that differs can look the same as the other's next
        // one, and pair names wrongly.
        if self.clash.get() {
            for (at, items, names) in pairs_names {
                let mut before = self.clone();
                before.items.truncate(items);
                before.names.truncate(names);
                before.skip(a, b, at, whole, &mut ways);
            }
        }
        // The first of the best.
        ways.into_iter().rev().max_by_key(|(both, ..)| both.items.len())
    }

    /// Add to `ways` those that skip a statement after the first `at` of
    /// each run, which are compared: one of the first run, of the second
    /// or of both.
    fn skip(
        &self,
        a: &'a [Code],
        b: &'a [Code],
        at: usize,
        whole: bool,
        ways: &mut Vec<(Self, usize, usize)>,
    ) {
        // A run neither starts nor ends with the statement that differs:
        // it is the shorter run without it.
        if self.items.is_empty() {
            return;
        }
        let (next_a, next_b) = (a.get(at), b.get(at));
        let lines = |stmt: &Code| (stmt.line, stmt.end);
        for (from, to) in [(next_a, next_b), (None, next_b), (next_a, None)] {
            if from.is_none() && to.is_none() {
                continue;
            }
            let (at_a, at_b) = (at + usize::from(from.is_some()), at + usize::from(to.is_some()));
            let mut both = self.clone();
            both.change = Some(Change {
                from: from.map(lines),
                to: to.map(lines),
            });
            if let Some((both, more_a, more_b)) = both.align(&a[at_a..], &b[at_b..], whole)
                && (whole || more_a > 0)
            {
                ways.push((both, at_a + more_a, at_b + more_b));
            }
        }
    }
}

/// The names and literals that differ between two runs that look the
/// same, as `a vs b`, each once, the first few: what a function both
/// call would take as parameters. A name the run defines is left out:
/// the function names it as it likes.
fn differences(items: &[(&Item, &Item)]) -> Vec<String> {
    const MOST: usize = 4;
    let mut defined: HashMap<&str, bool> = HashMap::new();
    let mut out: Vec<String> = Vec::new();
    for (x, y) in items {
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
    for token in lex(source).unwrap_or_default() {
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
    walk(block, false, &mut |node| match node {
        Node::Stmt(StmtKind::Fn(def)) | Node::Expr(Expr::Fn(def)) => defs.push(def),
        Node::Stmt(StmtKind::Impl(imp)) => defs.extend(imp.methods.iter().map(|m| &**m)),
        Node::Stmt(StmtKind::Trait(t)) => {
            defs.extend(t.methods.iter().filter(|m| m.default).map(|m| &*m.def))
        }
        Node::Expr(Expr::Block(inner)) => out.push(inner),
        Node::Expr(Expr::If(_, then, _)) => out.push(then),
        Node::Expr(Expr::While(_, body) | Expr::WhileLet(_, _, body)) => out.push(body),
        Node::Expr(Expr::For(_, _, body, _)) => out.push(body),
        _ => {}
    });
    for def in defs {
        fns.push(def);
        out.push(&def.body);
        walk_blocks(&def.body, out, fns);
    }
}

/// A statement, for comparing.
struct Code {
    line: u32,
    end: u32,
    parts: Vec<Part>,
}

enum Part {
    Item(Item),
    /// A block in it, such as a loop's body.
    Block(Vec<Code>),
}

/// An item of a statement.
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
            walk(&def.body, false, &mut |node| match node {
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

    /// `stmt`, for comparing.
    fn code(&self, stmt: &Stmt) -> Code {
        let mut out = Items {
            names: self,
            out: Vec::new(),
        };
        out.stmt(&stmt.kind);
        Code {
            line: stmt.pos.line,
            end: stmt.end,
            parts: out.out,
        }
    }
}

struct Items<'a> {
    names: &'a Names,
    out: Vec<Part>,
}

impl Items<'_> {
    fn push(&mut self, item: Item) {
        self.out.push(Part::Item(item));
    }

    fn label(&mut self, label: impl Into<String>) {
        self.push(Item {
            norm: Norm::Label(label.into()),
            binds: false,
            raw: None,
        });
    }

    /// A literal: its type, and its text to say what differs.
    fn literal(&mut self, ty: impl Into<String>, raw: String) {
        self.push(Item {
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
        self.push(Item {
            norm,
            binds: false,
            raw: Some(name.clone()),
        });
    }

    /// A name being defined.
    fn bind(&mut self, name: &Rc<str>) {
        self.name(name);
        if let Some(Part::Item(item)) = self.out.last_mut() {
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
        let stmts = block.stmts.iter().map(|s| self.names.code(s)).collect();
        self.out.push(Part::Block(stmts));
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
            Expr::Int(n, width) => self.literal(format!("{:?}", width.get()), n.to_string()),
            Expr::Float(x) => self.literal("Float", format!("{x:?}")),
            Expr::Char(c, byte) => {
                let ty = if byte.get() { "U8" } else { "Char" };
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
                match &*new.borrow() {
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
                self.label(format!("method {name} {:?}", callee.borrow()));
                self.expr(base);
                self.args(args);
            }
            Expr::Block(block) => self.block(block),
            Expr::If(cond, then, otherwise) => {
                self.label(format!("if {}", otherwise.is_some()));
                self.expr(cond);
                self.block(then);
                if let Some(otherwise) = otherwise {
                    self.expr(otherwise);
                }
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
        let Ok(checked) = crate::diag::checked_program(source) else {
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

    /// Two functions, with their bodies on lines 2-8 and 11-17.
    const NEAR: &str = "\
fn a(xs: List<Int>) -> Int {
    var n = 0
    print(xs.len())
    let most = 10
    for x in xs {
        n += x * most
    }
    n
}
fn b(ys: List<Int>) -> Int {
    var m = 0
    print(ys.len())
    let top = 10
    for y in ys {
        m += y * top
    }
    m
}
print(a([1]) + b([2]))
";

    /// `NEAR` with `old` in its second function as `new`, which has to be
    /// one error: its message.
    fn near(old: &str, new: &str) -> String {
        assert_eq!(NEAR.matches(old).count(), 1, "{old}");
        let found = errors(&NEAR.replace(old, new));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, 11);
        found[0].1.clone()
    }

    #[test]
    fn a_copy_with_one_statement_changed_is_found() {
        // In a block of it. The names are still matched up.
        assert_eq!(
            near("m += y * top", "m -= y * top"),
            "lines 11-17 nearly repeat lines 2-8 (6 equal code lines; a repeat may have at most 4), differing in one statement (line 15 changed from line 6), and xs vs ys: move what is the same into a function that takes what differs as parameters"
        );
        // Not in a block, and over several lines. It defines a name, which
        // is used after it.
        let message = near("let top = 10", "let top = int(\n        2.5\n    )");
        assert!(message.contains("(6 equal code lines"), "{message}");
        assert!(message.contains("(lines 13-15 changed from line 4)"), "{message}");
    }

    #[test]
    fn a_copy_with_a_statement_more_or_less_is_found() {
        let message = near(
            "        m += y * top\n",
            "        m += y * top\n        print(y)\n",
        );
        assert!(message.contains("(7 equal code lines"), "{message}");
        assert!(message.contains("(line 16 added)"), "{message}");
        let message = near("    let top = 10\n", "    let top = 10\n    print(m)\n");
        assert!(message.contains("(line 14 added)"), "{message}");
        let message = near(
            "        m += y * top\n",
            "        print(y)\n        m += y * top\n",
        );
        assert!(message.contains("(line 15 added)"), "{message}");
        // The other way round.
        let more = NEAR.replace(
            "        n += x * most\n",
            "        n += x * most\n        print(x)\n",
        );
        let found = errors(&more);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].1.contains("(line 7 left out)"), "{found:?}");
    }

    #[test]
    fn copies_with_two_statements_changed_are_not_found() {
        let source = NEAR
            .replace("m += y", "m -= y")
            .replace("let top = 10", "let top = ys.len()");
        assert!(check_program(&source).is_empty(), "{:?}", check_program(&source));
    }

    #[test]
    fn a_name_that_stands_for_another_one_is_a_change() {
        // b multiplies by its sum where a does by the most: the same shape,
        // but not the same variable.
        let source = NEAR
            .replace("let most = 10", "let most = n + 1")
            .replace("let top = 10", "let top = m + 1")
            .replace("m += y * top", "m += y * m + top");
        let source = source.replace("n += x * most", "n += x * most + most");
        let found = errors(&source);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].1.contains("(line 15 changed from line 6)"), "{found:?}");
    }

    #[test]
    fn names_paired_wrongly_do_not_hide_a_near_copy() {
        // The first line pairs p with q, but the rest is about p in both.
        let source = "\
fn a(p: Int, _q: Int) {
    print(p)
    print(1.5)
    print(true)
    print(p + 1)
    print('c')
    print(p)
    print([p])
}
fn b(p: Int, q: Int) {
    print(q)
    print(1.5)
    print(true)
    print(p * 2)
    print('c')
    print(p)
    print([p])
}
a(p: 1, q: 2)
b(p: 1, q: 2)
";
        let found = errors(source);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].1.contains("(line 14 changed from line 5)"), "{found:?}");
        // The line added looks like the one after it.
        let body = "    print(true)\n    print(\"a\")\n    print(p)\n    print(r)\n    print([p])\n    print([r, p])\n}\n";
        let more = body.replace("    print(p)\n", "    print(q)\n    print(p)\n");
        let source = format!(
            "fn a(p: Int, r: Int) {{\n{body}fn b(p: Int, r: Int, q: Int) {{\n{more}a(p: 1, r: 2)\nb(p: 1, r: 2, q: 3)\n"
        );
        let found = errors(&source);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].1.contains("(6 equal code lines"), "{found:?}");
        assert!(found[0].1.contains("(line 12 added)"), "{found:?}");
    }

    #[test]
    fn only_equal_lines_count_in_a_near_copy() {
        // 4 lines that are the same, and one that is not.
        let source = "\
fn a(x: Int) {
    print(x)
    print(x + 1)
    print(x * 2)
    print(\"a\")
    print(x)
}
fn b(x: Int) {
    print(x)
    print(x + 1)
    print(x - 2)
    print(\"b\")
    print(x)
}
a(1)
b(2)
";
        assert!(check_program(source).is_empty(), "{:?}", check_program(source));
        assert_eq!(repeats_in(source), [(4, vec![2, 9])]);
        // One more, and it is an error.
        let more = source.replace("    print(x)\n}", "    print(x)\n    print(true)\n}");
        assert_eq!(errors(&more).len(), 1);
        // But not if what differs is longer than what is the same.
        let long = "    if x > 1 {\n        print(1)\n        print(2.5)\n        print('c')\n        print(nil)\n    }\n";
        let source = more.replace("    print(x - 2)\n", long);
        assert!(check_program(&source).is_empty(), "{:?}", check_program(&source));
    }

    #[test]
    fn a_near_copy_around_an_exact_one_is_one_error() {
        // Lines 4-10 and 15-21 are the same: the message about them is the
        // simpler one, so what differs before them is not told.
        let source = NEAR.replace(
            "    var n = 0\n",
            "    print(true)\n    print(1.5)\n    var n = 0\n",
        );
        let source = source.replace(
            "    var m = 0\n",
            "    print(true)\n    print('c')\n    var m = 0\n",
        );
        let found = errors(&source);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].1.starts_with("lines 15-21 repeat lines 4-10"),
            "{found:?}"
        );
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
        let prelude = crate::parser::prelude();
        Checker::default()
            .check_program(&prelude)
            .expect("the prelude checks");
        assert_eq!(diagnostics(PRELUDE, &prelude), []);
    }
}
