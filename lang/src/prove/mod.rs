//! A small prover: it finds the checks that cannot fail, of contracts, of
//! indexes and of numbers, so that compiled code does not make them.
//!
//! A `requires`, `ensures`, `where` or `invariant` is checked as the
//! program runs. Many are plainly true: `at` is at least 0 as it started
//! there and only grew, or the caller has just asked whether `n <
//! xs.len()`. The prover follows each function's code (`walk`), noting
//! what is known at each place about the whole numbers in it (what the
//! `if`s around it say, what the contracts of what it calls promise, how
//! long a list is), and asks its arithmetic (`linear`) whether the
//! condition follows. Nobody writes a proof, and one it cannot find is no
//! error: that check stays, as before. One whose opposite follows is: the
//! program would stop there each time ([`Proofs::never`]).
//!
//! - `requires`: goes from each call that is known to be right. If other calls
//!   are not, those that are run a copy of the function without the check
//!   ([`Proofs::right_calls`]).
//! - `ensures`: goes if it is true wherever the function returns.
//! - the `where` of a record, the `invariant`s of a class: the check goes
//!   from each place that makes one that is right, and from the end of each
//!   method that leaves it so.
//! - the `where` of a `type`: as a `requires` of what makes one.
//!
//! The language's own checks go the same way, each by itself: that an index
//! is in its list, and that a number fits its type and is not divided by 0
//! ([`Which::All`]). A list cannot be read outside its memory even if the
//! prover were wrong: the WASM engine checks that too.
//!
//! What is assumed is always something that was checked, or proved, before
//! it in time, so that a mistake cannot prove itself right: a function's
//! `requires` in its own code, a callee's `ensures` after the call. An
//! `invariant` is the exception, as a method may break its object's for a
//! while: if one calls code that could see that, the invariants that may be
//! broken there are assumed nowhere ([`prove`] follows what counted on them
//! once more). One that is only about what never changes is always true.
//!
//! A condition goes only if working it out cannot fail either: `a + b >= 0`
//! stays if `a + b` may overflow, so the program does the same with the
//! prover and without.
//!
//! Only release builds ask. A debug build checks every contract, as do the
//! interpreter and `squire test`: the interpreter tests the prover (`tests`).
//!
//! It reads the checked tree and changes nothing in it.

mod changes;
mod linear;
#[cfg(test)]
mod tests;
mod walk;

use crate::ast::{
    self, At, BinOp, Block, Callee, Contract, Expr, FnDef, Node, Pos, Stmt, StmtKind, Target, UnOp,
    walk as visit, walk_stmt,
};
use crate::check::Checker;
use crate::diag::Diagnostic;
use crate::package::{Source, own_name};
use changes::{Program, is_list};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

/// A place that checks something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Check {
    /// A `requires` or `ensures`, or the `where` of a `type`.
    Contract(*const Contract),
    /// The rules of the record or object made here.
    Made(*const Expr),
    /// The rules of the object one of whose fields gets this value.
    Set(*const Expr),
    /// The rules of the object whose method this is, as it returns.
    Kept(*const FnDef),
    /// That the index of this `list[i]` is in the list.
    Index(*const Expr),
    /// The same of `list[i] = value`, by its value.
    SetIndex(*const Expr),
    /// That this `a + b` does not overflow, nor divide by 0, nor shift by
    /// more bits than there are.
    Math(*const Expr),
    /// The same of `x += value`, by its value.
    SetMath(*const Expr),
}

impl Check {
    /// Whether it is a check in `node`, but for that of a whole method.
    fn is_in(self, node: &Node<'_>) -> bool {
        match (self, node) {
            (Check::Index(e) | Check::Math(e) | Check::Made(e), Node::Expr(node)) => std::ptr::eq(e, *node),
            (Check::Contract(of), Node::Stmt(StmtKind::Contract(contract))) => {
                std::ptr::eq(of, &raw const **contract)
            }
            (
                Check::SetIndex(e) | Check::SetMath(e) | Check::Set(e),
                Node::Stmt(StmtKind::Assign(_, _, value)),
            ) => std::ptr::eq(e, &raw const value.node),
            _ => false,
        }
    }
}

/// Which checks to prove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// What the code says: its contracts, and the rules of its types.
    Contracts,
    /// Those of indexes and numbers too, which takes longer.
    All,
}

/// The checks of a program, and those of them that are not needed.
#[derive(Debug, Default)]
pub struct Proofs {
    proved: HashSet<Check>,
    /// Each check of a contract there is.
    all: Vec<Shown>,
    /// Each of an index or a number: where it is, whether it is an index's,
    /// and whether it is proved.
    built_in: Vec<(Pos, bool, bool)>,
    /// The contracts that are never true somewhere, and where.
    never: Vec<(Pos, String)>,
    /// The calls that are right for all that a function asks, of those whose
    /// others are not.
    right: HashSet<(*const Expr, *const FnDef)>,
    /// The functions looked at: none if there is nothing to prove.
    seen: Option<HashSet<*const FnDef>>,
}

/// A check, to show.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    /// Where it is.
    pub at: Pos,
    /// What it checks: `take requires n > 0`, or `the rules of Span`.
    pub what: String,
    pub outcome: Outcome,
}

/// What came of a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It cannot fail, so compiled code does not have it.
    Proved,
    /// It is checked as the program runs.
    Checked,
    /// A `requires` that so many calls need no check of, out of all: a use
    /// of the function as a value is one more.
    InPart(usize, usize),
    /// A `requires` of what nothing here calls, as in a library on its own:
    /// the program that uses the library decides.
    NotCalled,
}

impl Proofs {
    pub fn proved(&self, check: Check) -> bool {
        self.proved.contains(&check)
    }

    /// Whether `def` was looked at. If not, its calls may be wrong for what
    /// was proved, so it must not run.
    pub fn covers(&self, def: &FnDef) -> bool {
        self.seen
            .as_ref()
            .is_none_or(|seen| seen.contains(&(&raw const *def)))
    }

    /// Whether there was anything to prove.
    pub fn looked(&self) -> bool {
        self.seen.is_some()
    }

    /// Every check, in the order of the code.
    pub fn all(&self) -> &[Shown] {
        &self.all
    }

    /// Where each check of an index (`true`) or a number is, and whether it is
    /// proved.
    pub fn built_in(&self) -> &[(Pos, bool, bool)] {
        &self.built_in
    }

    /// The mistakes found: each contract that is not true whenever the
    /// program comes to a place, in the order of the code.
    pub fn never(&self) -> &[(Pos, String)] {
        &self.never
    }

    /// Those that cannot fail, by the numbers of the notes of the expressions
    /// that [`Check`] says. `fns` are the program's functions, and `blocks` its code.
    pub fn numbers<'a>(&self, fns: impl Iterator<Item = &'a Rc<FnDef>>, blocks: &[&'a Block]) -> Numbers {
        let mut all = Numbers::default();
        let mut see = |node: Node<'_>, seen: ast::Seen<'_>| match node {
            Node::Stmt(StmtKind::Contract(contract))
                if self.proved(Check::Contract(&raw const **contract)) =>
            {
                (all.proved).extend(contract.condition.note.as_ref().map(|note| note.number));
            }
            Node::Expr(e) => {
                for (check, to) in [
                    (Check::Made(e), &mut all.proved),
                    (Check::Set(e), &mut all.fitting),
                    (Check::Index(e), &mut all.indexes),
                    (Check::SetIndex(e), &mut all.set_indexes),
                    (Check::Math(e), &mut all.math),
                    (Check::SetMath(e), &mut all.set_math),
                ] {
                    if self.proved(check) {
                        to.extend(seen.number);
                    }
                }
            }
            Node::Stmt(_) => {}
        };
        fns.for_each(|def| visit(&def.body, true, &mut see));
        blocks.iter().for_each(|block| visit(block, true, &mut see));
        all
    }

    /// The calls that need no check of what the function they call asks, while others
    /// of it do: by the numbers of their notes, and that function's names in `fns`.
    pub fn right_calls(&self, fns: &HashMap<Rc<str>, Rc<FnDef>>, blocks: &[&Block]) -> Vec<(u32, String)> {
        if self.right.is_empty() {
            return Vec::new();
        }
        let mut names: HashMap<*const FnDef, Vec<&Rc<str>>> = HashMap::new();
        for (name, def) in fns {
            names.entry(Rc::as_ptr(def)).or_default().push(name);
        }
        let mut called: HashMap<*const Expr, Vec<*const FnDef>> = HashMap::new();
        for (call, def) in &self.right {
            called.entry(*call).or_default().push(*def);
        }
        let mut all = BTreeSet::new();
        let mut see = |node: Node<'_>, seen: ast::Seen<'_>| {
            let Node::Expr(e) = node else { return };
            let defs = called.get(&(&raw const *e)).into_iter().flatten();
            for name in defs.filter_map(|def| names.get(def)).flatten() {
                all.extend(seen.number.map(|number| (number, name.to_string())));
            }
        };
        fns.values().for_each(|def| visit(&def.body, true, &mut see));
        blocks.iter().for_each(|block| visit(block, true, &mut see));
        all.into_iter().collect()
    }

    fn note(&mut self, check: Check, at: Pos, what: String, outcome: Outcome) {
        if matches!(outcome, Outcome::Proved | Outcome::NotCalled) {
            self.proved.insert(check);
        }
        self.all.push(Shown { at, what, outcome });
    }
}

/// The checks that cannot fail, each by the number of an expression's note.
#[derive(Debug, Default)]
pub struct Numbers {
    /// Of contracts, by their conditions, and of records made.
    pub proved: BTreeSet<u32>,
    /// The values given to a field.
    pub fitting: BTreeSet<u32>,
    pub indexes: BTreeSet<u32>,
    pub set_indexes: BTreeSet<u32>,
    pub math: BTreeSet<u32>,
    pub set_math: BTreeSet<u32>,
}

impl Outcome {
    fn of(right: bool) -> Outcome {
        match right {
            true => Outcome::Proved,
            false => Outcome::Checked,
        }
    }
}

/// A `requires` that a call is to be right for.
type Call = (*const Expr, *const Contract);

/// What walking the program's code found.
#[derive(Debug, Default)]
struct Found {
    checks: HashMap<Check, Seen>,
    /// Each call, for each `requires` of what it calls.
    calls: HashMap<Call, bool>,
    /// Each contract that is sure to be false if the program comes to a
    /// place in some way.
    never: Vec<(Spot, Rc<str>)>,
    /// The invariants that may be broken while an object is seen.
    seen_broken: BTreeSet<Rule>,
    /// Whether it breaks the rules of an object for a while.
    breaks: bool,
    /// The types whose rules it took to be true, if they are not known to be
    /// broken.
    counted_on: HashSet<Rc<str>>,
    /// The functions it gave up on.
    lost: Vec<*const FnDef>,
}

/// Some code to follow by itself: a function, or the statement at a place at
/// the top level.
enum Code<'a> {
    Fn(&'a Rc<str>, &'a Rc<FnDef>),
    Top(usize, &'a Stmt),
}

/// One of the rules of a type: its name, and the place among
/// [`crate::rules::parts`].
type Rule = (Rc<str>, usize);

/// Where a contract is never true.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Spot {
    At(Pos),
    Expr(*const Expr),
}

/// A check that the walk came by.
#[derive(Debug)]
struct Seen {
    /// Whether it was right each time.
    right: bool,
    at: Pos,
    /// What it says, or whose rules it checks.
    of: Rc<str>,
}

impl Found {
    fn add(&mut self, other: Found) {
        for (check, seen) in other.checks {
            let right = seen.right;
            self.checks.entry(check).or_insert(seen).right &= right;
        }
        for (call, right) in other.calls {
            *self.calls.entry(call).or_insert(true) &= right;
        }
        self.never.extend(other.never);
        self.seen_broken.extend(other.seen_broken);
        self.lost.extend(other.lost);
    }
}

/// Find the checks in a program that are not needed: `fns` are its functions
/// (`prelude` those of the prelude) and `blocks` its code, checked by
/// `checker`. `roots` are the functions that something else calls: those that
/// nothing uses are left out, such as what only its tests call.
pub fn prove(
    checker: &Checker,
    fns: &HashMap<Rc<str>, Rc<FnDef>>,
    prelude: &HashSet<*const FnDef>,
    blocks: &[&Block],
    roots: &[Rc<str>],
    which: Which,
) -> Proofs {
    let mut proofs = Proofs::default();
    let rules = checker.types().values().any(|info| info.rules.is_some());
    if which == Which::Contracts && !rules && !fns.values().any(|def| has_contracts(&def.body)) {
        return proofs;
    }
    let every = fns;
    let fns = &used(fns, prelude, blocks, roots);
    proofs.seen = Some(fns.values().map(Rc::as_ptr).collect());
    let program = Program::new(checker, fns, prelude, blocks);
    // In order, so that a program compiles the same each time.
    let mut defs: Vec<(&Rc<str>, &Rc<FnDef>)> = fns.iter().collect();
    defs.sort_by_key(|(name, _)| *name);
    // What the build works out is checked then.
    let runs = |stmt: &Stmt| !stmt.comptime && !matches!(stmt.kind, StmtKind::Test(..));
    let top = blocks.iter().flat_map(|block| &block.stmts).enumerate();
    let fns_first = defs.iter().map(|(name, def)| Code::Fn(name, def));
    let code: Vec<Code<'_>> = fns_first
        .chain(
            top.filter(|(_, stmt)| runs(stmt))
                .map(|(at, stmt)| Code::Top(at, stmt)),
        )
        .collect();
    let mut broken: BTreeSet<Rule> = program.unsteady_rules().collect();
    let follow = |code: &Code<'_>, broken: &BTreeSet<Rule>| match *code {
        Code::Fn(name, def) => walk::function(&program, broken, which, name, def),
        Code::Top(at, stmt) => walk::top(&program, broken, which, at, stmt),
    };
    let mut each: Vec<Found> = code.iter().map(|code| follow(code, &broken)).collect();
    // Whether what each came to may be something else by now.
    let mut old = vec![false; code.len()];
    loop {
        let seen = each.iter().flat_map(|found| &found.seen_broken);
        let new: BTreeSet<Rule> = seen.filter(|rule| !broken.contains(*rule)).cloned().collect();
        for (found, old) in each.iter().zip(&mut old) {
            // Only what counted on one of these can.
            *old |= new.iter().any(|(class, _)| found.counted_on.contains(class));
        }
        broken.extend(new);
        // Those that may find more such rules go first, so that the others are
        // followed once more, and not for each rule.
        let any = each.iter().zip(&old).any(|(found, old)| *old && found.breaks);
        if !old.contains(&true) {
            break;
        }
        for ((code, found), old) in code.iter().zip(&mut each).zip(&mut old) {
            if *old && (found.breaks || !any) {
                let mut now = follow(code, &broken);
                // What is never true was so too with more known, or else the
                // program never comes there.
                now.never.retain(|place| found.never.contains(place));
                *found = now;
                *old = false;
            }
        }
    }
    let mut found = Found::default();
    each.into_iter().for_each(|one| found.add(one));
    let mut lost: HashSet<*const FnDef> = found.lost.iter().copied().collect();
    // A trait's own method is followed for each type that has it: giving up on
    // one of them says nothing of the rest.
    for (_, def) in &defs {
        if !lost.remove(&Rc::as_ptr(def)) {
            continue;
        }
        let whole = Check::Kept(Rc::as_ptr(def));
        found.checks.retain(|check, _| *check != whole);
        visit(&def.body, true, &mut |node, at| {
            found.checks.retain(|check, _| !check.is_in(&node));
            if let Node::Expr(e) = &node {
                found.calls.retain(|(call, _), _| !std::ptr::eq(*call, *e));
            }
            if which == Which::All && !program.is_prelude(def) {
                let checks = checks_of(&node, at.pos).into_iter().flatten();
                proofs
                    .built_in
                    .extend(checks.map(|(at, index)| (at, index, false)));
            }
        });
    }
    // Each call of a function that asks something of its caller has to be
    // right, and nothing may call it in another way.
    let mut calls: HashMap<*const FnDef, Vec<*const Expr>> = HashMap::new();
    let mut unknown: HashSet<*const FnDef> = HashSet::new();
    let mut note =
        |nodes: &[Node<'_>], inside: bool| calls_in(&program, nodes, inside, &mut calls, &mut unknown);
    // Where the mistakes are.
    let mut wrong: HashMap<*const Expr, Pos> = HashMap::new();
    let mut see = |node: &Node<'_>, at: Pos| {
        if let Node::Expr(e) = node
            && found.never.iter().any(|(place, _)| *place == Spot::Expr(*e))
        {
            wrong.insert(*e, at);
        }
    };
    for (_, def) in &defs {
        let mut nodes = Vec::new();
        visit(&def.body, true, &mut |node, at| {
            see(&node, at.pos);
            nodes.push(node);
        });
        note(&nodes, program.is_prelude(def));
    }
    // The prelude is the first. The functions there are above.
    for (i, block) in blocks.iter().enumerate() {
        for stmt in block
            .stmts
            .iter()
            .filter(|stmt| !stmt.comptime && !matches!(stmt.kind, StmtKind::Fn(_)))
        {
            let mut nodes = Vec::new();
            walk_stmt(stmt, true, &mut |node, at| {
                see(&node, at.pos);
                nodes.push(node);
            });
            note(&nodes, i == 0);
        }
    }
    proofs.never = mistakes(&found.never, &wrong);
    // Nothing calls what is left out.
    for def in every.values() {
        for contract in asked(def).filter(|_| !fns.values().any(|kept| Rc::ptr_eq(kept, def))) {
            let title = contract.title.to_string();
            proofs.note(
                Check::Contract(contract),
                contract.condition.pos,
                title,
                Outcome::NotCalled,
            );
        }
    }
    let mut seen: HashSet<*const FnDef> = HashSet::new();
    for (_, def) in &defs {
        let ptr = Rc::as_ptr(def);
        // A trait's method that several types have.
        if !seen.insert(ptr) {
            continue;
        }
        for contract in asked(def) {
            let check = Check::Contract(contract);
            let right = |call: &*const Expr| found.calls.get(&(*call, &raw const *contract)) == Some(&true);
            let unknown = usize::from(unknown.contains(&ptr));
            let calls = calls.get(&ptr).map_or(&[][..], |calls| calls);
            let those = calls.iter().filter(|call| right(call)).count();
            let outcome = match (those, calls.len() + unknown) {
                (_, 0) => Outcome::NotCalled,
                (0, _) => Outcome::Checked,
                (those, all) if those == all => Outcome::Proved,
                (those, all) => Outcome::InPart(those, all),
            };
            proofs.note(check, contract.condition.pos, contract.title.to_string(), outcome);
        }
        // Some calls need none of what is left to check.
        let left = asked(def).filter(|contract| !proofs.proved(Check::Contract(*contract)));
        let left: Vec<*const Contract> = left.map(|contract| &raw const *contract).collect();
        if !left.is_empty() {
            let is_right = |call: &&*const Expr| {
                left.iter()
                    .all(|of| found.calls.get(&(**call, *of)) == Some(&true))
            };
            let those = calls.get(&ptr).into_iter().flatten().filter(is_right);
            proofs.right.extend(those.map(|call| (*call, ptr)));
        }
        visit(&def.body, true, &mut |node, _| match node {
            Node::Stmt(StmtKind::Contract(contract)) if contract.ensures => {
                let check = Check::Contract(&raw const **contract);
                let right = found.checks.get(&check).is_some_and(|seen| seen.right);
                proofs.note(
                    check,
                    contract.condition.pos,
                    contract.title.to_string(),
                    Outcome::of(right),
                );
            }
            _ => {}
        });
    }
    for (check, seen) in found.checks {
        let what = match check {
            Check::Contract(_) => continue,
            Check::Made(_) => format!("the rules of the {} made here", own_name(&seen.of)),
            Check::Set(_) => format!("the invariants of the {} changed here", own_name(&seen.of)),
            Check::Kept(_) => format!("the invariants that {} keeps", own_name(&seen.of)),
            check => {
                if seen.right {
                    proofs.proved.insert(check);
                }
                let index = matches!(check, Check::Index(_) | Check::SetIndex(_));
                if seen.of.is_empty() {
                    proofs.built_in.push((seen.at, index, seen.right));
                }
                continue;
            }
        };
        proofs.note(check, seen.at, what, Outcome::of(seen.right));
    }
    proofs
        .built_in
        .sort_by_key(|(at, index, _)| (at.line, at.col, *index));
    proofs
        .all
        .sort_by(|a, b| (a.at.line, a.at.col, &a.what).cmp(&(b.at.line, b.at.col, &b.what)));
    proofs
}

/// Where `node`, which is `at` some place, checks an index and a number: the
/// place of each, and whether it is an index.
fn checks_of(node: &Node<'_>, at: Pos) -> [Option<(Pos, bool)>; 2] {
    let is_int = |e: &At<Expr>| e.known_ty().is_some_and(|ty| ty.width().is_some());
    let in_list = |list: &At<Expr>, i: &At<Expr>| list.known_ty().is_some_and(is_list) && is_int(i);
    let (index, math) = match node {
        Node::Expr(Expr::Index(list, i)) => (in_list(list, i), false),
        Node::Expr(Expr::Binary(op, a, _)) => (false, op.can_fail() && is_int(a)),
        Node::Expr(Expr::Unary(UnOp::Neg, a)) => (false, is_int(a)),
        Node::Stmt(StmtKind::Assign(target, op, value)) => {
            let index = matches!(target, Target::Index(list, i) if in_list(list, i));
            let math = op.is_some_and(BinOp::can_fail) && is_int(value);
            return [
                index.then_some((value.pos, true)),
                math.then_some((value.pos, false)),
            ];
        }
        _ => (false, false),
    };
    [index.then_some((at, true)), math.then_some((at, false))]
}

/// Where each of `found`, the contracts that are never true somewhere, is
/// in the code (`exprs` has the expressions'), and what to say of it, in the
/// code's order.
fn mistakes(found: &[(Spot, Rc<str>)], exprs: &HashMap<*const Expr, Pos>) -> Vec<(Pos, String)> {
    let mut said = BTreeSet::new();
    for (spot, title) in found {
        let at = match spot {
            Spot::At(at) => Some(*at),
            Spot::Expr(e) => exprs.get(e).copied(),
        };
        if let Some(at) = at {
            let what = match spot {
                Spot::At(_) => "but there is a way through it that never makes that so",
                Spot::Expr(_) => "which is never true here",
            };
            said.insert((at.line, at.col, format!("{title}, {what}")));
        }
    }
    said.into_iter()
        .map(|(line, col, what)| (Pos { line, col }, what))
        .collect()
}

/// Those of `fns` that `blocks` or `roots` may use, by the names in
/// their code. A trait's methods can be called by none, and a method by any
/// type's name, so one goes only if no code has its name.
fn used(
    fns: &HashMap<Rc<str>, Rc<FnDef>>,
    prelude: &HashSet<*const FnDef>,
    blocks: &[&Block],
    roots: &[Rc<str>],
) -> HashMap<Rc<str>, Rc<FnDef>> {
    let stmts = || blocks.iter().flat_map(|block| &block.stmts);
    let named: HashSet<*const FnDef> = stmts()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Fn(def) => Some(Rc::as_ptr(def)),
            _ => None,
        })
        .collect();
    let mut names: HashSet<Rc<str>> = roots.iter().cloned().collect();
    // What the language itself calls.
    names.extend(["drop", "new", crate::check::EQ, crate::rules::KEEPER].map(Rc::from));
    for stmt in stmts() {
        if !matches!(stmt.kind, StmtKind::Fn(_) | StmtKind::Test(..)) {
            walk_stmt(stmt, true, &mut |node, _| note_used(&node, &mut names));
        }
    }
    let mut left: Vec<(&Rc<str>, &Rc<FnDef>)> = fns.iter().collect();
    let mut out = HashMap::new();
    loop {
        let (now, rest): (Vec<_>, Vec<_>) = left.into_iter().partition(|(name, def)| {
            let ptr = Rc::as_ptr(def);
            let method = name.rsplit_once('.').map(|(_, method)| method);
            prelude.contains(&ptr)
                || !named.contains(&ptr)
                || names.contains(*name)
                || method.is_some_and(|method| names.contains(method))
        });
        if now.is_empty() {
            return out;
        }
        for (name, def) in now {
            visit(&def.body, true, &mut |node, _| note_used(&node, &mut names));
            out.insert(name.clone(), def.clone());
        }
        left = rest;
    }
}

/// Note the names of the functions that `node` may use.
fn note_used(node: &Node<'_>, names: &mut HashSet<Rc<str>>) {
    match node {
        Node::Expr(Expr::Var(name)) => drop(names.insert(name.clone())),
        Node::Expr(Expr::Call(_, _, made)) => names.extend(made.clone()),
        Node::Expr(Expr::Method(_, name, _, callee)) => {
            names.insert(name.clone());
            if let Callee::Method(name) | Callee::Static(name) | Callee::Trait(name) = callee {
                names.insert(name.clone());
            }
        }
        _ => {}
    }
}

/// The functions with contracts in the files of tests of `source`, whose code
/// is `program`. Proving it without its tests leaves them out, and nothing but
/// the tests may call them.
fn in_tests(source: &Source, program: &Block) -> Vec<Rc<str>> {
    let functions = program.stmts.iter().filter_map(|stmt| match &stmt.kind {
        StmtKind::Fn(def) if source.is_in_tests(stmt.pos.line) => Some(def),
        _ => None,
    });
    functions
        .filter(|def| has_contracts(&def.body))
        .filter_map(|def| def.name.clone())
        .collect()
}

/// An error for each contract in the last of `blocks`, the code of `source`,
/// that is never true somewhere. `roots` are as for [`prove`]. With its tests,
/// the code is only proved if their files have contracts, as that takes long
/// and it is proved without them too.
pub(crate) fn errors(
    source: &Source,
    checker: &Checker,
    blocks: &[Block],
    mut roots: Vec<Rc<str>>,
) -> Vec<Diagnostic> {
    if source.is_for_tests() {
        let more = in_tests(source, blocks.last().expect("the code"));
        if more.is_empty() {
            return Vec::new();
        }
        roots.extend(more);
    }
    crate::diag::mistakes(&crate::compile::proofs(checker, blocks, &roots, Which::Contracts))
}

fn has_contracts(block: &Block) -> bool {
    let mut found = false;
    visit(block, true, &mut |node, _| {
        found |= matches!(node, Node::Stmt(StmtKind::Contract(_)));
    });
    found
}

/// What `def` asks of its caller: its `requires`, or, of a function that
/// makes a Port of a U16, the rule of Port.
fn asked(def: &FnDef) -> impl Iterator<Item = &Contract> {
    let keeper = def.method_name() == crate::rules::KEEPER;
    before_code(def).iter().filter_map(move |stmt| match &stmt.kind {
        StmtKind::Contract(contract) if !contract.ensures && !keeper => Some(&**contract),
        _ => None,
    })
}

/// The statements of `def` that run before its own code: its `requires`, and
/// what they need.
fn before_code(def: &FnDef) -> &[Stmt] {
    let asks = |stmt: &Stmt| matches!(&stmt.kind, StmtKind::Contract(contract) if !contract.ensures);
    let plain = |stmt: &Stmt| asks(stmt) || matches!(stmt.kind, StmtKind::Let(..));
    let stmts = &def.body.stmts;
    let start = stmts.iter().take_while(|stmt| plain(stmt)).count();
    let end = stmts[..start].iter().rposition(asks).map_or(0, |last| last + 1);
    &stmts[..end]
}

/// Add the calls in `nodes`, and the functions they use in any other way.
/// `inside` the prelude, a name is only for a function of its own.
fn calls_in(
    program: &Program<'_>,
    nodes: &[Node<'_>],
    inside: bool,
    calls: &mut HashMap<*const FnDef, Vec<*const Expr>>,
    unknown: &mut HashSet<*const FnDef>,
) {
    let mut callees: HashSet<*const Expr> = HashSet::new();
    let mut values: Vec<(*const Expr, *const FnDef)> = Vec::new();
    let mut call = |e: &Expr, name: &str| {
        if let Some(def) = program.function(name, inside) {
            calls.entry(Rc::as_ptr(def)).or_default().push(e);
        }
    };
    for node in nodes {
        let Node::Expr(e) = node else { continue };
        match e {
            Expr::Call(callee, _, made) => match (made, &callee.node) {
                (Some(name), _) => call(e, name),
                (None, Expr::Var(name)) => {
                    callees.insert(&raw const callee.node);
                    call(e, name);
                }
                _ => {}
            },
            Expr::Method(_, _, _, Callee::Method(name) | Callee::Static(name)) => call(e, name),
            Expr::Var(name) => {
                if let Some(def) = program.function(name, inside) {
                    values.push((*e, Rc::as_ptr(def)));
                }
            }
            _ => {}
        }
    }
    let used = values.into_iter().filter(|(at, _)| !callees.contains(at));
    unknown.extend(used.map(|(_, def)| def));
}
