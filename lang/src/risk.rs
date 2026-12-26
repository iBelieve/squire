//! Which ways the tests make code go, and how risky that leaves each
//! function: its CRAP score (Change Risk Anti-Patterns).
//!
//! ```text
//! score = complexity² × (1 − coverage)³ + branches
//! ```
//!
//! A function's complexity is 1, and 1 more for each `if`, `while`, `for`,
//! `if let` and `let ... else`, each arm of a `match` and each guard, and
//! each `&&`, `||` and `?`. Its coverage is how many of the ways these can
//! go some test took: an `if` can go two, and so can a loop (a round of it,
//! and its end), an `&&` (its right side asked, or not needed) and a `?`
//! (on, or out). One with no such choice is covered if a test calls it.
//! Functions inside a function count as its code. A `while true` is no
//! choice, and what a `requires` or an `ensures` asks is none either: no test
//! takes the way where one is false.
//!
//! Its branches are its complexity, but with each `match` as 1, whatever
//! its arms. (CRAP proper adds the complexity there too.) A match on an enum
//! names each of its cases, so a flat one over a large enum can have 40 arms
//! and be as simple as code gets: nothing would be better for splitting it.
//! Each arm still needs a test, as it counts in the complexity.
//!
//! So code that is both complex and untested scores high. A score of
//! [`LIMIT`] or more is an error of `squire test` (`risky-code`): with no
//! tests, that is a complexity of 5, and with every way tested, 30 branches.
//!
//! The interpreter notes each way it goes ([`Taken`]).

use crate::ast::{Block, Expr, FnDef, Form, Node, StmtKind, walk, walk_expr};
use crate::front::wire::Went;
use crate::lexer::Pos;
use std::collections::HashSet;

/// The lowest score that is an error.
pub const LIMIT: f64 = 30.0;

/// The ways a choice with two can go: into what it guards, or past it.
pub const IN: i64 = 0;
pub const PAST: i64 = 1;

/// The ways that a match goes for arm `i`: into it, and past it because
/// its guard says no.
pub const fn arm(i: usize) -> i64 {
    2 * i as i64 + IN
}
pub const fn guard_fails(i: usize) -> i64 {
    2 * i as i64 + PAST
}

/// The ways of a `let ... else`, by the note of its value, which can be a
/// match or an `&&` with its own.
pub const FITS: i64 = -2;
pub const FITS_NOT: i64 = -1;

/// The ways that code went: each by the number of the note of the expression
/// that chose, and which way it was; and the functions that were called, each
/// by its name and its line.
pub struct Taken {
    ways: HashSet<(u32, i64)>,
    called: HashSet<(String, u32)>,
}

impl Taken {
    pub fn of(went: Went) -> Taken {
        Taken {
            ways: went.ways.into_iter().collect(),
            called: went.called.into_iter().collect(),
        }
    }

    /// Whether `def` was called.
    pub fn called(&self, def: &FnDef) -> bool {
        let name = def.name.as_deref().unwrap_or_default();
        self.called.contains(&(name.into(), def.pos.line))
    }
}

fn address<T>(node: &T) -> usize {
    std::ptr::from_ref(node).addr()
}

/// How risky a function is.
#[derive(Debug, Clone, PartialEq)]
pub struct Risk {
    /// As its file calls it: `Todos.add`.
    pub name: String,
    pub pos: Pos,
    pub complexity: usize,
    /// The complexity, but with each `match` as 1.
    pub branches: usize,
    /// How many ways its code can go, and how many of them tests took.
    pub ways: usize,
    pub taken: usize,
    /// The ways no test took, in order: the line, and what did not happen.
    pub missed: Vec<(u32, &'static str)>,
}

impl Risk {
    /// The function `def`, called `name`, when code went the ways `taken`.
    pub fn of(def: &FnDef, name: &str, taken: &Taken) -> Risk {
        let mut choices = Vec::new();
        choices_in(&def.body, &mut choices);
        let mut risk = Risk {
            name: name.into(),
            pos: def.pos,
            complexity: 1,
            branches: 1,
            ways: 0,
            taken: 0,
            missed: Vec::new(),
        };
        for choice in &choices {
            risk.complexity += 1;
            risk.branches += usize::from(choice.branches);
            for &(way, missed) in &choice.ways {
                risk.ways += 1;
                match taken.ways.contains(&(choice.number, way)) {
                    true => risk.taken += 1,
                    false => risk.missed.push((choice.line, missed)),
                }
            }
        }
        if choices.is_empty() {
            risk.ways = 1;
            risk.taken = usize::from(taken.called(def));
            if risk.taken == 0 {
                risk.missed.push((def.pos.line, "a call"));
            }
        }
        risk.missed.sort_by_key(|(line, _)| *line);
        risk
    }

    /// The part of its ways that tests took, from 0 to 1.
    pub fn coverage(&self) -> f64 {
        self.taken as f64 / self.ways as f64
    }

    pub fn score(&self) -> f64 {
        (self.complexity as f64).powi(2) * (1.0 - self.coverage()).powi(3) + self.branches as f64
    }

    /// Its complexity, as text.
    pub fn complexity_text(&self) -> String {
        match self.branches == self.complexity {
            true => self.complexity.to_string(),
            false => format!("{} ({} with each match as 1)", self.complexity, self.branches),
        }
    }

    /// The error it is, if it [is over](Risk::is_over) the limit.
    pub fn message(&self) -> String {
        /// How many of the ways no test took to name.
        const NAMED: usize = 6;
        let fix = match self.missed.is_empty() {
            true => "split it into smaller functions".to_string(),
            false => {
                let named: Vec<String> = self
                    .missed
                    .iter()
                    .take(NAMED)
                    .map(|(line, what)| format!("{what} on line {line}"))
                    .collect();
                let more = match self.missed.len().saturating_sub(NAMED) {
                    0 => String::new(),
                    n => format!(" and {n} more"),
                };
                format!(
                    "test more of it, or split it into smaller functions. No test has {}{more}",
                    named.join(", ")
                )
            }
        };
        format!(
            "{} has a CRAP score of {:.1}, and it must be below {LIMIT}: its complexity is {}, and tests take {} of the {} ways it can go: {fix}",
            self.name,
            self.score(),
            self.complexity_text(),
            self.taken,
            self.ways
        )
    }

    pub fn is_over(&self) -> bool {
        self.score() >= LIMIT
    }
}

/// A place where code can go more than one way.
struct Choice {
    number: u32,
    line: u32,
    /// Whether it is one of the function's branches: not a match's arm
    /// after its first.
    branches: bool,
    /// Each way, and what is missing if it was not taken.
    ways: Vec<(i64, &'static str)>,
}

/// The choices in `block`, and in the functions inside it.
fn choices_in(block: &Block, out: &mut Vec<Choice>) {
    let mut in_contracts = HashSet::new();
    walk(block, true, &mut |node, at| {
        let mut add = |number: Option<u32>, line: u32, branches: bool, ways: &[(i64, &'static str)]| {
            out.push(Choice {
                number: number.expect("it was checked"),
                line,
                branches,
                ways: ways.to_vec(),
            });
        };
        let expr = match node {
            Node::Expr(expr) if in_contracts.contains(&address(expr)) => return,
            Node::Expr(expr) => expr,
            Node::Stmt(StmtKind::Contract(contract)) => {
                return walk_expr(&contract.condition, true, &mut |node, _| {
                    if let Node::Expr(expr) = node {
                        in_contracts.insert(address(expr));
                    }
                });
            }
            Node::Stmt(StmtKind::LetElse(_, value, _)) => {
                let ways = [(FITS, "a value that fits"), (FITS_NOT, "the else")];
                let number = value.note.as_ref().map(|note| note.number);
                return add(number, at.pos.line, true, &ways);
            }
            Node::Stmt(_) => return,
        };
        let (into, past) = match expr {
            Expr::If(..) => ("the if being true", "the if being false"),
            Expr::While(cond, _) if matches!(cond.node, Expr::Bool(_)) => return,
            Expr::While(..) | Expr::WhileLet(..) | Expr::For(..) => ("a round", "the loop's end"),
            Expr::And(..) => ("the && being true on its left", "the && being false on its left"),
            Expr::Or(..) => ("the || being false on its left", "the || being true on its left"),
            Expr::Try(..) => ("the ? going on", "the ? returning"),
            Expr::Timed(..) => ("a within that has the time", "a within whose time is up"),
            Expr::Match(_, _, Form::IfLet | Form::IfLetElse) => {
                let ways = [
                    (arm(0), "a value that fits"),
                    (arm(1), "a value that does not fit"),
                ];
                return add(at.number, at.pos.line, true, &ways);
            }
            Expr::Match(_, arms, Form::Match) => {
                for (i, a) in arms.iter().enumerate() {
                    add(at.number, a.pos.line, i == 0, &[(arm(i), "the arm")]);
                    if let Some(guard) = &a.guard {
                        let ways = [(guard_fails(i), "the arm's guard being false")];
                        add(at.number, guard.pos.line, true, &ways);
                    }
                }
                return;
            }
            // `is` is no choice, as `==` is none: what asks it is one.
            _ => return,
        };
        add(at.number, at.pos.line, true, &[(IN, into), (PAST, past)]);
    });
}
