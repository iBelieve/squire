//! A small prover: it finds the contracts that cannot fail, so that
//! compiled code does not check them.
//!
//! A `requires`, `ensures`, `where` or `invariant` is checked as the
//! program runs. Many are plainly true: `at` is at least 0 as it started
//! there and only grew, or the caller has just asked whether `n <
//! xs.len()`. The prover follows each function's code (`walk`), noting
//! what is known at each place about the whole numbers in it (what the
//! `if`s around it say, what the contracts of what it calls promise, how
//! long a list is), and asks its arithmetic (`linear`) whether the
//! condition follows. Nobody writes a proof, and one it cannot find is no
//! error: that check stays, as before.
//!
//! - `requires`: goes if every call in the program is known to be right.
//! - `ensures`: goes if it is true wherever the function returns.
//! - the `where` of a record, the `invariant`s of a class: the check goes
//!   from each place that makes one that is right, and from the end of each
//!   method that leaves it so.
//! - the `where` of a `type`: as a `requires` of what makes one.
//!
//! What is assumed is always something that was checked, or proved, before
//! it in time, so that a mistake cannot prove itself right: a function's
//! `requires` in its own code, a callee's `ensures` after the call. An
//! `invariant` is the exception, as a method may break its object's for a
//! while: if one calls code that could see that, the class's invariants are
//! assumed nowhere ([`prove`] starts again without).
//!
//! A condition goes only if working it out cannot fail either: `a + b >= 0`
//! stays if `a + b` may overflow, so the program does the same with the
//! prover and without.
//!
//! Only the compiler asks. The interpreter checks every contract always: it
//! is what runs tests, and so tests the prover too (`tests`).
//!
//! It reads the checked tree and changes nothing in it.

mod changes;
mod linear;
#[cfg(test)]
mod tests;
mod walk;

use crate::ast::{Block, Contract, Expr, FnDef, Node, Pos, Stmt, StmtKind, walk as visit};
use crate::check::{Checker, Recorded};
use crate::package::own_name;
use crate::types::Ty;
use changes::Program;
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
}

/// The checks of a program, and those of them that are not needed.
#[derive(Debug, Default)]
pub struct Proofs {
    proved: HashSet<Check>,
    /// Each check there is.
    all: Vec<Shown>,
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
    /// A `requires` of what nothing here calls, as in a library on its own:
    /// the program that uses the library decides.
    NotCalled,
}

impl Proofs {
    pub fn proved(&self, check: Check) -> bool {
        self.proved.contains(&check)
    }

    /// Every check, in the order of the code.
    pub fn all(&self) -> &[Shown] {
        &self.all
    }

    fn note(&mut self, check: Check, at: Pos, what: String, outcome: Outcome) {
        if outcome != Outcome::Checked {
            self.proved.insert(check);
        }
        self.all.push(Shown { at, what, outcome });
    }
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
    /// Classes whose objects are seen while an invariant may be broken.
    seen_broken: BTreeSet<Rc<str>>,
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
        self.seen_broken.extend(other.seen_broken);
    }
}

/// Find the checks in a program that are not needed: `fns` are its functions
/// (`prelude` those of the prelude) and `blocks` its code, checked by `checker`, and `tests` those of its
/// tests that run too.
pub fn prove(
    checker: &Checker,
    rec: &Recorded,
    fns: &HashMap<Rc<str>, Rc<FnDef>>,
    prelude: &HashSet<*const FnDef>,
    blocks: &[&Block],
    tests: &[&Stmt],
) -> Proofs {
    let mut proofs = Proofs::default();
    let rules = checker.types().values().any(|info| info.rules.is_some());
    if !rules && !fns.values().any(|def| has_contracts(&def.body)) {
        return proofs;
    }
    let program = Program::new(checker, rec, fns, prelude, blocks, !tests.is_empty());
    // In order, so that a program compiles the same each time.
    let mut defs: Vec<(&Rc<str>, &Rc<FnDef>)> = fns.iter().collect();
    defs.sort_by_key(|(name, _)| *name);
    // Nothing says where a `drop` runs.
    let mut broken = program.any_time.uses.clone();
    broken.extend(program.unsteady.iter().cloned());
    let found = loop {
        let mut found = Found::default();
        for (name, def) in &defs {
            found.add(walk::function(&program, &broken, name, def));
        }
        for (at, stmt) in blocks.iter().flat_map(|block| &block.stmts).enumerate() {
            if !matches!(stmt.kind, StmtKind::Test(..)) {
                found.add(walk::top(&program, &broken, at, stmt));
            }
        }
        for test in tests {
            found.add(walk::top(&program, &broken, usize::MAX, test));
        }
        if found.seen_broken.is_subset(&broken) {
            break found;
        }
        broken.extend(found.seen_broken);
    };
    // Each call of a function that asks something of its caller has to be
    // right, and nothing may call it in another way.
    let mut calls: HashMap<*const FnDef, Vec<*const Expr>> = HashMap::new();
    let mut unknown: HashSet<*const FnDef> = HashSet::new();
    let mut note = |block: &Block, inside: bool| calls_in(&program, block, inside, &mut calls, &mut unknown);
    for (_, def) in &defs {
        note(&def.body, program.is_prelude(def));
    }
    // The prelude is the first.
    blocks
        .iter()
        .enumerate()
        .for_each(|(i, block)| note(block, i == 0));
    for test in tests {
        if let StmtKind::Test(_, body) = &test.kind {
            crate::ast::walk_expr(body, true, &mut |node, _| {
                if let Node::Expr(Expr::Block(block)) = node {
                    note(block, false);
                }
            });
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
            let outcome = match calls.get(&ptr) {
                _ if unknown.contains(&ptr) => Outcome::Checked,
                Some(calls) => Outcome::of(calls.iter().all(right)),
                None => Outcome::NotCalled,
            };
            proofs.note(check, contract.condition.pos, contract.title.to_string(), outcome);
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
        };
        proofs.note(check, seen.at, what, Outcome::of(seen.right));
    }
    proofs
        .all
        .sort_by(|a, b| (a.at.line, a.at.col, &a.what).cmp(&(b.at.line, b.at.col, &b.what)));
    proofs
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

/// Add the calls in `block`, and the functions it uses in any other way.
/// `inside` the prelude, a name is only for a function of its own.
fn calls_in(
    program: &Program<'_>,
    block: &Block,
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
    visit(block, true, &mut |node, _| {
        let Node::Expr(e) = node else { return };
        match e {
            Expr::Call(callee, _, made) => match (&*made.borrow(), &callee.node) {
                (Some(name), _) => call(e, name),
                (None, Expr::Var(name)) => {
                    callees.insert(&raw const callee.node);
                    call(e, name);
                }
                _ => {}
            },
            Expr::Method(_, _, _, callee) => match &*callee.borrow() {
                crate::ast::Callee::Method(name) | crate::ast::Callee::Static(name) => call(e, name),
                _ => {}
            },
            Expr::Var(name) => {
                if let Some(def) = program.function(name, inside) {
                    values.push((e, Rc::as_ptr(def)));
                }
            }
            _ => {}
        }
    });
    let used = values.into_iter().filter(|(at, _)| !callees.contains(at));
    unknown.extend(used.map(|(_, def)| def));
}

/// Whether `ty` is not the same in each copy of a generic function.
fn generic(ty: &Ty) -> bool {
    match ty {
        Ty::Param(_) | Ty::Var(_) => true,
        Ty::List(item) | Ty::Iter(item, _) => generic(item),
        Ty::Tuple(parts) | Ty::Named(_, parts) => parts.iter().any(generic),
        Ty::Fn(params, ret, _) => generic(ret) || params.iter().any(generic),
        _ => false,
    }
}
