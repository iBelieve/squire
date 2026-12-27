//! What the prover knows at each place in a function's code.
//!
//! [`Walk`] follows the code as it would run, with values that stand for any
//! the program could have there ([`Val`]): an Int is a sum of unknowns, a
//! record its fields, an object only which one it is. A [`State`] is what is
//! known at one place: facts about the unknowns, what each variable is, and
//! what the fields of objects are now. After an
//! `if`, both ways it can go are joined into one, whose values are new
//! unknowns, with a fact that says what they are either way.
//!
//! A list is a value, as its names never see each other change it: code that
//! changes one puts another in its place ([`Place`]). But what is only lent
//! does see it ([`Lent`]): a parameter's list is the caller's own, and may
//! be a global's too. What is known of it is gone once a list of its type
//! changes, wherever that is ([`Lists`]).
//!
//! A loop's code is followed as one of its rounds, any of them: what it can
//! change is unknown as the round starts, but for what is found to be true
//! at the start of every one ([`Walk::rounds`]).
//!
//! A call of a small function is followed into its code. Any other changes
//! what it can ([`super::changes`]) and gives what its type and its
//! `ensures` say.

use super::changes::{Changes, Doing, Lists, Program, Touched, is_counted, is_list, lends};
use super::linear::{Fact, Facts, HARD_WORK, HashMap, HashSet, Sum, Unknown, Unknowns, WORK, divisor};
use super::{Check, Found, Rule, Seen, Spot, Which, before_code};
use crate::ast::{
    Args, At, BinOp, Block, Callee, CaseName, Contract, Expr, FieldsPattern, FnDef, Maker, Node, Param,
    Pattern, Piece, Pos, Stmt, StmtKind, Target, UnOp, loop_head, walk as visit, walk_expr, walk_stmt,
    yields,
};
use crate::builtins::{self, Does};
use crate::check::{Body, Kind, TypeInfo, is_self, map_types, replace_params};
use crate::types::{Eff, Ty, Width};
use crate::value::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// The cases of an Option (see [`Ty::good_and_bad`]).
const NONE: usize = 0;
const SOME: usize = 1;

/// Whether `==` and `hash` of keys of the type `ty` are not the program's.
fn is_plain(ty: &Ty) -> bool {
    matches!(ty, Ty::Int | Ty::Sized(_) | Ty::Char | Ty::Str | Ty::Bool)
}

/// The type of the items of a `ty`, a list or Bytes or a range.
/// The numbers that `sum`, an unknown, is known to be one of, if there are
/// few.
fn one_of(s: &State, sum: &Sum) -> Vec<i128> {
    let number = |side: &Rc<Fact>| match &**side {
        Fact::Zero(zero) => sum
            .minus(zero)
            .and_then(|n| n.known())
            .or(zero.plus(1, sum)?.known()),
        _ => None,
    };
    let each = s.facts.iter().filter_map(|fact| match &**fact {
        Fact::Any(sides) if sides.len() <= 4 => sides.iter().map(number).collect::<Option<Vec<_>>>(),
        _ => None,
    });
    each.take(1).flatten().collect()
}

fn item_of(ty: &Ty) -> Ty {
    match ty {
        Ty::List(item) => (**item).clone(),
        Ty::Bytes => Ty::Sized(Width::U8),
        _ => Ty::Int,
    }
}

/// The most bytes or items one thing can have: a WebAssembly array has fewer
/// than 2^32.
const LONGEST: i128 = (1 << 32) - 1;

/// The largest number there is, of any type.
const LARGEST: i128 = u64::MAX as i128;

/// How much of a function's code the prover follows, by how many expressions
/// it meets: past that it gives up on the function.
const FUEL: usize = 150_000;
/// How many proofs it tries for one function.
const TRIES: usize = 6_000;
/// The same of those that only indexes and numbers ask for.
const MORE_TRIES: usize = 3_000;
/// How far it looks into the cases of two values that may be either.
const NESTED: usize = 2;
/// The biggest function a call is followed into, by its expressions.
const SMALL: usize = 60;
/// How far into calls it follows.
const DEEP: usize = 4;
/// How many ways out of a function are looked at one by one.
const EXITS: usize = 16;

/// A value, as far as it is known.
#[derive(Debug, Clone, PartialEq)]
enum Val {
    /// Of an integer, a Char or a byte.
    Int(Sum),
    /// Of a Bool: true if this is.
    Bool(Rc<Fact>),
    /// One of an enum's: which case (by its place), and what each case it
    /// can be holds. A case that is not here holds the unknown.
    Case(Sum, Rc<BTreeMap<usize, Vec<Val>>>, Ty),
    /// A record, by its fields.
    Record(Rc<BTreeMap<Rc<str>, Val>>, Ty),
    Tuple(Rc<Vec<Val>>),
    Range(Sum, Sum),
    /// Anything else: only which one it is.
    Thing(u32, Ty),
    Nil,
}

/// Something about a thing that never changes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Part {
    Field(Rc<str>),
    /// Which case it is, and what it holds if it is this one.
    Case,
    Holds(usize),
    Item(usize),
    /// The item at a place in a list.
    At(Sum),
    /// How many items a list, Bytes, a Map or a Set has.
    Len,
    ByteLen,
    CharLen,
    /// Itself, as a number.
    Number,
    /// The Range that all the Ints an Iter gives are in.
    Within,
}

/// Where code changes a list.
enum Place {
    /// A variable, and whether the function made its list
    /// ([`Program::is_fresh`]).
    Var(Rc<str>, bool),
    /// The field of an object.
    Field(Val, Rc<str>),
    /// The field of a record, or part of a tuple, that is in a place.
    Part(Box<Place>, Val, Rc<str>),
    /// An item of a list that is.
    Item(Box<Place>, Val),
    /// None that anything else sees.
    Nowhere,
}

#[derive(Debug, Clone)]
struct Var {
    val: Val,
    ty: Ty,
    lent: Lent,
}

/// Whether a list that a variable is for can change where it came from, and
/// the variable's with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lent {
    /// It is the variable's own: what else has it copies it to change it.
    No,
    /// By the caller: no list that this function made is it.
    Param,
    /// By any place: an item that a loop is at, what a `match` is of, or
    /// what was worked out before something else in an expression.
    Here,
}

impl Var {
    fn new(val: Val, ty: Ty) -> Var {
        Var {
            val,
            ty,
            lent: Lent::No,
        }
    }
}

/// What the result of a call was, and when the call is sure not to fail: if
/// this is true, it was made before.
#[derive(Debug, Clone, PartialEq)]
struct Called {
    val: Val,
    ran: Fact,
}

/// What is known at one place.
#[derive(Debug, Clone, Default)]
struct State {
    facts: Facts,
    vars: HashMap<Rc<str>, Var>,
    /// The `var` fields of objects: by object and name, with the class.
    fields: HashMap<(u32, Rc<str>), (Rc<str>, Val)>,
    globals: HashMap<Rc<str>, Val>,
    /// The calls of functions that change nothing, by what was called with
    /// what.
    calls: HashMap<String, Called>,
    /// The things whose rules are in `facts`: an object's, for its fields as
    /// they are now.
    ruled: HashSet<u32>,
    /// Those of which only the rules are that last.
    lasting: HashSet<u32>,
    /// The objects that a method is changing, whose invariants may not be
    /// true now, with their classes.
    broken: Vec<(Rc<str>, Val)>,
    /// Which changes were made: two states with the same one have the same
    /// fields.
    epoch: u32,
    /// Whether no code runs here: it returned, say.
    dead: bool,
    /// Whether this is where a loop has no more items.
    at_end: bool,
}

impl State {
    fn assume(&mut self, fact: Fact) {
        self.dead |= !self.facts.add(&fact);
    }

    /// Assume it if it can be told.
    fn learn(&mut self, fact: Option<Fact>) {
        self.assume(fact.unwrap_or(Fact::True));
    }
}

/// The loop being followed: the states at each `break`, and at each place
/// its next round starts.
#[derive(Default)]
struct Ends {
    breaks: Vec<State>,
    nexts: Vec<State>,
}

/// What a loop's rounds go through.
#[derive(Clone)]
enum Over<'e> {
    /// As long as this is true.
    While(&'e At<Expr>),
    WhileLet(&'e Pattern, &'e At<Expr>),
    /// Numbers from the first to before the second.
    Numbers(&'e Rc<str>, Sum, Sum),
    /// So many items, of this type.
    Items(&'e Rc<str>, Sum, Ty),
    /// Some number of items, which this gives: Ints from the first number to
    /// before the second, if there are two.
    Unknown(&'e Rc<str>, Ty, &'e At<Expr>, Option<(Sum, Sum)>),
}

/// A loop.
struct Around<'e> {
    over: &'e Over<'e>,
    body: &'e Rc<Block>,
    /// How many rounds there were before the one it is followed in.
    count: Sum,
}

/// That each round of a loop adds `by` to the number `now`, which was `old`
/// before it.
#[derive(Clone)]
struct Grows {
    old: Sum,
    now: Unknown,
    by: Sum,
}

impl Grows {
    /// What it is after `count` rounds.
    fn after(&self, walk: &mut Walk<'_, '_>, count: &Sum) -> Option<Fact> {
        let more = walk.product(&self.by, count)?;
        Fact::same(&Sum::unknown(self.now), &self.old.plus(1, &more)?)
    }
}

/// Whether the code of `stmts` has the name `name` in it.
fn names(stmts: &[Stmt], name: &str) -> bool {
    let mut found = false;
    for stmt in stmts {
        walk_stmt(stmt, true, &mut |node, _| {
            found |= matches!(node, Node::Expr(Expr::Var(known)) if **known == *name);
        });
    }
    found
}

/// Who lends a function its parameter `param`.
fn lent(param: &Param) -> Lent {
    match param.own {
        true => Lent::No,
        false => Lent::Param,
    }
}

/// A function whose calls may be followed.
#[derive(Clone, Copy)]
struct Small {
    /// Whether there is little of it, that runs once.
    small: bool,
    /// Whether a resource may end in it: then it is not followed in code
    /// where none does.
    ends: bool,
    /// Or may, if it gets one for a type parameter.
    asks: bool,
}

struct GaveUp;
type Go<T> = Result<T, GaveUp>;

pub struct Walk<'p, 'a> {
    program: &'p Program<'a>,
    /// The classes whose invariants cannot be assumed.
    unreliable: &'p BTreeSet<Rule>,
    /// Whether this is code of the prelude.
    inside: bool,
    /// The first statement at the top level that this can run in.
    during: usize,
    unknowns: Unknowns,
    /// The type of each thing.
    things: Vec<Ty>,
    epochs: u32,
    parts: HashMap<(u32, Part), Val>,
    /// The thing that each number is a part of.
    part_of: HashMap<Unknown, u32>,
    strings: HashMap<Rc<str>, u32>,
    equal: HashMap<(u32, u32), Unknown>,
    /// Whether a Map or Set has a key, by the two.
    has: HashMap<(u32, String), Fact>,
    /// Top-level `let`s, each always the same.
    lets: HashMap<Rc<str>, Val>,
    found: Found,
    /// Where the statement being followed is.
    at: Pos,
    /// Whether the last condition asked about is sure to be false.
    never: bool,
    /// What the last contract asked about says.
    asked: Rc<str>,
    /// Whether what is found counts. It does not in a round of a loop that
    /// is only to see what it changes, nor in a call that is followed.
    counts: bool,
    /// In such a round.
    trial: bool,
    /// While working out a condition to prove: whether that could fail.
    fails: Option<bool>,
    loops: Vec<Ends>,
    /// For each [`Expr::IfAll`] whose conditions are being followed: the
    /// states where one is false.
    elses: Vec<Vec<State>>,
    /// Where the function being followed returns, and with what.
    exits: Vec<(State, Val)>,
    /// The functions whose calls are being followed.
    into: Vec<Rc<str>>,
    /// Variables that functions made in this one change.
    shared: HashSet<Rc<str>>,
    /// What the function being followed gives.
    ret: Ty,
    /// Every variable of the function that is assigned again.
    assigned: HashSet<Rc<str>>,
    /// What is known of the functions called.
    small: HashMap<*const FnDef, Small>,
    /// Whether a resource may end anywhere in the code being followed.
    ends: bool,
    products: HashMap<(Unknown, Unknown), Unknown>,
    quotients: HashMap<(Sum, Sum), (Sum, Sum)>,
    fuel: usize,
    tries: usize,
    /// Which checks to prove, and how many more proofs it tries of those of
    /// indexes and numbers.
    which: Which,
    more_tries: usize,
    /// Whether working out an expression changes nothing.
    quiet: HashMap<*const Expr, bool>,
    /// How many values were kept while others were worked out.
    held: usize,
    /// How far into the cases of two values it is.
    nested: usize,
    /// How hard to look for the next proof.
    work: usize,
    /// The objects whose rules are being worked out, so that nothing can count
    /// on them yet.
    checking: Vec<u32>,
    /// Whether the code has a contract to prove. If not, nothing keeps
    /// others from calling it with an object whose invariants are broken for
    /// now, so it cannot count on them.
    of_contracts: bool,
}

/// Follow the function `name`.
pub fn function(
    program: &Program<'_>,
    unreliable: &BTreeSet<Rule>,
    which: Which,
    name: &Rc<str>,
    def: &Rc<FnDef>,
) -> Found {
    let mut walk = Walk::new(program, unreliable, which, program.first_run(name));
    walk.of_contracts = program.counts_on(def);
    if which == Which::Contracts && !walk.of_contracts {
        return Found::default();
    }
    let ty = program.checker.globals().get(name).map(|g| g.scheme.ty.clone());
    walk.inside = program.is_prelude(def);
    walk.ends = program.ends_in(def, ty.as_ref(), true);
    let start = walk.start();
    let done = walk.whole_function(def, ty.as_ref(), start);
    let gave_up = done.is_err();
    let mut found = walk.finish(done, name);
    if gave_up {
        found.lost.push(Rc::as_ptr(def));
    }
    found
}

/// Follow a statement at the top level, the one at the place `at`.
pub fn top(
    program: &Program<'_>,
    unreliable: &BTreeSet<Rule>,
    which: Which,
    at: usize,
    stmt: &Stmt,
) -> Found {
    let mut walk = Walk::new(program, unreliable, which, at);
    let mut start = walk.start();
    let done = match &stmt.kind {
        StmtKind::Test(_, body) => {
            if let Expr::Block(block) = &body.node {
                walk.note_assigned(&block.stmts);
            }
            walk.expr(&mut start, body).map(drop)
        }
        StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) | StmtKind::Fn(_) => {
            return Found::default();
        }
        _ => {
            walk.note_assigned(std::slice::from_ref(stmt));
            walk.stmt(&mut start, stmt).map(drop)
        }
    };
    walk.finish(done, "")
}

impl<'p, 'a> Walk<'p, 'a> {
    fn new(
        program: &'p Program<'a>,
        unreliable: &'p BTreeSet<Rule>,
        which: Which,
        during: usize,
    ) -> Walk<'p, 'a> {
        Walk {
            program,
            unreliable,
            inside: false,
            during,
            unknowns: Unknowns::default(),
            things: Vec::new(),
            epochs: 0,
            parts: HashMap::default(),
            part_of: HashMap::default(),
            strings: HashMap::default(),
            equal: HashMap::default(),
            has: HashMap::default(),
            lets: HashMap::default(),
            found: Found::default(),
            at: Pos::default(),
            never: false,
            asked: "".into(),
            counts: true,
            trial: false,
            fails: None,
            loops: Vec::new(),
            elses: Vec::new(),
            exits: Vec::new(),
            into: Vec::new(),
            shared: HashSet::default(),
            of_contracts: true,
            ret: Ty::Nil,
            assigned: HashSet::default(),
            small: HashMap::default(),
            ends: true,
            products: HashMap::default(),
            quotients: HashMap::default(),
            fuel: FUEL,
            tries: TRIES,
            which,
            more_tries: MORE_TRIES,
            quiet: HashMap::default(),
            held: 0,
            nested: 0,
            work: WORK,
            checking: Vec::new(),
        }
    }

    /// What is known where code starts.
    fn start(&self) -> State {
        State {
            facts: self.unknowns.nothing(),
            ..State::default()
        }
    }

    /// What was found, which is nothing if it gave up, but for the class
    /// whose method this is: what it does to its object is not known.
    fn finish(mut self, done: Go<()>, name: &str) -> Found {
        let mut found = std::mem::take(&mut self.found);
        if done.is_ok() {
            return found;
        }
        found.checks.clear();
        found.calls.clear();
        if self.of_contracts
            && let Some((class, _)) = name.split_once('.')
            && self.rules(class).is_some_and(|(info, _)| info.class)
        {
            found.seen_broken.extend(self.program.rules_of(class, None));
        }
        found
    }

    // What there is.

    /// What can change at any time in the code being followed.
    fn any_time(&self) -> &'p Changes {
        if self.ends {
            &self.program.any_time
        } else {
            &self.program.nothing
        }
    }

    fn ty(&self, e: &At<Expr>) -> Ty {
        // What is known of a number does not tell who asks.
        e.known_ty().map_or(Ty::Nil, |ty| ty.open().clone())
    }

    fn info(&self, name: &str) -> Option<&'p TypeInfo>
    where
        'a: 'p,
    {
        let program: &'p Program<'a> = self.program;
        program.checker.types().get(name)
    }

    /// The type `name`, and its rules, if it has any.
    fn rules(&self, name: &str) -> Option<(&'p TypeInfo, Rc<FnDef>)> {
        let info = self.info(name)?;
        Some((info, info.rules.clone()?))
    }

    fn between(&mut self, least: i128, most: i128) -> Sum {
        Sum::unknown(self.unknowns.new_between(Some(least), Some(most)))
    }

    fn thing(&mut self, ty: &Ty) -> Val {
        self.things.push(ty.clone());
        Val::Thing((self.things.len() - 1) as u32, ty.clone())
    }

    /// `ty`, or what it is some of the values of.
    fn base(&self, ty: &Ty) -> Ty {
        match ty.open() {
            Ty::Named(name, _) => match self.info(name).map(|info| &info.body) {
                Some(Body::Refined(base)) => base.clone(),
                _ => ty.clone(),
            },
            ty => ty.clone(),
        }
    }

    /// Any value of the type `ty`.
    fn any(&mut self, ty: &Ty) -> Val {
        let ty = self.base(ty);
        match &ty {
            Ty::Nil => Val::Nil,
            Ty::Bool => {
                let x = self.between(0, 1);
                Val::Bool(Rc::new(Fact::NotNegative(Sum { constant: -1, ..x })))
            }
            Ty::Char => Val::Int(self.between(0, 0x10_ffff)),
            _ => match ty.width() {
                Some(width) => Val::Int(self.between(width.min(), width.max())),
                None => self.thing(&ty),
            },
        }
    }

    /// The part `part` of the thing `t`, a `ty`: always the same value.
    fn part(&mut self, t: u32, part: Part, ty: &Ty) -> Val {
        if let Some(known) = self.parts.get(&(t, part.clone())) {
            return known.clone();
        }
        let val = match part {
            Part::Len | Part::ByteLen | Part::CharLen => Val::Int(self.between(0, LONGEST)),
            _ => self.any(ty),
        };
        if let Val::Int(sum) = &val
            && let [(x, 1)] = sum.terms[..]
        {
            self.part_of.insert(x, t);
        }
        self.parts.insert((t, part), val.clone());
        val
    }

    /// The numbers that all the Ints of the Iter `items` are between, if they
    /// are known: from the first to before the second.
    fn items_in(&self, items: &Val) -> Option<(Sum, Sum)> {
        let Val::Thing(t, _) = items else { return None };
        match self.parts.get(&(*t, Part::Within)) {
            Some(Val::Range(start, end)) => Some((start.clone(), end.clone())),
            _ => None,
        }
    }

    /// The number that `val` is, a `ty`.
    fn number(&mut self, val: &Val, ty: &Ty) -> Sum {
        match val {
            Val::Int(sum) => sum.clone(),
            Val::Thing(t, _) => match self.part(*t, Part::Number, ty) {
                Val::Int(sum) => sum,
                _ => Sum::unknown(self.unknowns.new_between(None, None)),
            },
            _ => Sum::unknown(self.unknowns.new_between(None, None)),
        }
    }

    /// What says that `val`, a Bool, is true.
    fn truth(&mut self, val: &Val) -> Fact {
        match val {
            Val::Bool(fact) => (**fact).clone(),
            Val::Thing(t, _) => match self.part(*t, Part::Number, &Ty::Bool) {
                Val::Bool(fact) => (*fact).clone(),
                _ => Fact::True,
            },
            _ => match self.any(&Ty::Bool) {
                Val::Bool(fact) => (*fact).clone(),
                _ => Fact::True,
            },
        }
    }

    /// The types that the case `i` of the enum `ty` holds.
    fn holds(&self, ty: &Ty, i: usize) -> Vec<Ty> {
        let Ty::Named(name, args) = ty else {
            return Vec::new();
        };
        match self.info(name).map(|info| &info.body) {
            Some(Body::Enum(cases)) => cases.get(i).map_or(Vec::new(), |(_, holds)| {
                holds.types().map(|ty| replace_params(ty, args)).collect()
            }),
            _ => Vec::new(),
        }
    }

    /// Which case `val`, an enum's, is.
    fn case_of(&mut self, val: &Val) -> Sum {
        match val {
            Val::Case(case, ..) => case.clone(),
            Val::Thing(t, ty) => {
                let cases = match ty {
                    Ty::Named(name, _) => match self.info(name).map(|info| &info.body) {
                        Some(Body::Enum(cases)) => cases.len(),
                        _ => 0,
                    },
                    _ => 0,
                };
                if let Some(Val::Int(case)) = self.parts.get(&(*t, Part::Case)) {
                    return case.clone();
                }
                let case = match cases {
                    0 => Sum::unknown(self.unknowns.new_between(None, None)),
                    n => self.between(0, n as i128 - 1),
                };
                self.parts.insert((*t, Part::Case), Val::Int(case.clone()));
                case
            }
            _ => Sum::unknown(self.unknowns.new_between(None, None)),
        }
    }

    /// What `val`, an enum's, holds if it is the case `i`.
    fn held(&mut self, val: &Val, i: usize) -> Vec<Val> {
        match val {
            Val::Case(_, held, ty) => match held.get(&i) {
                Some(held) => held.clone(),
                None => self.holds(ty, i).iter().map(|ty| self.any(ty)).collect(),
            },
            Val::Thing(t, ty) => {
                let types = self.holds(ty, i);
                let part =
                    |walk: &mut Self, (j, ty): (usize, &Ty)| walk.part(*t, Part::Holds(i * 1000 + j), ty);
                types.iter().enumerate().map(|held| part(self, held)).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The enum's case `name`: its type's place for it.
    fn place_of(&self, name: &CaseName) -> Option<(Rc<str>, usize)> {
        let full = name.full();
        let (of, case) = full.rsplit_once('.')?;
        match &self.info(of)?.body {
            Body::Enum(cases) => Some((of.into(), cases.iter().position(|(c, _)| **c == *case)?)),
            _ => None,
        }
    }

    // What is known.

    fn follows(&mut self, s: &State, fact: Option<&Fact>) -> bool {
        let Some(fact) = fact else { return false };
        if s.dead || *fact == Fact::True {
            return true;
        }
        if self.tries == 0 {
            return false;
        }
        self.tries -= 1;
        self.unknowns.follows(&s.facts, fact, self.work)
    }

    /// The code fails here unless `fact` is true (or cannot be told), so it
    /// is after.
    fn or_fails(&mut self, s: &mut State, fact: Option<Fact>) {
        if s.dead {
            return;
        }
        if self.fails == Some(false) && !self.follows(s, fact.as_ref()) {
            self.fails = Some(true);
        }
        s.learn(fact);
    }

    /// What `code` gives, and note whether it is sure not to fail: it is what
    /// `check` checks.
    fn checked<T>(
        &mut self,
        s: &mut State,
        (check, at): (Check, Pos),
        code: impl FnOnce(&mut Self, &mut State) -> T,
    ) -> T {
        if !self.counts || self.which == Which::Contracts || self.fails.is_some() {
            return code(self, s);
        }
        self.fails = Some(false);
        std::mem::swap(&mut self.tries, &mut self.more_tries);
        let val = code(self, s);
        std::mem::swap(&mut self.tries, &mut self.more_tries);
        let right = self.fails.take() == Some(false);
        self.never = false;
        let around = std::mem::replace(&mut self.at, at);
        // The prelude's are not the program's to show.
        self.note(check, right, if self.inside { "the prelude" } else { "" });
        self.at = around;
        val
    }

    /// The code may fail here, for reasons the prover does not follow.
    fn may_fail(&mut self) {
        if self.fails.is_some() {
            self.fails = Some(true);
        }
    }

    fn within(&mut self, s: &mut State, sum: &Sum, least: i128, most: i128) {
        if sum.known().is_some_and(|n| (least..=most).contains(&n)) {
            return;
        }
        let fits = Fact::at_least(sum, &Sum::number(least))
            .zip(Fact::at_least(&Sum::number(most), sum))
            .map(|(a, b)| Fact::both(a, b));
        self.or_fails(s, fits);
    }

    /// `sum` as a `width`, which it has to fit in; anything if it is too big
    /// to tell.
    fn fit(&mut self, s: &mut State, sum: Option<Sum>, width: Width) -> Val {
        let Some(sum) = sum else {
            self.may_fail();
            return self.any(&width.ty());
        };
        self.within(s, &sum, width.min(), width.max());
        Val::Int(sum)
    }

    /// Learn the rules of `val`, a `ty`, wherever it came from.
    fn learn_rules(&mut self, s: &mut State, val: &Val, ty: &Ty) -> Go<()> {
        let Ty::Named(name, _) = ty else { return Ok(()) };
        let Some((info, rules)) = self.rules(name) else {
            return Ok(());
        };
        if info.class {
            return self.learn_invariants(s, val);
        }
        if self.is_unreliable(name) {
            return Ok(());
        }
        match val {
            // Known since it was made.
            Val::Record(..) => return Ok(()),
            Val::Thing(t, _) if self.checking.contains(t) || !s.ruled.insert(*t) => return Ok(()),
            _ => {}
        }
        self.learn_contracts(s, &rules, val, ty)
    }

    /// Learn the invariants of the object `val`, unless something may have
    /// broken them for now.
    fn learn_invariants(&mut self, s: &mut State, val: &Val) -> Go<()> {
        let Val::Thing(t, ty @ Ty::Named(name, _)) = val else {
            return Ok(());
        };
        let Some((info, rules)) = self.rules(name) else {
            return Ok(());
        };
        if !info.class || s.ruled.contains(t) || self.checking.contains(t) {
            return Ok(());
        }
        let all = self.of_contracts && !s.broken.iter().any(|(class, _)| class == name);
        if !all && !s.lasting.insert(*t) {
            return Ok(());
        }
        if all {
            s.ruled.insert(*t);
            self.found.counted_on.insert(name.clone());
        }
        let vars = HashMap::from_iter([(Rc::from("self"), Var::new(val.clone(), ty.clone()))]);
        let vars = std::mem::replace(&mut s.vars, vars);
        self.checking.push(*t);
        let learned = crate::rules::parts(&rules)
            .into_iter()
            .enumerate()
            .try_for_each(|(i, (_, part))| {
                let known = all && !self.unreliable.contains(&(name.clone(), i));
                match known || self.program.lasts(name, i) {
                    true => self.learn_condition(s, part),
                    false => Ok(()),
                }
            });
        self.checking.pop();
        s.vars = vars;
        learned
    }

    /// Whether a rule of the type `name` may be broken where others see it.
    fn is_unreliable(&mut self, name: &Rc<str>) -> bool {
        self.found.counted_on.insert(name.clone());
        self.unreliable.iter().any(|(of, _)| of == name)
    }

    fn learn_contracts(&mut self, s: &mut State, rules: &FnDef, val: &Val, ty: &Ty) -> Go<()> {
        let vars = HashMap::from_iter([(Rc::from("self"), Var::new(val.clone(), ty.clone()))]);
        let vars = std::mem::replace(&mut s.vars, vars);
        for contract in crate::rules::rules(rules) {
            self.learn_condition(s, &contract.condition)?;
        }
        s.vars = vars;
        Ok(())
    }

    /// Take `condition` to be true: it was worked out, and was.
    fn learn_condition(&mut self, s: &mut State, condition: &At<Expr>) -> Go<()> {
        let counts = std::mem::replace(&mut self.counts, false);
        let learned = self.work_out(s, condition);
        self.counts = counts;
        learned
    }

    /// The same where the code works `condition` out, so that what it calls
    /// is called from here.
    fn work_out(&mut self, s: &mut State, condition: &At<Expr>) -> Go<()> {
        if let Expr::And(a, b) = &condition.node {
            self.work_out(s, a)?;
            return self.work_out(s, b);
        }
        let fails = self.fails.take();
        let val = self.expr(s, condition);
        self.fails = fails;
        let fact = self.truth(&val?);
        s.assume(fact);
        Ok(())
    }

    /// Whether `condition` is sure to be true here, and working it out sure
    /// not to fail.
    ///
    /// Where that counts, `never` then says whether it is sure to be false.
    fn holds_here(&mut self, s: &State, condition: &At<Expr>) -> Go<bool> {
        self.never = false;
        if s.dead {
            return Ok(true);
        }
        let mut here = s.clone();
        if let Expr::And(a, b) = &condition.node {
            let first = self.holds_here(s, a)?;
            if !first && (self.never || !self.counts) {
                return Ok(false);
            }
            self.learn_condition(&mut here, a)?;
            return Ok(self.holds_here(&here, b)? && first);
        }
        let fails = self.fails.replace(false);
        let counts = std::mem::replace(&mut self.counts, false);
        let val = self.expr(&mut here, condition);
        self.counts = counts;
        let failed = std::mem::replace(&mut self.fails, fails);
        let fact = self.truth(&val?);
        self.work = HARD_WORK;
        let yes = failed == Some(false) && self.follows(&here, Some(&fact));
        self.work = WORK;
        self.never = !yes
            && counts
            && self.follows(&here, Some(&fact.not()))
            // Anything follows where the program never comes.
            && !self.follows(&here, Some(&Fact::False));
        Ok(yes)
    }

    /// Whether the rules of `val` are sure to be true here.
    fn rules_hold(&mut self, s: &State, val: &Val, ty: &Ty) -> Go<bool> {
        Ok(self.broken_rules(s, val, ty, false)?.is_empty())
    }

    /// Which rules of `val` are not sure to be true here: each by itself if
    /// `all`, or else with those before it true, and maybe not all of them.
    fn broken_rules(&mut self, s: &State, val: &Val, ty: &Ty, all: bool) -> Go<Vec<usize>> {
        let Ty::Named(name, _) = ty else {
            return Ok(Vec::new());
        };
        let Some((_, rules)) = self.rules(name) else {
            return Ok(Vec::new());
        };
        let mut here = s.clone();
        if s.broken.iter().any(|(_, object)| object == val) {
            // Those that last are true.
            self.learn_invariants(&mut here, val)?;
        }
        // Not known to be, so nothing says so.
        let checking = self.checking.len();
        if let Val::Thing(t, _) = val {
            self.checking.push(*t);
        }
        here.vars = HashMap::from_iter([(Rc::from("self"), Var::new(val.clone(), ty.clone()))]);
        let broken = self.which_break(here, &rules, all);
        self.checking.truncate(checking);
        broken
    }

    /// Which of `rules`, of the `self` in `here`, are not sure to be true.
    fn which_break(&mut self, mut here: State, rules: &FnDef, all: bool) -> Go<Vec<usize>> {
        let mut broken = Vec::new();
        for (i, (rule, part)) in crate::rules::parts(rules).into_iter().enumerate() {
            self.asked = rule.title.clone();
            let holds = self.holds_here(&here, part)?;
            if !holds {
                broken.push(i);
                if !all && (self.never || !self.counts) {
                    break;
                }
            }
            // The next is only worked out if this is true.
            if holds || !all {
                self.learn_condition(&mut here, part)?;
            }
        }
        Ok(broken)
    }

    /// Note whether the check `check`, of the rules of `of`, is right here.
    fn note(&mut self, check: Check, right: bool, of: &str) {
        if self.counts {
            if !right && self.never {
                let place = match check {
                    Check::Made(e) | Check::Set(e) => Spot::Expr(e),
                    _ => Spot::At(self.at),
                };
                let what = self.asked.clone();
                self.found.never.push((place, what));
            }
            let at = self.at;
            let new = || Seen {
                right: true,
                at,
                of: of.into(),
            };
            self.found.checks.entry(check).or_insert_with(new).right &= right;
        }
    }

    // What changes.

    /// Something changed: what calls gave may not be what they would give.
    fn changed(&mut self, s: &mut State) {
        self.epochs += 1;
        s.epoch = self.epochs;
        s.calls.clear();
    }

    fn len(&mut self, val: &Val) -> Sum {
        match val {
            Val::Thing(t, ty) => {
                // A Range is as long as its numbers are apart.
                if *ty == Ty::Range && !self.parts.contains_key(&(*t, Part::Len)) {
                    let len = Val::Int(self.between(0, i64::MAX.into()));
                    self.parts.insert((*t, Part::Len), len);
                }
                let len = self.part(*t, Part::Len, &Ty::Int);
                self.number(&len, &Ty::Int)
            }
            Val::Range(start, end) => {
                let x = self.unknowns.new_between(Some(0), None);
                let len = Sum::unknown(x);
                let none = Fact::at_least(start, end).zip(Fact::same(&len, &Sum::default()));
                let some = Fact::more(end, start).zip(end.minus(start).and_then(|d| Fact::same(&len, &d)));
                if let (Some((a, b)), Some((c, d))) = (none, some) {
                    self.unknowns
                        .define(x, Fact::either(Fact::both(a, b), Fact::both(c, d)));
                }
                len
            }
            _ => self.between(0, i64::MAX.into()),
        }
    }

    /// The code changes something in `place`: if that is in the method's own
    /// object, its invariants may be broken until it returns.
    fn breaks(&mut self, s: &mut State, place: &At<Expr>) {
        match &place.node {
            Expr::Field(base, field) if is_self(base) => self.breaks_own(s, base, field),
            Expr::Field(base, _) | Expr::Index(base, _) => self.breaks(s, base),
            _ => {}
        }
    }

    /// The method being followed changes the field `field` of its own object,
    /// which is `base`.
    fn breaks_own(&mut self, s: &mut State, base: &At<Expr>, field: &str) {
        if let Ty::Named(class, _) = self.ty(base)
            && self.program.is_ruled(&class, field)
            && let Some(object) = s.vars.get("self").map(|var| var.val.clone())
        {
            // Nothing says where a `drop` runs.
            let any_time = self.any_time();
            if any_time.all || any_time.uses.contains(&class) {
                let rules = self.program.rules_of(&class, Some(field));
                self.found.seen_broken.extend(rules);
            }
            self.found.breaks = true;
            if !s.broken.iter().any(|(_, known)| *known == object) {
                s.broken.push((class, object));
            }
        }
    }

    /// Forget what `changes` can change.
    fn forget(&mut self, s: &mut State, changes: &Changes) {
        if changes.none() {
            return;
        }
        self.changed(s);
        s.ruled.clear();
        if changes.all {
            s.fields.clear();
            s.globals.clear();
        } else {
            s.fields
                .retain(|(_, field), (class, _)| !changes.fields.contains(&(class.clone(), field.clone())));
            s.globals.retain(|name, _| !changes.globals.contains(name));
        }
        self.touch(s, changes, Lent::Param);
    }

    /// Forget what `changes` can change of what was lent: `by` the caller, or
    /// only by what is here.
    fn touch(&mut self, s: &mut State, changes: &Changes, by: Lent) {
        if !changes.all {
            return self.touch_lists(s, &changes.lists, by);
        }
        let mut any = Lists::default();
        any.note(None, true);
        self.touch_lists(s, &any, by);
    }

    /// Forget what is lent of the types that `lists` has.
    fn touch_lists(&mut self, s: &mut State, lists: &Lists, by: Lent) {
        if lists.none() {
            return;
        }
        let lent = |var: &Var| var.lent == Lent::Here || by == Lent::Param && var.lent == by;
        let vars = s.vars.iter().filter(|(_, var)| lent(var) && lends(&var.ty));
        let mut names: Vec<Rc<str>> = vars.map(|(name, _)| name.clone()).collect();
        names.sort_unstable();
        for name in names {
            let Var { val, ty, lent } = s.vars[&name].clone();
            let val = match lists.touch(&ty) {
                Touched::No => continue,
                Touched::Items if is_counted(&ty) => {
                    let len = self.len(&val);
                    self.new_list(&ty, Some(len))
                }
                _ => self.any(&ty),
            };
            s.vars.insert(name, Var { val, ty, lent });
        }
    }

    /// Whether what `var` was lent can change at any time.
    fn may_shrink(&self, var: &Var) -> bool {
        let any_time = self.any_time();
        let touched = || any_time.all || any_time.lists.touch(&var.ty) != Touched::No;
        var.lent != Lent::No && lends(&var.ty) && touched()
    }

    /// Whether working out `e` changes nothing that it was not given.
    fn is_quiet(&mut self, e: &At<Expr>) -> bool {
        if matches!(
            e.node,
            Expr::Var(_) | Expr::Int(..) | Expr::Str(_) | Expr::Bool(_)
        ) {
            return true;
        }
        if let Some(known) = self.quiet.get(&(&raw const e.node)) {
            return *known;
        }
        let mut does = Doing::default();
        self.program.scan_expr(e, self.inside, &mut does);
        let changes = self.program.of_code(&does);
        let quiet = changes.none() && !changes.ends && does.lists.none();
        self.quiet.insert(&raw const e.node, quiet);
        quiet
    }

    /// Keep `val`, a `ty` that an expression needs once it has worked out
    /// `next`, as something lent: these may change it. If so, this gives the
    /// name to [`Self::let_go`] of it by.
    fn hold(&mut self, s: &mut State, val: &Val, ty: &Ty, next: &[&At<Expr>]) -> Option<Rc<str>> {
        if !lends(ty) || next.iter().all(|e| self.is_quiet(e)) {
            return None;
        }
        self.held += 1;
        // No variable's name.
        let name: Rc<str> = format!("({})", self.held).into();
        let mut var = Var::new(val.clone(), ty.clone());
        var.lent = Lent::Here;
        s.vars.insert(name.clone(), var);
        Some(name)
    }

    /// What was kept as `name`, as far as that is still known.
    fn let_go(&mut self, s: &mut State, name: Rc<str>) -> Val {
        match s.vars.remove(&name) {
            Some(var) if self.may_shrink(&var) => self.any(&var.ty),
            Some(var) => var.val,
            None => self.thing(&Ty::Nil),
        }
    }

    /// Work out `args`, which something then takes.
    fn exprs(&mut self, s: &mut State, args: &[&At<Expr>]) -> Go<Vec<Val>> {
        let (mut vals, mut held) = (Vec::new(), Vec::new());
        for (i, arg) in args.iter().enumerate() {
            let val = self.expr(s, arg)?;
            let ty = self.ty(arg);
            let name = self.hold(s, &val, &ty, &args[i + 1..]);
            held.extend(name.map(|name| (i, name)));
            vals.push(val);
        }
        for (i, name) in held {
            vals[i] = self.let_go(s, name);
        }
        Ok(vals)
    }

    /// A new list with the length `len`, if that is known.
    fn new_list(&mut self, ty: &Ty, len: Option<Sum>) -> Val {
        let list = self.thing(ty);
        if let (Val::Thing(t, _), Some(len)) = (&list, len) {
            self.parts.insert((*t, Part::Len), Val::Int(len));
        }
        list
    }

    /// What `expr` is, and where, for code that changes the list there.
    fn place(&mut self, s: &mut State, expr: &At<Expr>) -> Go<(Val, Place)> {
        Ok(match &expr.node {
            Expr::Var(name) => (
                self.expr(s, expr)?,
                Place::Var(name.clone(), self.program.is_fresh(&expr.node)),
            ),
            Expr::Field(base, field) => {
                let ty = self.ty(expr);
                if matches!(self.ty(base), Ty::Named(name, _) if self.program.is_class(&name)) {
                    let object = self.expr(s, base)?;
                    (
                        self.field(s, &object, field, &ty)?,
                        Place::Field(object, field.clone()),
                    )
                } else {
                    let (whole, place) = self.place(s, base)?;
                    let val = self.field(s, &whole, field, &ty)?;
                    (val, Place::Part(Box::new(place), whole, field.clone()))
                }
            }
            Expr::Index(base, index) => {
                let (list, place) = self.place(s, base)?;
                let val = self.item(s, expr, base, &list, index)?;
                (val, Place::Item(Box::new(place), list))
            }
            _ => (self.expr(s, expr)?, Place::Nowhere),
        })
    }

    /// Whether `val`, which was in `place`, still is.
    fn is_still(&self, s: &State, place: &Place, val: &Val) -> bool {
        match place {
            Place::Var(name, _) => match s.vars.get(name) {
                Some(var) => var.val == *val && !self.shared.contains(name),
                None => s.globals.get(name) == Some(val),
            },
            Place::Field(Val::Thing(t, _), field) => {
                let now = s.fields.get(&(*t, field.clone()));
                now.is_some_and(|(_, now)| now == val)
            }
            Place::Field(..) => false,
            Place::Part(place, whole, _) | Place::Item(place, whole) => self.is_still(s, place, whole),
            Place::Nowhere => true,
        }
    }

    /// Put `val` in `place`.
    fn put(&mut self, s: &mut State, place: &Place, val: Val) {
        match place {
            Place::Var(name, _) => match s.vars.get_mut(name) {
                Some(var) => var.val = val,
                None => self.set_global(s, name, val),
            },
            Place::Field(object, field) => self.set_field(s, object, field, val),
            Place::Part(place, whole, field) => {
                let whole = self.with_part(whole, field, val);
                self.put(s, place, whole);
            }
            Place::Item(place, list) => {
                let len = self.len(list);
                let ty = self.type_of(list);
                let list = self.new_list(&ty, Some(len));
                self.put(s, place, list);
            }
            Place::Nowhere => {}
        }
    }

    /// Put `val` in `place`, where `was` was when the place was worked out:
    /// code that ran since may have changed what that is a part of.
    fn put_back(&mut self, s: &mut State, place: &Place, was: &Val, val: Val) {
        let mut root = place;
        while let Place::Part(outer, ..) | Place::Item(outer, _) = root {
            root = outer;
        }
        // Whoever was lent the list sees it change.
        let ty = self.type_of(was);
        if is_counted(&ty) && !matches!(root, Place::Nowhere) {
            let by = match place {
                Place::Var(_, true) => Lent::Here,
                _ => Lent::Param,
            };
            let mut lists = Lists::default();
            let sized = !is_list(&ty) || self.len(was) != self.len(&val);
            lists.note(Some(&ty), sized);
            if matches!(root, Place::Var(name, _) if s.vars.get(name).is_some_and(|var| var.lent != Lent::No))
            {
                // Lent Bytes: some place has them.
                let touched = |val: &Val| lists.touch(&self.type_of(val)) != Touched::No;
                s.fields.retain(|_, (_, val)| !touched(val));
                s.globals.retain(|_, val| !touched(val));
            }
            self.touch_lists(s, &lists, by);
        }
        if std::ptr::eq(root, place) || self.is_still(s, place, was) {
            return self.put(s, place, val);
        }
        let ty = match root {
            Place::Var(name, _) => match s.vars.get(name) {
                Some(var) => Some(var.ty.clone()),
                None => (self.program.checker.globals().get(name)).map(|global| global.scheme.ty.clone()),
            },
            Place::Field(object, field) => self.field_type(&self.type_of(object), field),
            _ => return,
        };
        match ty {
            Some(ty) => {
                let val = self.any(&ty);
                self.put(s, root, val);
            }
            None => self.forget(s, self.program.anything()),
        }
    }

    /// The list (or Map) that was `was` in `place` changed into `val`. If the
    /// code that ran since put another there, that is as it was.
    fn changed_into(&mut self, s: &mut State, place: &Place, was: &Val, val: Val, ty: &Ty) {
        let val = match self.is_still(s, place, was) {
            true => val,
            false => self.any(ty),
        };
        self.put_back(s, place, was, val);
    }

    /// The record or tuple `whole`, with `val` for its part `name`.
    fn with_part(&mut self, whole: &Val, name: &Rc<str>, val: Val) -> Val {
        match whole {
            Val::Tuple(parts) => {
                let mut parts = (**parts).clone();
                if let Some(part) = name.parse().ok().and_then(|i: usize| parts.get_mut(i)) {
                    *part = val;
                }
                Val::Tuple(Rc::new(parts))
            }
            Val::Record(fields, ty) => {
                let mut fields = (**fields).clone();
                fields.insert(name.clone(), val);
                Val::Record(Rc::new(fields), ty.clone())
            }
            Val::Thing(t, ty @ Ty::Named(of, args)) => {
                let Some(Body::Record(fields)) = self.info(of).map(|info| &info.body) else {
                    return self.any(ty);
                };
                let mut all = BTreeMap::new();
                for (field, fty) in fields {
                    let part = self.part(*t, Part::Field(field.clone()), &replace_params(fty, args));
                    all.insert(field.clone(), part);
                }
                all.insert(name.clone(), val);
                Val::Record(Rc::new(all), ty.clone())
            }
            _ => {
                let ty = self.type_of(whole);
                self.any(&ty)
            }
        }
    }

    /// Change the list that `expr` is, once `args` are worked out, into what
    /// `change` gives for it and them.
    fn change<T>(
        &mut self,
        s: &mut State,
        expr: &At<Expr>,
        args: &[&At<Expr>],
        change: impl FnOnce(&mut Self, &mut State, &Val, &[Val]) -> Go<(Option<Sum>, T)>,
    ) -> Go<T> {
        let (list, place) = self.place(s, expr)?;
        let vals = self.exprs(s, args)?;
        // They may have changed it.
        let was = list.clone();
        let list = match self.is_still(s, &place, &list) {
            true => list,
            false => {
                let ty = self.ty(expr);
                self.any(&ty)
            }
        };
        let (len, out) = change(self, s, &list, &vals)?;
        let ty = self.ty(expr);
        let list = self.new_list(&ty, len);
        self.changed_into(s, &place, &was, list, &ty);
        self.breaks(s, expr);
        Ok(out)
    }

    // Fields.

    fn field(&mut self, s: &mut State, base: &Val, name: &Rc<str>, ty: &Ty) -> Go<Val> {
        let (t, class, args) = match base {
            Val::Tuple(_) | Val::Thing(_, Ty::Tuple(_)) => {
                return Ok(match name.parse() {
                    Ok(i) => self.tuple_part(base, i, ty),
                    Err(_) => self.any(ty),
                });
            }
            Val::Record(fields, _) => {
                return Ok(match fields.get(name) {
                    Some(val) => val.clone(),
                    None => self.any(ty),
                });
            }
            Val::Thing(t, Ty::Named(class, args)) => (*t, class.clone(), args.clone()),
            _ => return Ok(self.any(ty)),
        };
        let Some(info) = self.info(&class) else {
            return Ok(self.any(ty));
        };
        let own = match &info.body {
            Body::Record(fields) => fields
                .iter()
                .find(|(f, _)| f == name)
                .map(|(_, ty)| replace_params(ty, &args)),
            _ => None,
        };
        let own = own.unwrap_or_else(|| ty.clone());
        if info.class {
            self.learn_invariants(s, base)?;
        }
        let val = match info.vars.contains(name) {
            false => self.part(t, Part::Field(name.clone()), &own),
            true => {
                let key = (t, name.clone());
                match s.fields.get(&key) {
                    Some((_, val)) => val.clone(),
                    None => {
                        let val = self.any(&own);
                        let any_time = self.any_time();
                        if !any_time.all && !any_time.fields.contains(&(class.clone(), name.clone())) {
                            s.fields.insert(key, (class, val.clone()));
                        }
                        val
                    }
                }
            }
        };
        self.learn_rules(s, &val, &own)?;
        Ok(val)
    }

    fn set_field(&mut self, s: &mut State, base: &Val, name: &Rc<str>, val: Val) {
        self.changed(s);
        let Val::Thing(t, Ty::Named(class, _)) = base else {
            s.fields.clear();
            s.ruled.clear();
            return;
        };
        // Another name may be for the same object.
        s.fields
            .retain(|(_, field), (of, _)| field != name || of != class);
        s.ruled.clear();
        let any_time = self.any_time();
        if !any_time.all && !any_time.fields.contains(&(class.clone(), name.clone())) {
            s.fields.insert((*t, name.clone()), (class.clone(), val));
        }
    }

    // Two ways to one place.

    /// One state for wherever the code came from: `ways`, each a state that
    /// goes on from one that had `before` facts, and the value there.
    fn join(&mut self, before: usize, ways: Vec<(State, Val)>) -> Go<(State, Val)> {
        let mut ways: Vec<(State, Val)> = ways.into_iter().filter(|(s, _)| !s.dead).collect();
        match ways.len() {
            0 => {
                let dead = State {
                    dead: true,
                    ..State::default()
                };
                return Ok((dead, Val::Nil));
            }
            1 => return Ok(ways.remove(0)),
            _ => {}
        }
        let (mut states, vals): (Vec<State>, Vec<Val>) = ways.into_iter().unzip();
        // Where nothing broke an object's invariants, they say what is known
        // of it for all ways.
        let broken: Vec<_> = states.iter().flat_map(|s| s.broken.clone()).collect();
        for (class, object) in broken {
            for s in &mut states {
                if !s.broken.iter().any(|(known, _)| *known == class) {
                    self.learn_invariants(s, &object)?;
                }
            }
        }
        let mut new: Vec<Vec<Rc<Fact>>> = states.iter().map(|s| s.facts[before..].to_vec()).collect();
        states[0].facts.truncate(before);
        let mut out = State {
            facts: std::mem::take(&mut states[0].facts),
            epoch: states[0].epoch,
            ..State::default()
        };
        let unchanged = states.iter().all(|s| s.epoch == out.epoch);
        if !unchanged {
            self.epochs += 1;
            out.epoch = self.epochs;
        }
        for state in &states {
            for broken in &state.broken {
                if !out.broken.contains(broken) {
                    out.broken.push(broken.clone());
                }
            }
        }
        if unchanged {
            // What one names, the others do not know by another name.
            for i in 1..states.len() {
                let (first, rest) = states.split_at_mut(i);
                for (key, field) in &rest[0].fields {
                    first[0]
                        .fields
                        .entry(key.clone())
                        .or_insert_with(|| field.clone());
                }
                for (name, val) in &rest[0].globals {
                    first[0]
                        .globals
                        .entry(name.clone())
                        .or_insert_with(|| val.clone());
                }
            }
            let all = states[0].clone();
            for s in &mut states[1..] {
                for (key, field) in &all.fields {
                    s.fields.entry(key.clone()).or_insert_with(|| field.clone());
                }
                for (name, val) in &all.globals {
                    s.globals.entry(name.clone()).or_insert_with(|| val.clone());
                }
            }
        }
        let first = states[0].clone();
        out.ruled = first.ruled.clone();
        states[1..]
            .iter()
            .for_each(|s| out.ruled.retain(|t| s.ruled.contains(t)));
        out.lasting = first.lasting.clone();
        states[1..]
            .iter()
            .for_each(|s| out.lasting.retain(|t| s.lasting.contains(t)));
        out.calls = first.calls.clone();
        out.calls
            .retain(|key, called| states[1..].iter().all(|s| s.calls.get(key) == Some(called)));
        // The names in an order that does not change from run to run.
        let mut names: Vec<&Rc<str>> = first.vars.keys().collect();
        names.sort_unstable();
        for name in names {
            let Var { ty, lent, .. } = first.vars[name].clone();
            let each: Option<Vec<Val>> = states
                .iter()
                .map(|s| s.vars.get(name).map(|v| v.val.clone()))
                .collect();
            if let Some(each) = each {
                let val = self.one(&each, &ty, &mut new);
                out.vars.insert(name.clone(), Var { val, ty, lent });
            }
        }
        let mut fields: Vec<&(u32, Rc<str>)> = first.fields.keys().collect();
        fields.sort_unstable();
        for key in fields {
            let class = first.fields[key].0.clone();
            let each: Option<Vec<Val>> = states
                .iter()
                .map(|s| s.fields.get(key).map(|f| f.1.clone()))
                .collect();
            if let Some(each) = each {
                let ty = self.type_of(&each[0]);
                let val = self.one(&each, &ty, &mut new);
                out.fields.insert(key.clone(), (class, val));
            }
        }
        let mut names: Vec<&Rc<str>> = first.globals.keys().collect();
        names.sort_unstable();
        for name in names {
            let each: Option<Vec<Val>> = states.iter().map(|s| s.globals.get(name).cloned()).collect();
            if let Some(each) = each {
                let ty = self.type_of(&each[0]);
                let val = self.one(&each, &ty, &mut new);
                out.globals.insert(name.clone(), val);
            }
        }
        let ty = self.type_of(&vals[0]);
        let val = self.one(&vals, &ty, &mut new);
        // Each of what differs is the one or the other.
        let either = Fact::any(
            new.into_iter()
                .map(|facts| Fact::all(facts.iter().map(|f| (**f).clone()))),
        );
        out.assume(either);
        Ok((out, val))
    }

    /// The type of `val`, as far as it matters to tell values of it apart.
    fn type_of(&self, val: &Val) -> Ty {
        match val {
            Val::Thing(_, ty) | Val::Case(_, _, ty) | Val::Record(_, ty) => ty.clone(),
            Val::Bool(_) => Ty::Bool,
            _ => Ty::Nil,
        }
    }

    /// The sum that is `each[i]` where the facts `new[i]` are true.
    fn one_sum(&mut self, each: &[Sum], new: &mut [Vec<Rc<Fact>>], within: Option<(i128, i128)>) -> Sum {
        if each.iter().all(|sum| *sum == each[0]) {
            return each[0].clone();
        }
        let bounds: Vec<_> = each.iter().map(|sum| self.unknowns.bounds(sum)).collect();
        let least = bounds.iter().map(|b| b[0]).min().flatten();
        let most = bounds.iter().map(|b| b[1]).collect::<Option<Vec<_>>>();
        let most = most.and_then(|all| all.into_iter().max());
        let x = Sum::unknown(self.unknowns.new_between(
            least.max(within.map(|(least, _)| least)),
            most.into_iter().chain(within.map(|(_, most)| most)).min(),
        ));
        for (sum, facts) in each.iter().zip(new) {
            facts.extend(Fact::same(&x, sum).map(Rc::new));
        }
        x
    }

    /// The value that is `each[i]` where the facts `new[i]` are true.
    fn one(&mut self, each: &[Val], ty: &Ty, new: &mut [Vec<Rc<Fact>>]) -> Val {
        if each.iter().all(|val| *val == each[0]) {
            return each[0].clone();
        }
        if each.iter().all(|val| matches!(val, Val::Int(_))) {
            let sums: Vec<Sum> = each.iter().map(|val| self.number(val, ty)).collect();
            return Val::Int(self.one_sum(&sums, new, None));
        }
        if each.iter().all(|val| matches!(val, Val::Bool(_))) {
            let x = self.between(0, 1);
            let so = Fact::NotNegative(Sum { constant: -1, ..x });
            for (val, facts) in each.iter().zip(new) {
                let is = self.truth(val);
                facts.push(Rc::new(Fact::either(
                    Fact::both(is.clone(), so.clone()),
                    Fact::both(is.not(), so.not()),
                )));
            }
            return Val::Bool(Rc::new(so));
        }
        let count = each.iter().find_map(|val| match val {
            Val::Tuple(parts) => Some(parts.len()),
            _ => None,
        });
        let types = each.iter().find_map(|val| match val {
            Val::Thing(_, Ty::Tuple(types)) => Some(types.clone()),
            _ => None,
        });
        if let Some(count) = count
            && each
                .iter()
                .all(|val| matches!(val, Val::Tuple(_) | Val::Thing(_, Ty::Tuple(_))))
        {
            let parts = (0..count).map(|i| {
                let ty = types.as_ref().map_or(Ty::Nil, |types| types[i].clone());
                let each: Vec<Val> = each.iter().map(|val| self.tuple_part(val, i, &ty)).collect();
                let ty = self.type_of(&each[0]);
                self.one(&each, &ty, new)
            });
            return Val::Tuple(Rc::new(parts.collect()));
        }
        let types = || {
            each.iter().filter_map(|val| match val {
                Val::Thing(_, ty) | Val::Case(_, _, ty) | Val::Record(_, ty) => Some(ty),
                _ => None,
            })
        };
        // What a generic function gave can have its `T` for a type still.
        let Some(ty) = types().find(|ty| !ty.is_generic()).or(types().next()).cloned() else {
            return self.any(ty);
        };
        let each: Vec<Val> = each
            .iter()
            .map(|val| match val {
                Val::Thing(_, Ty::Param(_)) => self.any(&ty),
                _ => val.clone(),
            })
            .collect();
        let each = &each[..];
        match &ty {
            list if is_counted(list) => {
                let lens: Vec<Sum> = each.iter().map(|val| self.len(val)).collect();
                let len = self.one_sum(&lens, new, Some((0, LONGEST)));
                return self.new_list(&ty, Some(len));
            }
            Ty::Named(name, args) => match self.info(name).map(|info| (info.class, &info.body)) {
                Some((_, Body::Enum(cases))) => {
                    let sums: Vec<Sum> = each.iter().map(|val| self.case_of(val)).collect();
                    let case = self.one_sum(&sums, new, Some((0, cases.len() as i128 - 1)));
                    let mut held = BTreeMap::new();
                    for i in 0..cases.len() {
                        // Where it is another case, whatever this holds is
                        // of no matter.
                        let can: Vec<usize> = (0..each.len())
                            .filter(|w| sums[*w].known().is_none_or(|n| n == i as i128))
                            .collect();
                        let Some(first) = can.first() else { continue };
                        // A tree can go on for good: past what is known of
                        // it, each is only one of its type.
                        let known =
                            |w: &usize| matches!(&each[*w], Val::Case(_, held, _) if held.contains_key(&i));
                        if self.nested >= NESTED && !can.iter().any(known) {
                            continue;
                        }
                        self.nested += 1;
                        let mut vals: Vec<Vec<Val>> = Vec::new();
                        for w in 0..each.len() {
                            let from = if can.contains(&w) { w } else { *first };
                            let vals_of = self.held(&each[from], i);
                            vals.push(vals_of);
                        }
                        let types = self.holds(&ty, i);
                        let whole = types.iter().enumerate().map(|(j, ty)| {
                            let each: Vec<Val> = vals.iter().map(|held| held[j].clone()).collect();
                            self.one(&each, ty, new)
                        });
                        let whole: Vec<Val> = whole.collect();
                        self.nested -= 1;
                        held.insert(i, whole);
                    }
                    return Val::Case(case, Rc::new(held), ty.clone());
                }
                Some((false, Body::Record(fields))) if each.iter().any(|v| matches!(v, Val::Record(..))) => {
                    let mut all = BTreeMap::new();
                    for (field, fty) in fields {
                        let fty = replace_params(fty, args);
                        let each: Vec<Val> = each
                            .iter()
                            .map(|val| match val {
                                Val::Record(fields, _) => {
                                    fields.get(field).cloned().unwrap_or_else(|| self.any(&fty))
                                }
                                Val::Thing(t, _) => self.part(*t, Part::Field(field.clone()), &fty),
                                _ => self.any(&fty),
                            })
                            .collect();
                        let val = self.one(&each, &fty, new);
                        all.insert(field.clone(), val);
                    }
                    return Val::Record(Rc::new(all), ty.clone());
                }
                _ => {}
            },
            Ty::Str => {
                let whole = self.thing(&ty);
                let Val::Thing(t, _) = &whole else { return whole };
                for part in [Part::ByteLen, Part::CharLen] {
                    let known = |val: &Val| matches!(val, Val::Thing(t, _) if self.parts.contains_key(&(*t, part.clone())));
                    if each.iter().any(known) {
                        let lens: Vec<Sum> = each.iter().map(|val| self.str_len(val, part.clone())).collect();
                        let len = self.one_sum(&lens, new, Some((0, LONGEST)));
                        self.parts.insert((*t, part), Val::Int(len));
                    }
                }
                return whole;
            }
            _ => {}
        }
        self.any(&ty)
    }

    // Statements.

    /// Note which variables `stmts`, the code to follow, assign, and which
    /// the functions made in them do.
    fn note_assigned(&mut self, stmts: &[Stmt]) {
        self.assigned.extend(self.program.assigned(stmts, self.inside));
        for stmt in stmts {
            walk_stmt(stmt, false, &mut |node, _| {
                let (Node::Expr(Expr::Fn(inner)) | Node::Stmt(StmtKind::Fn(inner))) = node else {
                    return;
                };
                self.shared
                    .extend(self.program.assigned(&inner.body.stmts, self.inside));
            });
        }
    }

    /// Follow a whole function, whose type is `ty`, from what is known where
    /// it is made: `s`.
    fn whole_function(&mut self, def: &FnDef, ty: Option<&Ty>, mut s: State) -> Go<()> {
        self.note_assigned(&def.body.stmts);
        let (params, ret) = match ty {
            Some(Ty::Fn(params, ret, _)) => (params.to_vec(), ret.given()),
            _ => (Vec::new(), Ty::Nil),
        };
        let outer = std::mem::replace(&mut self.ret, ret);
        for (i, param) in def.params.iter().enumerate() {
            let ty = params.get(i).cloned().unwrap_or(Ty::Nil);
            let val = self.any(&ty);
            s.vars.insert(
                param.name.clone(),
                Var {
                    val: val.clone(),
                    ty: ty.clone(),
                    lent: lent(param),
                },
            );
            match &val {
                // What checks the rules cannot count on them.
                Val::Thing(t, _) if def.method_name() == crate::rules::KEEPER => self.checking.push(*t),
                _ if def.method_name() == crate::rules::KEEPER => {}
                _ => self.learn_rules(&mut s, &val, &ty)?,
            }
        }
        let before = s.facts.len();
        let exits = self.returns(&mut s, |walk, s| walk.stmts(s, &def.body.stmts))?;
        self.ret = outer;
        if def.keeps.get() {
            let object = def.params.first().map(|p| p.name.clone());
            for (s, _) in self.few(before, exits)? {
                let Some(var) = object.as_ref().and_then(|name| s.vars.get(name).cloned()) else {
                    self.never = false;
                    self.note(Check::Kept(def), false, def.name.as_deref().unwrap_or_default());
                    continue;
                };
                // They were never broken, or were right again since.
                let kept = matches!(&var.ty, Ty::Named(class, _) if !self.is_unreliable(class))
                    && !s.broken.iter().any(|(_, object)| *object == var.val);
                let right = kept || self.rules_hold(&s, &var.val, &var.ty)?;
                self.at = def.pos;
                self.note(Check::Kept(def), right, def.name.as_deref().unwrap_or_default());
            }
        }
        Ok(())
    }

    /// Follow `code`, for each way it ends: at its end, or at a `return`.
    fn returns(
        &mut self,
        s: &mut State,
        code: impl FnOnce(&mut Self, &mut State) -> Go<Val>,
    ) -> Go<Vec<(State, Val)>> {
        let exits = std::mem::take(&mut self.exits);
        let loops = std::mem::take(&mut self.loops);
        let val = code(self, s);
        self.loops = loops;
        let mut ways = std::mem::replace(&mut self.exits, exits);
        let val = val?;
        ways.push((std::mem::take(s), val));
        ways.retain(|(s, _)| !s.dead);
        Ok(ways)
    }

    /// `ways`, joined if there are too many to look at each.
    fn few(&mut self, before: usize, ways: Vec<(State, Val)>) -> Go<Vec<(State, Val)>> {
        match ways.len() {
            0..=EXITS => Ok(ways),
            _ => Ok(vec![self.join(before, ways)?]),
        }
    }

    fn block(&mut self, s: &mut State, block: &Block) -> Go<Val> {
        let outside: HashSet<Rc<str>> = s.vars.keys().cloned().collect();
        let val = self.stmts(s, &block.stmts)?;
        // The names it made are gone. (It cannot hide those of others.)
        s.vars.retain(|name, _| outside.contains(name));
        Ok(val)
    }

    fn stmts(&mut self, s: &mut State, stmts: &[Stmt]) -> Go<Val> {
        let mut last = Val::Nil;
        let start = s.facts.len();
        // The functions made here can be called from the first statement on.
        for stmt in stmts {
            if let StmtKind::Fn(def) = &stmt.kind
                && let Some(name) = &def.name
            {
                let ty = def.ty.clone().unwrap_or(Ty::Nil);
                let val = self.thing(&ty);
                self.bind(s, name, val, ty);
            }
        }
        for (i, stmt) in stmts.iter().enumerate() {
            if s.dead {
                return Ok(Val::Nil);
            }
            if let StmtKind::Fn(def) = &stmt.kind
                && def.name.as_ref().is_some_and(|name| names(&stmts[..i], name))
            {
                // It may run before what is known here is true.
                let mut then = s.clone();
                then.facts.truncate(start);
                then.lasting.clear();
                self.stmt(&mut then, stmt)?;
                continue;
            }
            // The code of a function with an `ensures`, which is looked at
            // for each way the function returns.
            if let StmtKind::Let(name, _, value, _) = &stmt.kind
                && let Expr::Body(code) = &value.node
            {
                let before = s.facts.len();
                let ways = self.returns(s, |walk, s| walk.block(s, code))?;
                let mut after = Vec::new();
                for (mut s, val) in self.few(before, ways)? {
                    let ty = self.ty(value);
                    self.bind(&mut s, name, val, ty);
                    let val = self.stmts(&mut s, &stmts[i + 1..])?;
                    after.push((s, val));
                }
                let (joined, val) = self.join(before, after)?;
                *s = joined;
                return Ok(val);
            }
            last = self.stmt(s, stmt)?;
        }
        Ok(last)
    }

    fn stmt(&mut self, s: &mut State, stmt: &Stmt) -> Go<Val> {
        // Back to the statement around this one, or the call, at its end.
        let around = std::mem::replace(&mut self.at, stmt.pos);
        let val = self.stmt_kind(s, stmt);
        self.at = around;
        val
    }

    fn stmt_kind(&mut self, s: &mut State, stmt: &Stmt) -> Go<Val> {
        match &stmt.kind {
            StmtKind::Let(name, _, value, _) => {
                let val = self.expr(s, value)?;
                let ty = self.ty(value);
                self.bind(s, name, val, ty);
            }
            StmtKind::Unpack(pattern, value) => {
                let val = self.expr(s, value)?;
                let ty = self.ty(value);
                self.bind_all(s, pattern, &val, &ty)?;
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                let val = self.expr(s, value)?;
                let ty = self.ty(value);
                let fits = self.fits(&pattern.node, &val, &ty);
                let mut other = s.clone();
                other.assume(fits.not());
                self.block(&mut other, otherwise)?;
                s.assume(fits);
                self.bind_all(s, &pattern.node, &val, &ty)?;
            }
            StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) | StmtKind::Test(..) => {}
            StmtKind::Fn(def) => {
                let ty = def.ty.clone().unwrap_or(Ty::Nil);
                let val = self.closure(s, def, &ty)?;
                if let Some(name) = &def.name {
                    self.bind(s, name, val, ty);
                }
            }
            StmtKind::Assign(target, op, value) => self.assign(s, target, *op, value)?,
            StmtKind::Return(value) => {
                let val = match value {
                    Some(value) => self.expr(s, value)?,
                    None => Val::Nil,
                };
                self.exits.push((s.clone(), val));
                s.dead = true;
            }
            StmtKind::Yield(value) => {
                self.expr(s, value)?;
                // The code that asked for the item runs.
                let changes = Changes {
                    all: true,
                    ..Changes::default()
                };
                self.calls_out(s, &changes)?;
            }
            StmtKind::Break | StmtKind::Continue => {
                if let Some(ends) = self.loops.last_mut() {
                    match stmt.kind {
                        StmtKind::Break => ends.breaks.push(s.clone()),
                        _ => ends.nexts.push(s.clone()),
                    }
                }
                s.dead = true;
            }
            StmtKind::ToElse => {
                if let Some(ways) = self.elses.last_mut() {
                    ways.push(s.clone());
                }
                s.dead = true;
            }
            StmtKind::Expr(e) => return self.expr(s, e),
            StmtKind::Contract(contract) => {
                if contract.ensures && self.counts {
                    self.asked = contract.title.clone();
                    let right = self.holds_here(s, &contract.condition)?;
                    self.note(Check::Contract(&raw const **contract), right, &contract.title);
                }
                self.work_out(s, &contract.condition)?;
            }
        }
        Ok(Val::Nil)
    }

    fn bind(&mut self, s: &mut State, name: &Rc<str>, val: Val, ty: Ty) {
        // Nothing reads `_`, which can be of another type each time.
        if &**name == "_" {
            return;
        }
        // At the top level of a program, it is a global.
        s.vars.insert(name.clone(), Var::new(val, ty));
    }

    /// What `pattern` names is lent by the place that `of` is, if it is one.
    fn lend(&mut self, s: &mut State, pattern: &Pattern, of: &At<Expr>) {
        if matches!(of.node, Expr::Call(..) | Expr::Method(..)) {
            return;
        }
        for name in pattern.names() {
            if let Some(var) = s.vars.get_mut(name) {
                var.lent = Lent::Here;
            }
        }
    }

    /// Name what `pattern`, which fits, names in `val`.
    fn bind_all(&mut self, s: &mut State, pattern: &Pattern, val: &Val, ty: &Ty) -> Go<()> {
        match pattern {
            Pattern::Bind(name) => {
                self.learn_rules(s, val, ty)?;
                self.bind(s, name, val.clone(), ty.clone());
            }
            Pattern::Tuple(parts) => {
                let types = match ty {
                    Ty::Tuple(types) => types.to_vec(),
                    _ => Vec::new(),
                };
                for (i, part) in parts.iter().enumerate() {
                    let ty = types.get(i).cloned().unwrap_or(Ty::Nil);
                    let val = self.tuple_part(val, i, &ty);
                    self.bind_all(s, part, &val, &ty)?;
                }
            }
            Pattern::Case(name, inner) => {
                self.learn_rules(s, val, ty)?;
                if let (Some(inner), Some((_, i))) = (inner, self.place_of(name)) {
                    let held = self.held(val, i);
                    let types = self.holds(&self.real(val, ty), i);
                    if let (Some(val), Some(ty)) = (held.first(), types.first()) {
                        self.bind_all(s, inner, val, ty)?;
                    }
                }
            }
            Pattern::Fields(fields) => {
                self.learn_rules(s, val, ty)?;
                for (field, pattern) in &fields.fields {
                    let (val, ty) = self.pattern_field(s, fields, field, val, ty)?;
                    self.bind_all(s, pattern, &val, &ty)?;
                }
            }
            Pattern::Or(_) => {
                for name in pattern.names() {
                    // Whichever it was of the patterns: anything.
                    let val = self.thing(&Ty::Nil);
                    self.bind(s, name, val, Ty::Nil);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The type of `val`, which is a `ty`, but may say more.
    fn real(&self, val: &Val, ty: &Ty) -> Ty {
        match val {
            Val::Thing(_, ty) | Val::Case(_, _, ty) | Val::Record(_, ty) => ty.clone(),
            _ => ty.clone(),
        }
    }

    fn tuple_part(&mut self, val: &Val, i: usize, ty: &Ty) -> Val {
        match val {
            Val::Tuple(parts) if i < parts.len() => parts[i].clone(),
            Val::Thing(t, _) => self.part(*t, Part::Item(i), ty),
            _ => self.any(ty),
        }
    }

    /// The field `field` that a pattern names in `val`, and its type.
    fn pattern_field(
        &mut self,
        s: &mut State,
        pattern: &FieldsPattern,
        field: &Rc<str>,
        val: &Val,
        ty: &Ty,
    ) -> Go<(Val, Ty)> {
        let ty = self.real(val, ty);
        let Ty::Named(name, args) = &ty else {
            return Ok((self.any(&Ty::Nil), Ty::Nil));
        };
        match &pattern.name {
            Maker::Record(_) => {
                let fty = match self.info(name).map(|info| &info.body) {
                    Some(Body::Record(fields)) => fields
                        .iter()
                        .find(|(f, _)| f == field)
                        .map(|(_, t)| replace_params(t, args)),
                    _ => None,
                };
                let fty = fty.unwrap_or(Ty::Nil);
                Ok((self.field(s, val, field, &fty)?, fty))
            }
            Maker::Case(case) => {
                let Some((of, i)) = self.place_of(case) else {
                    return Ok((self.any(&Ty::Nil), Ty::Nil));
                };
                let j = self.case_field(&of, i, field);
                let held = self.held(val, i);
                let types = self.holds(&ty, i);
                Ok(
                    match j.and_then(|j| held.get(j).cloned().zip(types.get(j).cloned())) {
                        Some(known) => known,
                        None => (self.any(&Ty::Nil), Ty::Nil),
                    },
                )
            }
        }
    }

    /// The place of `field` among those of the case `i` of the enum `of`.
    fn case_field(&self, of: &str, i: usize, field: &str) -> Option<usize> {
        match &self.info(of)?.body {
            Body::Enum(cases) => match &cases.get(i)?.1 {
                crate::ast::Holds::Fields(fields) => fields.iter().position(|(f, _)| **f == *field),
                _ => None,
            },
            _ => None,
        }
    }

    /// What says that `val`, a `ty`, fits `pattern`.
    fn fits(&mut self, pattern: &Pattern, val: &Val, ty: &Ty) -> Fact {
        let unknown = |walk: &mut Self| {
            let val = walk.any(&Ty::Bool);
            walk.truth(&val)
        };
        match pattern {
            Pattern::Any | Pattern::Bind(_) => Fact::True,
            // The checker put its value there.
            Pattern::Const(_) => unknown(self),
            Pattern::Int(n) => {
                let sum = self.number(val, ty);
                Fact::same(&sum, &Sum::number(*n)).unwrap_or_else(|| unknown(self))
            }
            Pattern::Char(c) => {
                let sum = self.number(val, ty);
                Fact::same(&sum, &Sum::number(u32::from(*c).into())).unwrap_or_else(|| unknown(self))
            }
            Pattern::Range(range) => {
                let sum = self.number(val, ty);
                let least = range
                    .start
                    .map_or(Some(Fact::True), |n| Fact::at_least(&sum, &Sum::number(n)));
                let most = range
                    .last()
                    .map_or(Some(Fact::True), |n| Fact::at_least(&Sum::number(n), &sum));
                match least.zip(most) {
                    Some((a, b)) => Fact::both(a, b),
                    None => unknown(self),
                }
            }
            Pattern::Bool(b) => {
                let fact = self.truth(val);
                if *b { fact } else { fact.not() }
            }
            Pattern::Str(text) => {
                let text = self.literal(text);
                self.same_str(val, &text)
            }
            Pattern::Case(name, inner) => {
                let Some((_, i)) = self.place_of(name) else {
                    return unknown(self);
                };
                let is =
                    Fact::same(&self.case_of(val), &Sum::number(i as i128)).unwrap_or_else(|| unknown(self));
                let Some(inner) = inner else { return is };
                let held = self.held(val, i);
                let types = self.holds(&self.real(val, ty), i);
                let inner = match held.first().zip(types.first()) {
                    Some((val, ty)) => self.fits(inner, val, ty),
                    None => unknown(self),
                };
                Fact::both(is, inner)
            }
            Pattern::Tuple(parts) => {
                let types = match ty {
                    Ty::Tuple(types) => types.to_vec(),
                    _ => Vec::new(),
                };
                let mut all = Vec::new();
                for (i, part) in parts.iter().enumerate() {
                    let ty = types.get(i).cloned().unwrap_or(Ty::Nil);
                    let val = self.tuple_part(val, i, &ty);
                    all.push(self.fits(part, &val, &ty));
                }
                Fact::all(all)
            }
            Pattern::Fields(fields) => {
                let mut all = Vec::new();
                if let Maker::Case(case) = &fields.name {
                    let Some((_, i)) = self.place_of(case) else {
                        return unknown(self);
                    };
                    all.push(
                        Fact::same(&self.case_of(val), &Sum::number(i as i128))
                            .unwrap_or_else(|| unknown(self)),
                    );
                }
                for (field, pattern) in &fields.fields {
                    if matches!(pattern, Pattern::Any | Pattern::Bind(_)) {
                        continue;
                    }
                    // A record's fields never change, so no state is needed.
                    let part = self.pattern_field(&mut State::default(), fields, field, val, ty);
                    all.push(match part {
                        Ok((val, ty)) => self.fits(pattern, &val, &ty),
                        Err(GaveUp) => unknown(self),
                    });
                }
                Fact::all(all)
            }
            Pattern::Or(any) => Fact::any(any.iter().map(|one| self.fits(one, val, ty)).collect::<Vec<_>>()),
        }
    }

    fn assign(&mut self, s: &mut State, target: &Target, op: Option<BinOp>, value: &At<Expr>) -> Go<()> {
        // Working out what it is gives the errors that the code does, in
        // any order: they are only facts here.
        // What the target was is read once the new value is worked out.
        let new = |walk: &mut Self, s: &mut State| walk.expr(s, value);
        let made = |walk: &mut Self, s: &mut State, old: Option<Val>, new: Val, ty: &Ty| match (op, old) {
            (Some(op), Some(old)) => {
                let check = (Check::SetMath(&raw const value.node), value.pos);
                walk.checked(s, check, |walk, s| walk.binary(s, op, &old, &new, ty))
            }
            _ => new,
        };
        match target {
            Target::Var(name) => {
                let ty = match value.note.as_ref().and_then(|note| note.target.as_ref()) {
                    Some(ty) => ty.clone(),
                    None => self.ty(value),
                };
                let new = new(self, s)?;
                let old = match op {
                    Some(_) => Some(self.var(s, name, &ty)?),
                    None => None,
                };
                let val = made(self, s, old, new, &ty);
                self.put(s, &Place::Var(name.clone(), false), val);
            }
            Target::Index(list, index) => {
                let check = (Check::SetIndex(&raw const value.node), value.pos);
                self.set_item(s, (list, index), check, new, |walk, s, new, item, map| {
                    let old = op.map(|_| walk.any(item));
                    if map && op.is_some() {
                        walk.may_fail();
                    }
                    made(walk, s, old, new, item);
                })?;
            }
            Target::Field(base, field) => {
                let object = self.expr(s, base)?;
                let ty = self.ty(value);
                let new = new(self, s)?;
                let old = match op {
                    Some(_) => Some(self.field(s, &object, field, &ty)?),
                    None => None,
                };
                let ty = match (op, &old) {
                    (Some(BinOp::Shl | BinOp::Shr), Some(_)) => {
                        self.field_type(&self.ty(base), field).unwrap_or(ty)
                    }
                    _ => ty,
                };
                let val = made(self, s, old, new, &ty);
                // They still are true.
                self.learn_invariants(s, &object)?;
                self.set_field(s, &object, field, val);
                let class = self.ty(base);
                let Ty::Named(name, _) = &class else { return Ok(()) };
                if self.rules(name).is_none() {
                    return Ok(());
                }
                if is_self(base) {
                    self.breaks_own(s, base, field);
                    return Ok(());
                }
                // It is checked at once.
                let right = self.rules_hold(s, &object, &class)?;
                self.note(Check::Set(&raw const value.node), right, name);
                if let Some((_, rules)) = self.rules(name) {
                    self.learn_contracts(s, &rules, &object, &class)?;
                }
            }
        }
        Ok(())
    }

    /// The item of `list` (or the value of a Map) at `index` gets another
    /// value. `new` works it out, before the index is checked, which is
    /// `check`; `put` comes after that, with it, the type of the item, and
    /// whether it is a Map's.
    fn set_item(
        &mut self,
        s: &mut State,
        (list, index): (&At<Expr>, &At<Expr>),
        check: (Check, Pos),
        new: impl FnOnce(&mut Self, &mut State) -> Go<Val>,
        put: impl FnOnce(&mut Self, &mut State, Val, &Ty, bool),
    ) -> Go<()> {
        let (old_list, place) = self.place(s, list)?;
        let index_ty = self.ty(index);
        let i = self.expr(s, index)?;
        let ty = self.ty(list);
        let (item, map) = match map_types(&ty) {
            Some((_, item)) => (item, true),
            None => (item_of(&ty), false),
        };
        let new = new(self, s)?;
        let base = match self.is_still(s, &place, &old_list) {
            true => old_list.clone(),
            false => self.any(&ty),
        };
        let changed = if map {
            put(self, s, new, &item, map);
            self.with_key(s, &base, &i)
        } else {
            let i = self.number(&i, &index_ty);
            let len = self.len(&base);
            self.checked(s, check, |walk, s| walk.in_range(s, &i, &len));
            put(self, s, new, &item, map);
            self.new_list(&ty, Some(len))
        };
        self.changed_into(s, &place, &old_list, changed, &ty);
        self.breaks(s, list);
        if map {
            let changes = self.program.of("Map.insert").clone();
            self.calls_out(s, &changes)?;
        }
        Ok(())
    }

    fn set_global(&mut self, s: &mut State, name: &Rc<str>, val: Val) {
        self.changed(s);
        let any_time = self.any_time();
        if !any_time.all && !any_time.globals.contains(name) {
            s.globals.insert(name.clone(), val);
        }
    }

    fn field_type(&self, ty: &Ty, field: &str) -> Option<Ty> {
        let Ty::Named(name, args) = ty else { return None };
        match &self.info(name)?.body {
            Body::Record(fields) => fields
                .iter()
                .find(|(f, _)| **f == *field)
                .map(|(_, ty)| replace_params(ty, args)),
            _ => None,
        }
    }

    fn in_range(&mut self, s: &mut State, i: &Sum, len: &Sum) {
        let fact = Fact::at_least(i, &Sum::default())
            .zip(Fact::more(len, i))
            .map(|(a, b)| Fact::both(a, b));
        self.or_fails(s, fact);
    }
}

// Expressions.
impl Walk<'_, '_> {
    fn expr(&mut self, s: &mut State, e: &At<Expr>) -> Go<Val> {
        if s.dead {
            return Ok(Val::Nil);
        }
        self.fuel = self.fuel.checked_sub(1).ok_or(GaveUp)?;
        Ok(match &e.node {
            Expr::Nil => Val::Nil,
            Expr::Bool(b) => Val::Bool(Rc::new(Fact::is(*b))),
            Expr::Int(n, _) => Val::Int(Sum::number(*n)),
            Expr::Char(c, _) => Val::Int(Sum::number(u32::from(*c).into())),
            Expr::Float(_) => self.thing(&Ty::Float),
            Expr::Str(text) => self.literal(text),
            Expr::List(items) => {
                for item in items {
                    self.expr(s, item)?;
                }
                let ty = self.ty(e);
                self.new_list(&ty, Some(Sum::number(items.len() as i128)))
            }
            Expr::Var(name) => {
                let ty = self.ty(e);
                self.var(s, name, &ty)?
            }
            Expr::Case(name) => match self.place_of(name) {
                Some((_, i)) => Val::Case(
                    Sum::number(i as i128),
                    Rc::new(BTreeMap::from([(i, Vec::new())])),
                    self.ty(e),
                ),
                None => self.any(&self.ty(e)),
            },
            Expr::Unary(UnOp::Not, inner) => {
                let val = self.expr(s, inner)?;
                match self.ty(inner) {
                    Ty::Bool => Val::Bool(Rc::new(self.truth(&val).not())),
                    ty => self.any(&ty),
                }
            }
            Expr::Unary(UnOp::Neg, inner) => {
                let val = self.expr(s, inner)?;
                let ty = self.ty(inner);
                match ty.width() {
                    Some(width) => {
                        let sum = self.number(&val, &ty).times(-1);
                        let check = (Check::Math(&raw const e.node), e.pos);
                        self.checked(s, check, |walk, s| walk.fit(s, sum, width))
                    }
                    None => self.any(&ty),
                }
            }
            // What it calls says what may change meanwhile.
            Expr::Await(inner) => self.expr(s, inner)?,
            // Its code runs only once the code here waits.
            Expr::Start(call) => {
                if let Expr::Call(_, args, _) = &call.node {
                    for arg in args.all() {
                        self.expr(s, arg)?;
                    }
                }
                self.any(&self.ty(e))
            }
            Expr::Binary(op, a, b) => {
                let mut left = self.expr(s, a)?;
                let ty = self.ty(a);
                let held = self.hold(s, &left, &ty, &[b]);
                let right = self.expr(s, b)?;
                if let Some(name) = held {
                    left = self.let_go(s, name);
                }
                if matches!(op, BinOp::Eq | BinOp::Ne) {
                    self.runs_eq(s, &ty)?;
                }
                match ty.width() {
                    Some(_) if op.can_fail() => {
                        let check = (Check::Math(&raw const e.node), e.pos);
                        self.checked(s, check, |walk, s| walk.binary(s, *op, &left, &right, &ty))
                    }
                    _ => self.binary(s, *op, &left, &right, &ty),
                }
            }
            Expr::And(a, b) => {
                let left = self.expr(s, a)?;
                let left = self.truth(&left);
                let right = self.only_if(s, &left, |walk, s| walk.expr(s, b), &Fact::False)?;
                Val::Bool(Rc::new(Fact::both(left, right)))
            }
            Expr::Or(a, b) => {
                let left = self.expr(s, a)?;
                let left = self.truth(&left);
                let right = self.only_if(s, &left.not(), |walk, s| walk.expr(s, b), &Fact::True)?;
                Val::Bool(Rc::new(Fact::either(left, right)))
            }
            Expr::Range(a, b) => {
                let start = self.expr(s, a)?;
                let end = self.expr(s, b)?;
                Val::Range(self.number(&start, &Ty::Int), self.number(&end, &Ty::Int))
            }
            Expr::Call(callee, args, made) => self.call(s, e, callee, args, made.as_ref())?,
            Expr::Method(base, name, args, callee) => self.method(s, e, base, name, args, callee)?,
            Expr::Index(base, index) => self.index(s, e, base, index)?,
            Expr::Block(block) => self.block(s, block)?,
            Expr::Body(block) => {
                let before = s.facts.len();
                let ways = self.returns(s, |walk, s| walk.block(s, block))?;
                self.go_on(s, before, ways)?
            }
            Expr::Defer(body, cleanup) => self.defer(s, body, cleanup)?,
            Expr::If(cond, then, otherwise) => {
                let cond = self.expr(s, cond)?;
                let cond = self.truth(&cond);
                let before = s.facts.len();
                let mut other = s.clone();
                s.assume(cond.clone());
                other.assume(cond.not());
                let yes = self.block(s, then)?;
                let no = match otherwise {
                    Some(otherwise) => self.expr(&mut other, otherwise)?,
                    None => Val::Nil,
                };
                let ways = vec![(std::mem::take(s), yes), (other, no)];
                self.go_on(s, before, ways)?
            }
            Expr::Timed(limit, cleanup, body) => self.timed(s, limit, cleanup.as_deref(), body)?,
            Expr::IfAll(all, otherwise) => {
                let before = s.facts.len();
                let outside: HashSet<Rc<str>> = s.vars.keys().cloned().collect();
                self.elses.push(Vec::new());
                let yes = self.expr(s, all);
                let ways = self.elses.pop().unwrap_or_default();
                let yes = yes?;
                let ways = ways.into_iter().map(|s| (s, Val::Nil)).collect();
                let (mut other, _) = self.join(before, ways)?;
                other.vars.retain(|name, _| outside.contains(name));
                let no = self.expr(&mut other, otherwise)?;
                let ways = vec![(std::mem::take(s), yes), (other, no)];
                self.go_on(s, before, ways)?
            }
            Expr::While(cond, body) => {
                self.rounds(s, &Over::While(cond), body)?;
                Val::Nil
            }
            Expr::WhileLet(pattern, value, body) => {
                self.rounds(s, &Over::WhileLet(pattern, value), body)?;
                Val::Nil
            }
            Expr::For(name, iter, body, _) => {
                let items = self.expr(s, iter)?;
                let over = match (self.real(&items, &self.ty(loop_head(iter))), &items) {
                    (_, Val::Range(start, end)) => Over::Numbers(name, start.clone(), end.clone()),
                    (Ty::List(item), _) => Over::Items(name, self.len(&items), (*item).clone()),
                    (Ty::Bytes, _) => Over::Items(name, self.len(&items), Ty::Sized(Width::U8)),
                    (Ty::Str, _) => Over::Items(name, self.str_len(&items, Part::CharLen), Ty::Char),
                    (Ty::Range, _) => Over::Unknown(name, Ty::Int, iter, None),
                    (Ty::Iter(item, _), _) => {
                        Over::Unknown(name, (*item).clone(), iter, self.items_in(&items))
                    }
                    _ => Over::Unknown(name, Ty::Nil, iter, None),
                };
                self.rounds(s, &over, body)?;
                Val::Nil
            }
            Expr::Fn(def) => {
                let ty = match &def.ty {
                    Some(ty) => ty.clone(),
                    None => self.ty(e),
                };
                self.closure(s, def, &ty)?
            }
            Expr::Interp(pieces) => {
                for piece in pieces {
                    if let Piece::Code(code) = piece {
                        self.expr(s, code)?;
                    }
                }
                self.may_fail();
                self.thing(&Ty::Str)
            }
            Expr::Record(maker, fields, base, filled) => {
                self.make(s, e, maker, fields, base.as_deref(), filled)?
            }
            Expr::Field(base, name) => {
                let object = self.expr(s, base)?;
                let ty = self.ty(e);
                self.field(s, &object, name, &ty)?
            }
            Expr::Match(subject, arms, form) => self.choose(s, subject, arms, *form)?,
            Expr::Try(inner) => {
                let val = self.expr(s, inner)?;
                let ty = self.real(&val, &self.ty(inner));
                let case = self.case_of(&val);
                let Some((good_case, bad_case)) = ty.good_and_bad() else {
                    unreachable!("? is on an Option or a Result")
                };
                let good = Fact::same(&case, &Sum::number(good_case as i128)).unwrap_or(Fact::True);
                let mut out = s.clone();
                out.assume(good.not());
                let held = self.held(&val, bad_case);
                let bad = Val::Case(
                    Sum::number(bad_case as i128),
                    Rc::new(BTreeMap::from([(bad_case, held)])),
                    self.ret.clone(),
                );
                self.exits.push((out, bad));
                s.assume(good);
                let held = self.held(&val, good_case);
                let types = self.holds(&ty, good_case);
                match held.into_iter().next().zip(types.first()) {
                    Some((val, ty)) => {
                        self.learn_rules(s, &val, ty)?;
                        val
                    }
                    None => self.any(&self.ty(e)),
                }
            }
            Expr::Tuple(parts) => {
                let mut all = Vec::new();
                for part in parts {
                    let val = self.expr(s, part)?;
                    all.push(val);
                }
                Val::Tuple(Rc::new(all))
            }
        })
    }

    /// Go on from `ways` as one, with its value.
    fn go_on(&mut self, s: &mut State, before: usize, ways: Vec<(State, Val)>) -> Go<Val> {
        let (joined, val) = self.join(before, ways)?;
        *s = joined;
        Ok(val)
    }

    /// The Bool that `code` gives, which runs only if `cond` is true: it is
    /// `otherwise` if not.
    fn only_if(
        &mut self,
        s: &mut State,
        cond: &Fact,
        code: impl FnOnce(&mut Self, &mut State) -> Go<Val>,
        otherwise: &Fact,
    ) -> Go<Fact> {
        let before = s.facts.len();
        let mut there = s.clone();
        there.assume(cond.clone());
        let after = there.facts.len();
        let val = code(self, &mut there)?;
        let val = self.truth(&val);
        if there.dead {
            s.assume(cond.not());
            return Ok(otherwise.clone());
        }
        let assigns =
            |(name, var): (&Rc<str>, &Var)| there.vars.get(name).is_none_or(|now| now.val != var.val);
        if there.epoch != s.epoch || s.vars.iter().any(assigns) {
            // It changed something, so there are two ways from here.
            let mut here = std::mem::take(s);
            here.assume(cond.not());
            let ways = vec![
                (there, Val::Bool(Rc::new(val))),
                (here, Val::Bool(Rc::new(otherwise.clone()))),
            ];
            let val = self.go_on(s, before, ways)?;
            return Ok(self.truth(&val));
        }
        // What it learned is so if it ran; the names it gave to what was
        // there are good either way.
        let learned = Fact::all(there.facts[after..].iter().map(|f| (**f).clone()));
        if learned != Fact::True {
            s.assume(Fact::either(cond.not(), learned));
        }
        for (key, field) in there.fields {
            s.fields.entry(key).or_insert(field);
        }
        for (name, val) in there.globals {
            s.globals.entry(name).or_insert(val);
        }
        for (key, mut called) in there.calls {
            s.calls.entry(key).or_insert_with(|| {
                called.ran = Fact::both(cond.clone(), called.ran);
                called
            });
        }
        Ok(val)
    }

    fn var(&mut self, s: &mut State, name: &Rc<str>, ty: &Ty) -> Go<Val> {
        if let Some(var) = s.vars.get(name) {
            // Some function may have changed it since.
            if self.shared.contains(name) || self.may_shrink(var) {
                return Ok(self.any(ty));
            }
            return Ok(var.val.clone());
        }
        let checker = self.program.checker;
        let Some(global) = checker.globals().get(name) else {
            return Ok(self.any(ty));
        };
        let own = match global.scheme.ty.is_generic() {
            true => ty.clone(),
            false => global.scheme.ty.clone(),
        };
        // It may have no value yet.
        if global.kind != Kind::Fn && !self.program.has_value(name, self.during) {
            self.may_fail();
        }
        let val = match global.kind {
            Kind::Fn => return Ok(self.thing(ty)),
            Kind::Let => match self.lets.get(name) {
                Some(val) => val.clone(),
                None => {
                    let val = match self.program.checker.built.get(name) {
                        Some(value) => self.constant(value, &own),
                        None => self.any(&own),
                    };
                    self.lets.insert(name.clone(), val.clone());
                    val
                }
            },
            Kind::Var => match s.globals.get(name) {
                Some(val) => val.clone(),
                None => {
                    let val = self.any(&own);
                    let any_time = self.any_time();
                    if !any_time.all && !any_time.globals.contains(name) {
                        s.globals.insert(name.clone(), val.clone());
                    }
                    val
                }
            },
        };
        self.learn_rules(s, &val, &own)?;
        Ok(val)
    }

    /// The value of a `const`, a `ty`: what the build worked out.
    fn constant(&mut self, value: &Value, ty: &Ty) -> Val {
        match value {
            Value::Int(_, n) => Val::Int(Sum::number(*n)),
            Value::Char(c) => Val::Int(Sum::number(u32::from(*c).into())),
            Value::Bool(yes) => Val::Bool(Rc::new(if *yes { Fact::True } else { Fact::False })),
            Value::Str(text) => self.literal(text),
            Value::Bytes(bytes) => self.new_list(ty, Some(Sum::number(bytes.len() as i128))),
            Value::List(items) => self.new_list(ty, Some(Sum::number(items.len() as i128))),
            Value::Record(_, fields) => {
                let fields = fields.iter().map(|(name, value)| {
                    let ty = self.field_type(ty, name).unwrap_or(Ty::Nil);
                    (name.clone(), self.constant(value, &ty))
                });
                Val::Record(Rc::new(fields.collect()), ty.clone())
            }
            _ => self.any(ty),
        }
    }

    fn index(&mut self, s: &mut State, e: &At<Expr>, base: &At<Expr>, index: &At<Expr>) -> Go<Val> {
        let list = self.expr(s, base)?;
        self.item(s, e, base, &list, index)
    }

    /// `list[index]`, the expression `e`, where `list` is what `base` is.
    fn item(
        &mut self,
        s: &mut State,
        e: &At<Expr>,
        base: &At<Expr>,
        list: &Val,
        index: &At<Expr>,
    ) -> Go<Val> {
        let ty = self.ty(base);
        let held = self.hold(s, list, &ty, &[index]);
        let i = self.expr(s, index)?;
        let list = &match held {
            Some(name) => self.let_go(s, name),
            None => list.clone(),
        };
        if let Some((_, item)) = map_types(&ty) {
            let has = self.has(list, &i);
            self.or_fails(s, Some(has));
            let val = self.any(&item);
            self.learn_rules(s, &val, &item)?;
            return Ok(val);
        }
        if let Val::Range(start, end) = i {
            return Ok(self.slice(s, list, &ty, &start, &end));
        }
        if self.ty(index) == Ty::Range {
            self.may_fail();
            return Ok(self.new_list(&ty, None));
        }
        let i = self.number(&i, &Ty::Int);
        let len = self.len(list);
        let check = (Check::Index(&raw const e.node), e.pos);
        self.checked(s, check, |walk, s| walk.in_range(s, &i, &len));
        if let Val::Range(start, _) = list
            && let Some(item) = start.plus(1, &i)
        {
            return Ok(Val::Int(item));
        }
        // The type it was declared with can have items with rules.
        let item = item_of(&self.real(list, &ty));
        let val = match list {
            Val::Thing(t, _) => self.part(*t, Part::At(i), &item),
            _ => self.any(&item),
        };
        self.learn_rules(s, &val, &item)?;
        Ok(val)
    }

    /// `list[start..end]`.
    fn slice(&mut self, s: &mut State, list: &Val, ty: &Ty, start: &Sum, end: &Sum) -> Val {
        let len = self.len(list);
        self.within_len(s, start, end, &len);
        self.new_list(ty, end.minus(start))
    }

    /// It fails unless 0 <= start <= end <= len.
    fn within_len(&mut self, s: &mut State, start: &Sum, end: &Sum, len: &Sum) {
        for (more, less) in [(start, &Sum::default()), (end, start), (len, end)] {
            let fact = Fact::at_least(more, less);
            self.or_fails(s, fact);
        }
    }

    /// `Name { field: value, .. }`.
    fn make(
        &mut self,
        s: &mut State,
        e: &At<Expr>,
        maker: &Maker,
        fields: &[(Rc<str>, At<Expr>)],
        base: Option<&At<Expr>>,
        filled: &[(Rc<str>, At<Expr>)],
    ) -> Go<Val> {
        let ty = self.ty(e);
        let mut given: BTreeMap<Rc<str>, Val> = BTreeMap::new();
        for (name, value) in fields.iter().chain(filled) {
            let val = self.expr(s, value)?;
            given.insert(name.clone(), val);
        }
        if let Maker::Case(case) = maker {
            let Some((of, i)) = self.place_of(case) else {
                return Ok(self.any(&ty));
            };
            let types = self.holds(&ty, i);
            let mut held = Vec::new();
            for ty in &types {
                held.push(self.any(ty));
            }
            for (name, val) in given {
                if let Some(j) = self.case_field(&of, i, &name) {
                    held[j] = val;
                }
            }
            return Ok(Val::Case(
                Sum::number(i as i128),
                Rc::new(BTreeMap::from([(i, held)])),
                ty,
            ));
        }
        let Ty::Named(name, args) = &ty else {
            return Ok(self.any(&ty));
        };
        let base = match base {
            Some(base) => Some(self.expr(s, base)?),
            None => None,
        };
        let Some(info) = self.info(name) else {
            return Ok(self.any(&ty));
        };
        let Body::Record(all) = &info.body else {
            return Ok(self.any(&ty));
        };
        if let Some(base) = &base {
            for (field, fty) in all {
                if !given.contains_key(field) {
                    let val = self.field(s, base, field, &replace_params(fty, args))?;
                    given.insert(field.clone(), val);
                }
            }
        }
        let made = match info.class {
            false => Val::Record(Rc::new(given), ty.clone()),
            true => {
                let object = self.thing(&ty);
                if let Val::Thing(t, _) = &object {
                    for (field, val) in given {
                        if !info.vars.contains(&field) {
                            self.parts.insert((*t, Part::Field(field)), val);
                        } else {
                            s.fields.insert((*t, field), (name.clone(), val));
                        }
                    }
                }
                object
            }
        };
        if let Some((_, rules)) = self.rules(name) {
            let right = self.rules_hold(s, &made, &ty)?;
            self.note(Check::Made(&raw const e.node), right, name);
            if self.fails.is_some() && !right {
                self.may_fail();
            }
            if let Val::Thing(t, _) = &made {
                s.ruled.insert(*t);
            }
            self.learn_contracts(s, &rules, &made, &ty)?;
        }
        if info.class {
            // From here on, any code may change these.
            let any_time = self.any_time();
            s.fields.retain(|(_, field), (class, _)| {
                !any_time.all && !any_time.fields.contains(&(class.clone(), field.clone()))
            });
        }
        Ok(made)
    }

    fn choose(
        &mut self,
        s: &mut State,
        subject: &At<Expr>,
        arms: &[crate::ast::Arm],
        form: crate::ast::Form,
    ) -> Go<Val> {
        use crate::ast::Form;
        let mut val = self.expr(s, subject)?;
        let ty = self.ty(subject);
        match form {
            Form::Is => return Ok(Val::Bool(Rc::new(self.fits(&arms[0].pattern, &val, &ty)))),
            Form::Ensures => {
                let arm = &arms[0];
                let fits = self.fits(&arm.pattern, &val, &ty);
                let vars = s.vars.clone();
                let so = self.only_if(
                    s,
                    &fits,
                    |walk, s| {
                        walk.bind_all(s, &arm.pattern, &val, &ty)?;
                        walk.expr(s, &arm.body)
                    },
                    &Fact::True,
                )?;
                s.vars = vars;
                return Ok(Val::Bool(Rc::new(Fact::either(fits.not(), so))));
            }
            Form::Match | Form::IfLet | Form::IfLetElse => {}
        }
        let before = s.facts.len();
        let outside: HashSet<Rc<str>> = s.vars.keys().cloned().collect();
        let mut rest = std::mem::take(s);
        let mut ways = Vec::new();
        for arm in arms {
            if rest.dead {
                break;
            }
            let fits = self.fits(&arm.pattern, &val, &ty);
            let mut here = rest.clone();
            here.assume(fits.clone());
            if here.dead {
                continue;
            }
            let start = rest.facts.len();
            self.bind_all(&mut here, &arm.pattern, &val, &ty)?;
            self.lend(&mut here, &arm.pattern, subject);
            match &arm.guard {
                Some(guard) => {
                    let so = self.expr(&mut here, guard)?;
                    let so = self.truth(&so);
                    if lends(&ty) && !self.is_quiet(guard) {
                        // The next arms see what it did to a list.
                        val = self.any(&ty);
                    }
                    let same = |(name, var): (&Rc<str>, &Var)| {
                        here.vars.get(name).is_some_and(|now| now.val == var.val)
                    };
                    if here.epoch == rest.epoch && rest.vars.iter().all(same) {
                        rest.assume(Fact::either(fits.not(), so.not()));
                    } else {
                        // The next arm is tried in what the guard left.
                        let mut left = here.clone();
                        left.vars.retain(|name, _| outside.contains(name));
                        left.assume(so.not());
                        rest.assume(fits.not());
                        rest = self.join(start, vec![(rest, Val::Nil), (left, Val::Nil)])?.0;
                    }
                    here.assume(so);
                }
                None => rest.assume(fits.not()),
            }
            let val = self.expr(&mut here, &arm.body)?;
            here.vars.retain(|name, _| outside.contains(name));
            ways.push((here, val));
        }
        self.go_on(s, before, ways)
    }

    /// The function made by `def`, in code where `s` is known: it runs
    /// later, or never.
    fn closure(&mut self, s: &mut State, def: &Rc<FnDef>, ty: &Ty) -> Go<Val> {
        if self.counts {
            let mut then = s.clone();
            then.fields.clear();
            then.globals.clear();
            then.ruled.clear();
            then.broken.clear();
            self.changed(&mut then);
            // What is a variable now may be anything then.
            let mut names: Vec<Rc<str>> = then.vars.keys().cloned().collect();
            names.sort_unstable();
            for name in names {
                if self.assigned.contains(&name) {
                    let ty = then.vars[&name].ty.clone();
                    let val = self.any(&ty);
                    then.vars.insert(name, Var::new(val, ty));
                }
            }
            // As may what was lent.
            self.touch(&mut then, &self.program.anything().clone(), Lent::Param);
            let shared = self.shared.clone();
            self.whole_function(def, Some(ty), then)?;
            self.shared = shared;
        }
        Ok(self.thing(ty))
    }

    // Numbers and strings.

    fn binary(&mut self, s: &mut State, op: BinOp, a: &Val, b: &Val, ty: &Ty) -> Val {
        let numbers = ty.width().is_some() || *ty == Ty::Char;
        let compares = matches!(
            op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        );
        if compares {
            let fact = match op {
                _ if numbers => {
                    let (a, b) = (self.number(a, ty), self.number(b, ty));
                    match op {
                        BinOp::Eq => Fact::same(&a, &b),
                        BinOp::Ne => Fact::same(&a, &b).map(|f| f.not()),
                        BinOp::Lt => Fact::more(&b, &a),
                        BinOp::Le => Fact::at_least(&b, &a),
                        BinOp::Gt => Fact::more(&a, &b),
                        _ => Fact::at_least(&a, &b),
                    }
                }
                BinOp::Eq => self.same(a, b, ty),
                BinOp::Ne => self.same(a, b, ty).map(|f| f.not()),
                _ => None,
            };
            return match fact {
                Some(fact) => Val::Bool(Rc::new(fact)),
                None => self.any(&Ty::Bool),
            };
        }
        let Some(width) = ty.width() else {
            return match ty {
                Ty::Str => {
                    let whole = self.thing(ty);
                    for part in [Part::ByteLen, Part::CharLen] {
                        let len = self.str_len(&whole, part.clone());
                        let both = self.str_len(a, part.clone()).plus(1, &self.str_len(b, part));
                        s.learn(both.and_then(|both| Fact::same(&len, &both)));
                    }
                    whole
                }
                ty if is_list(ty) => {
                    let len = self.len(a).plus(1, &self.len(b));
                    self.new_list(ty, len)
                }
                _ => self.any(ty),
            };
        };
        let (a, b) = (self.number(a, ty), self.number(b, ty));
        match op {
            BinOp::Add => self.fit(s, a.plus(1, &b), width),
            BinOp::Sub => self.fit(s, a.minus(&b), width),
            BinOp::Mul => {
                let product = self.product(&a, &b);
                if let Some(product) = &product
                    && a.known().is_none()
                    && b.known().is_none()
                {
                    // Of two that are not negative, it is not either, and
                    // with the other 1 or more, at least as much as each.
                    let zero = Sum::default();
                    let below = |a: &Sum, n: i128| Fact::more(&Sum::number(n), a);
                    for (a, b) in [(&a, &b), (&b, &a)] {
                        let facts = [below(a, 0), below(b, 1), Fact::at_least(product, a)];
                        s.learn(facts.into_iter().collect::<Option<Vec<_>>>().map(Fact::any));
                    }
                    let facts = [below(&a, 0), below(&b, 0), Fact::at_least(product, &zero)];
                    s.learn(facts.into_iter().collect::<Option<Vec<_>>>().map(Fact::any));
                    // One that is one of a few numbers: this is so many times
                    // the other.
                    for (a, b) in [(&a, &b), (&b, &a)] {
                        for n in one_of(s, b) {
                            let is = Fact::same(b, &Sum::number(n));
                            let so = a.times(n).and_then(|times| Fact::same(product, &times));
                            s.learn(is.zip(so).map(|(is, so)| Fact::either(is.not(), so)));
                        }
                    }
                }
                self.fit(s, product, width)
            }
            BinOp::Div | BinOp::Rem => {
                let not_zero = Fact::same(&b, &Sum::default()).map(|f| f.not());
                self.or_fails(s, not_zero);
                if width.signed() {
                    // The least number has no opposite.
                    let minus_one = Fact::same(&b, &Sum::number(-1)).map(|f| f.not());
                    let least = Fact::more(&a, &Sum::number(width.min()));
                    if op == BinOp::Div {
                        self.or_fails(s, minus_one.zip(least).map(|(a, b)| Fact::either(a, b)));
                    } else if self.fails == Some(false) && !self.follows(s, minus_one.as_ref()) {
                        self.may_fail();
                    }
                }
                self.learn_multiples(s, &a, &b);
                match self.divide(&a, &b) {
                    Some((quotient, rest)) => {
                        // What is known of these says something about a.
                        let whole = self.product(&quotient, &b).and_then(|whole| whole.plus(1, &rest));
                        if a.known().is_none() {
                            s.learn(whole.and_then(|whole| Fact::same(&a, &whole)));
                        }
                        Val::Int(if op == BinOp::Div { quotient } else { rest })
                    }
                    None => self.any(ty),
                }
            }
            _ => self.bits(s, op, &a, &b, width),
        }
    }

    fn bits(&mut self, s: &mut State, op: BinOp, a: &Sum, b: &Sum, width: Width) -> Val {
        let zero = Sum::default();
        let not_negative = |x: &Sum| Fact::at_least(x, &zero);
        let val = self.any(&width.ty());
        let Val::Int(out) = &val else { return val };
        // `then` if both are not negative.
        let both = |then: Option<Fact>| {
            let either = [not_negative(a)?.not(), not_negative(b)?.not(), then?];
            Some(Fact::any(either))
        };
        match op {
            BinOp::BitAnd => {
                for (x, _) in [(a, b), (b, a)] {
                    // What has no sign takes the sign away.
                    let fact = not_negative(x)
                        .zip(not_negative(out).zip(Fact::at_least(x, out)))
                        .map(|(is, (least, most))| Fact::either(is.not(), Fact::both(least, most)));
                    s.learn(fact);
                }
                // x & 511 is what is left of x / 512.
                for (x, mask) in [(a, b), (b, a)] {
                    if let Some(mask) = mask.known()
                        && mask > 0
                        && (mask + 1) & mask == 0
                    {
                        let times = Sum::unknown(self.unknowns.new_between(None, None));
                        let whole = times.times(mask + 1).and_then(|t| t.plus(1, out));
                        s.learn(whole.and_then(|whole| Fact::same(x, &whole)));
                    }
                }
            }
            BinOp::BitOr | BinOp::BitXor => {
                s.learn(both(a.plus(1, b).and_then(|sum| Fact::at_least(&sum, out))));
                s.learn(both(not_negative(out)));
                // It has no more bits than the longer of them.
                let bounds = [a, b].map(|x| self.unknowns.bounds(x));
                if let [
                    [Some(0..), Some(a @ ..=LARGEST)],
                    [Some(0..), Some(b @ ..=LARGEST)],
                ] = bounds
                {
                    let more = (a.max(b) as u128 + 1).next_power_of_two();
                    s.learn(Fact::at_least(&Sum::number(more as i128 - 1), out));
                }
                if op == BinOp::BitOr {
                    s.learn(both(Fact::at_least(out, a)));
                    s.learn(both(Fact::at_least(out, b)));
                }
            }
            // By how much, in a shift: more than the bits there are fails, or
            // gives nothing, which is not looked into.
            BinOp::Shr | BinOp::Shl => {
                self.within(s, b, 0, i128::from(width.bits()) - 1);
                if let (BinOp::Shl, Some(one), None) = (op, a.known().filter(|a| *a > 0), b.known()) {
                    // 1024 << n, with n of 0 to 5, is one of six numbers.
                    let most = |n: i128| Fact::at_least(&Sum::number(n), b);
                    let is_least = not_negative(b);
                    if self.follows(s, is_least.as_ref())
                        && let Some(n) = (0..32).find(|n| self.follows(s, most(*n).as_ref()))
                        && one << n <= width.max()
                    {
                        let times = Sum::unknown(self.unknowns.new_between(Some(1), Some(1 << n)));
                        s.learn(times.times(one).and_then(|whole| Fact::same(out, &whole)));
                    }
                }
                let Some(by) = b.known().filter(|n| (0..i128::from(width.bits())).contains(n)) else {
                    return val;
                };
                let times = 1i128 << by;
                if op == BinOp::Shr {
                    let rest = self.between(0, times - 1);
                    let whole = out.times(times).and_then(|t| t.plus(1, &rest));
                    s.learn(whole.and_then(|whole| Fact::same(a, &whole)));
                } else if let Some(whole) = a.times(times) {
                    let fits = Fact::at_least(&whole, &Sum::number(width.min()))
                        .zip(Fact::at_least(&Sum::number(width.max()), &whole))
                        .map(|(a, b)| Fact::both(a, b));
                    s.learn(
                        fits.zip(Fact::same(out, &whole))
                            .map(|(fits, same)| Fact::either(fits.not(), same)),
                    );
                }
            }
            _ => {}
        }
        val
    }

    /// `a * b`: the product of two unknowns is another, always the same.
    fn product(&mut self, a: &Sum, b: &Sum) -> Option<Sum> {
        if a.terms.len() * b.terms.len() > 9 {
            return None;
        }
        let mut out = a.times(b.constant)?.plus(a.constant, b)?;
        // Both have a.constant * b.constant.
        out = out.and(a.constant.checked_mul(b.constant)?.checked_neg()?)?;
        for (x, n) in &a.terms {
            for (y, m) in &b.terms {
                let key = (*x.min(y), *x.max(y));
                let xy = match self.products.get(&key) {
                    Some(xy) => *xy,
                    None => {
                        let xy = self.unknowns.new_between(None, None);
                        self.products.insert(key, xy);
                        self.define_product(xy, key.0, key.1);
                        xy
                    }
                };
                out = out.plus(n.checked_mul(*m)?, &Sum::unknown(xy))?;
            }
        }
        Some(out)
    }

    fn define_product(&mut self, xy: Unknown, x: Unknown, y: Unknown) {
        let zero = Sum::default();
        let key = (x, y);
        let (xy_sum, x, y) = (Sum::unknown(xy), Sum::unknown(x), Sum::unknown(y));
        let below = |a: &Sum, n: i128| Fact::more(&Sum::number(n), a);
        let bounds = [&x, &y].map(|x| self.unknowns.bounds(x));
        let mut say = |facts: [Option<Fact>; 3]| {
            if let Some(facts) = facts.into_iter().collect::<Option<Vec<_>>>() {
                self.unknowns.define(xy, Fact::any(facts));
            }
        };
        say([below(&x, 0), below(&y, 0), Fact::at_least(&xy_sum, &zero)]);
        say([
            Fact::more(&x, &zero),
            below(&y, 0),
            Fact::at_least(&zero, &xy_sum),
        ]);
        say([
            Fact::more(&y, &zero),
            below(&x, 0),
            Fact::at_least(&zero, &xy_sum),
        ]);
        say([below(&x, 0), below(&y, 1), Fact::at_least(&xy_sum, &x)]);
        say([below(&y, 0), below(&x, 1), Fact::at_least(&xy_sum, &y)]);
        // As much as with the least y there is, and the most.
        for (x, [least, most]) in [(&x, bounds[1]), (&y, bounds[0])] {
            let least = least.and_then(|n| Fact::at_least(&xy_sum, &x.times(n)?));
            let most = most.and_then(|n| Fact::at_least(&x.times(n)?, &xy_sum));
            for fact in [least, most].into_iter().flatten() {
                say([below(x, 0), Some(fact), Some(Fact::False)]);
            }
        }
        // Of x * z and y * z, with z more than 0, the one with the larger
        // factor is larger, by z or more.
        let others: Vec<((Unknown, Unknown), Unknown)> =
            self.products.iter().map(|(key, xy)| (*key, *xy)).collect();
        let mut others: Vec<_> = others.into_iter().filter(|(_, other)| *other != xy).collect();
        others.sort_unstable_by_key(|(_, other)| std::cmp::Reverse(*other));
        let mut left = 12;
        for ((a, b), other) in others {
            for (x, z) in [(key.0, key.1), (key.1, key.0)] {
                let y = match (a == z, b == z) {
                    (true, _) => b,
                    (_, true) => a,
                    _ => continue,
                };
                if y == x || left == 0 {
                    continue;
                }
                left -= 1;
                let [xz, yz, x, y, z] = [xy, other, x, y, z].map(Sum::unknown);
                for (x, xz, y, yz) in [(&x, &xz, &y, &yz), (&y, &yz, &x, &xz)] {
                    let more = xz.minus(yz).and_then(|by| Fact::at_least(&by, &z));
                    say([below(&z, 1), Fact::at_least(y, x), more]);
                    say([below(&z, 1), Fact::more(y, x), Fact::at_least(xz, yz)]);
                }
            }
        }
    }

    /// Of the products in `a`, which is divided by the number `b`: one of a
    /// multiple of `b` is a multiple too.
    fn learn_multiples(&mut self, s: &mut State, a: &Sum, b: &Sum) {
        let Some(by) = b.known().filter(|by| *by > 1) else {
            return;
        };
        for (xy, n) in &a.terms {
            if n % by == 0 {
                continue;
            }
            let of = self.products.iter().find(|(_, product)| *product == xy);
            let Some(((x, y), _)) = of else { continue };
            for factor in [*x, *y] {
                let Some((_, rest)) = self.divide(&Sum::unknown(factor), b) else {
                    continue;
                };
                let whole = Fact::same(&rest, &Sum::default());
                if self.follows(s, whole.as_ref()) {
                    let times = Sum::unknown(self.unknowns.new_between(None, None));
                    s.learn(
                        times
                            .times(by)
                            .and_then(|whole| Fact::same(&Sum::unknown(*xy), &whole)),
                    );
                    break;
                }
            }
        }
    }

    /// `a / b` and `a % b`, which round toward zero.
    fn divide(&mut self, a: &Sum, b: &Sum) -> Option<(Sum, Sum)> {
        if let (Some(a), Some(b)) = (a.known(), b.known()) {
            return Some((Sum::number(a.checked_div(b)?), Sum::number(a.checked_rem(b)?)));
        }
        let key = (a.clone(), b.clone());
        if let Some(known) = self.quotients.get(&key) {
            return Some(known.clone());
        }
        let q = self.unknowns.new_between(None, None);
        let r = self.unknowns.new_between(None, None);
        let (quotient, rest) = (Sum::unknown(q), Sum::unknown(r));
        let zero = Sum::default();
        let whole = self.product(&quotient, b)?.plus(1, &rest)?;
        let positive = Fact::more(b, &zero)?;
        let up = Fact::at_least(a, &zero)?;
        let less = Fact::both(Fact::more(b, &rest)?, Fact::more(&rest, &b.times(-1)?)?);
        let facts = [
            Fact::same(a, &whole)?,
            Fact::either(positive.not(), less),
            // What is left has the sign of a.
            Fact::either(up.not(), Fact::at_least(&rest, &zero)?),
            Fact::either(up.clone(), Fact::at_least(&zero, &rest)?),
            Fact::any([
                positive.not(),
                up.not(),
                Fact::both(Fact::at_least(&quotient, &zero)?, Fact::at_least(a, &quotient)?),
            ]),
        ];
        // If b is 0 there is no such number, but then the code fails.
        let there_is = Fact::same(b, &zero)?;
        for fact in facts {
            let fact = Fact::either(there_is.clone(), fact);
            self.unknowns.define(q, fact.clone());
            self.unknowns.define(r, fact);
        }
        self.quotients.insert(key, (quotient.clone(), rest.clone()));
        Some((quotient, rest))
    }

    /// The string that `text` in the code is.
    fn literal(&mut self, text: &Rc<str>) -> Val {
        if let Some(t) = self.strings.get(text) {
            return Val::Thing(*t, Ty::Str);
        }
        let val = self.thing(&Ty::Str);
        if let Val::Thing(t, _) = &val {
            self.strings.insert(text.clone(), *t);
            let number = |n: usize| Val::Int(Sum::number(n as i128));
            self.parts.insert((*t, Part::ByteLen), number(text.len()));
            self.parts
                .insert((*t, Part::CharLen), number(text.chars().count()));
        }
        val
    }

    /// The length of the string `val`, in bytes or characters.
    fn str_len(&mut self, val: &Val, part: Part) -> Sum {
        let Val::Thing(t, _) = val else {
            return self.between(0, LONGEST);
        };
        let new = !self.parts.contains_key(&(*t, part.clone()));
        let len = self.part(*t, part.clone(), &Ty::Int);
        let len = self.number(&len, &Ty::Int);
        if new {
            // A character is 1 to 4 bytes.
            let other = if part == Part::ByteLen {
                Part::CharLen
            } else {
                Part::ByteLen
            };
            let other = self.str_len(val, other);
            let (bytes, chars) = if part == Part::ByteLen {
                (&len, &other)
            } else {
                (&other, &len)
            };
            let least = Fact::at_least(bytes, chars);
            let most = chars.times(4).and_then(|most| Fact::at_least(&most, bytes));
            if let (Some(least), Some(most), Some((x, _))) = (least, most, len.terms.first()) {
                self.unknowns.define(*x, Fact::both(least, most));
            }
        }
        len
    }

    /// What says that two strings are the same.
    fn same_str(&mut self, a: &Val, b: &Val) -> Fact {
        let (Val::Thing(x, _), Val::Thing(y, _)) = (a, b) else {
            let any = self.any(&Ty::Bool);
            return self.truth(&any);
        };
        if x == y {
            return Fact::True;
        }
        let literal = |t: &u32| self.strings.values().any(|known| known == t);
        if literal(x) && literal(y) {
            return Fact::False;
        }
        let (x, y) = (*x.min(y), *x.max(y));
        let lens = [self.str_len(a, Part::ByteLen), self.str_len(b, Part::ByteLen)];
        // Only one string has no bytes.
        for (len, other) in [(&lens[0], &lens[1]), (&lens[1], &lens[0])] {
            if len.known() == Some(0) {
                return Fact::same(other, len).unwrap_or(Fact::False);
            }
        }
        let same = match self.equal.get(&(x, y)) {
            Some(same) => *same,
            None => {
                let same = self.unknowns.new_between(Some(0), Some(1));
                self.equal.insert((x, y), same);
                if let Some(lens) = Fact::same(&lens[0], &lens[1]) {
                    let differ = Fact::at_least(&Sum::default(), &Sum::unknown(same)).unwrap_or(Fact::True);
                    self.unknowns.define(same, Fact::either(differ, lens));
                }
                same
            }
        };
        Fact::NotNegative(Sum {
            constant: -1,
            ..Sum::unknown(same)
        })
    }

    /// What says that `a == b`, of a type other than numbers, if it can be
    /// told.
    fn same(&mut self, a: &Val, b: &Val, ty: &Ty) -> Option<Fact> {
        match ty {
            Ty::Bool => {
                let (a, b) = (self.truth(a), self.truth(b));
                Some(Fact::either(
                    Fact::both(a.clone(), b.clone()),
                    Fact::both(a.not(), b.not()),
                ))
            }
            Ty::Str => Some(self.same_str(a, b)),
            Ty::Named(name, _) if matches!(self.info(name)?.body, Body::Enum(_)) => {
                // With a case that holds nothing, which one it is says all.
                let empty = |val: &Val| match val {
                    Val::Case(case, _, ty) => case
                        .known()
                        .filter(|i| self.holds(ty, *i as usize).is_empty())
                        .map(Sum::number),
                    _ => None,
                };
                let (case, other) = match (empty(a), empty(b)) {
                    (Some(case), _) => (case, b),
                    (_, Some(case)) => (case, a),
                    _ => return None,
                };
                Fact::same(&self.case_of(other), &case)
            }
            _ => None,
        }
    }
}

// Calls.
impl Walk<'_, '_> {
    fn call(
        &mut self,
        s: &mut State,
        e: &At<Expr>,
        callee: &At<Expr>,
        args: &Args,
        made: Option<&Rc<str>>,
    ) -> Go<Val> {
        let ty = self.ty(e);
        let name = match (made, &callee.node) {
            (Some(name), _) => name,
            (None, Expr::Case(name)) => {
                let mut held = Vec::new();
                for arg in args.all() {
                    let val = self.expr(s, arg)?;
                    held.push(val);
                }
                return Ok(match self.place_of(name) {
                    Some((_, i)) => {
                        Val::Case(Sum::number(i as i128), Rc::new(BTreeMap::from([(i, held)])), ty)
                    }
                    None => self.any(&ty),
                });
            }
            (None, Expr::Var(name)) if !s.vars.contains_key(name) => name,
            _ => {
                self.expr(s, callee)?;
                return self.call_value(s, args, &ty);
            }
        };
        if self.program.fns.contains_key(name) {
            return self.call_function(s, e, name, &args.all(), &ty);
        }
        if builtins::is_place_form(name, args.given.len()) {
            return self.place_form(s, args, &ty);
        }
        if &**name == crate::module::HOST {
            for arg in args.all() {
                self.expr(s, arg)?;
            }
            self.may_fail();
            // If it waits, other code runs. A call that is followed does not.
            if self.into.is_empty() {
                let changes = self.program.anything().clone();
                self.calls_out(s, &changes)?;
            }
            return Ok(self.any(&ty));
        }
        match builtins::find(name) {
            Some(builtin) => self.builtin(s, builtin, &args.all(), &ty),
            None => self.call_value(s, args, &ty),
        }
    }

    fn call_value(&mut self, s: &mut State, args: &Args, ty: &Ty) -> Go<Val> {
        for arg in args.all() {
            self.expr(s, arg)?;
        }
        self.may_fail();
        let changes = self.program.of_values().clone();
        self.calls_out(s, &changes)?;
        Ok(self.any(ty))
    }

    fn method(
        &mut self,
        s: &mut State,
        e: &At<Expr>,
        base: &At<Expr>,
        name: &Rc<str>,
        args: &Args,
        callee: &Callee,
    ) -> Go<Val> {
        let ty = self.ty(e);
        let with_base = || std::iter::once(base).chain(args.all()).collect::<Vec<_>>();
        match callee {
            Callee::Method(f) => self.call_function(s, e, f, &with_base(), &ty),
            Callee::Static(f) => self.call_function(s, e, f, &args.all(), &ty),
            Callee::Builtin => match builtins::find(name) {
                Some(builtin) => self.builtin(s, builtin, &with_base(), &ty),
                None => {
                    self.expr(s, base)?;
                    self.call_value(s, args, &ty)
                }
            },
            Callee::Trait(f) => {
                for arg in with_base() {
                    self.expr(s, arg)?;
                }
                self.may_fail();
                let method = f.rsplit_once('.').map_or(&**f, |(_, m)| m);
                let mut changes = self.program.of_passed(&with_base(), self.inside);
                for name in self.program.checker.trait_methods_named(method) {
                    changes.add(self.program.of(&name));
                }
                self.calls_out(s, &changes)?;
                Ok(self.any(&ty))
            }
            Callee::Cases(of) => {
                let len = match self.info(of).map(|info| &info.body) {
                    Some(Body::Enum(cases)) => Some(Sum::number(cases.len() as i128)),
                    _ => None,
                };
                Ok(self.new_list(&ty, len))
            }
            Callee::CaseIndex => {
                let case = self.expr(s, base)?;
                Ok(Val::Int(self.case_of(&case)))
            }
        }
    }

    /// Two of the type `ty` are compared, which runs the `eq` of the objects
    /// in them.
    fn runs_eq(&mut self, s: &mut State, ty: &Ty) -> Go<()> {
        let mut changes = Changes::default();
        let eqs = self.program.equals(Some(ty));
        eqs.iter().for_each(|name| changes.add(self.program.of(name)));
        if !eqs.is_empty() {
            self.may_fail();
        }
        self.shows(s, &changes)
    }

    /// Other code runs, which can change `changes`.
    fn calls_out(&mut self, s: &mut State, changes: &Changes) -> Go<()> {
        self.shows(s, changes)?;
        self.forget(s, changes);
        Ok(())
    }

    /// Other code runs, which can use what `uses` does: an object that is
    /// being changed has to be right for it.
    fn shows(&mut self, s: &mut State, uses: &Changes) -> Go<()> {
        for (class, object) in s.broken.clone() {
            if !uses.all && !uses.uses.contains(&class) {
                continue;
            }
            let ty = self.type_of(&object);
            let broken = self.broken_rules(s, &object, &ty, true)?;
            if broken.is_empty() {
                s.broken.retain(|(_, known)| *known != object);
            } else if !self.trial {
                let rules = broken.into_iter().map(|i| (class.clone(), i));
                self.found.seen_broken.extend(rules);
            }
        }
        Ok(())
    }

    /// Call the function `name` of the program with `args`, all it takes.
    fn call_function(
        &mut self,
        s: &mut State,
        e: &At<Expr>,
        name: &Rc<str>,
        args: &[&At<Expr>],
        ty: &Ty,
    ) -> Go<Val> {
        if let Some(val) = self.collection(s, name, args, ty)? {
            return Ok(val);
        }
        let Some(def) = self.program.fns.get(name).cloned() else {
            for arg in args {
                self.expr(s, arg)?;
            }
            let mut changes = self.program.of(name).clone();
            changes.add(&self.program.of_passed(args, self.inside));
            self.may_fail();
            self.calls_out(s, &changes)?;
            return Ok(self.any(ty));
        };
        let signature = self
            .program
            .checker
            .globals()
            .get(name)
            .map(|g| g.scheme.ty.clone());
        let (types, ret, suspends) = match &signature {
            Some(Ty::Fn(types, ret, eff)) => (types.to_vec(), ret.given(), *eff == Eff::Suspends),
            _ => (Vec::new(), ty.clone(), true),
        };
        let ret = if ret.is_generic() { ty.clone() } else { ret };
        let mut vars = HashMap::default();
        let mut key = format!("{name}(");
        let (mut places, mut vals, mut held) = (Vec::new(), Vec::new(), Vec::new());
        for (i, (param, arg)) in def.params.iter().zip(args).enumerate() {
            let ty = match types.get(i) {
                Some(ty) if !ty.is_generic() => ty.clone(),
                _ => self.ty(arg),
            };
            let val = if param.changes {
                let (val, place) = self.place(s, arg)?;
                places.push((*arg, val.clone(), place));
                val
            } else {
                let val = self.expr(s, arg)?;
                let name = self.hold(s, &val, &ty, &args[i + 1..]);
                held.extend(name.map(|name| (i, name)));
                val
            };
            vals.push((val, ty));
        }
        if s.dead {
            return Ok(Val::Nil);
        }
        for (i, name) in held {
            vals[i].0 = self.let_go(s, name);
        }
        let of = vals.first().map(|(val, _)| val.clone());
        for (param, (val, ty)) in def.params.iter().zip(vals) {
            key.push_str(&format!("{val:?}, "));
            let lent = lent(param);
            vars.insert(param.name.clone(), Var { val, ty, lent });
        }
        for (arg, val, place) in &places {
            // An argument after it may have changed it.
            if !self.is_still(s, place, val) {
                let ty = self.ty(arg);
                let now = self.any(&ty);
                for var in vars.values_mut().filter(|var| var.val == *val) {
                    var.val = now.clone();
                }
            }
        }
        let mut changes = self.program.of(name).clone();
        changes.add(&self.program.of_passed(args, self.inside));
        self.shows(s, &changes)?;
        let outer = std::mem::replace(&mut s.vars, vars);
        let gave = self.gives(s, e, name, &def, (&key, &changes), (&ret, ty, suspends))?;
        s.vars = outer;
        if let (Some(of @ Val::Range(..)), Val::Thing(t, Ty::Iter(..))) = (of, &gave)
            && matches!(&**name, "Range.iter" | "Range.rev" | "Range.step_by")
            && self.program.is_prelude(&def)
        {
            self.parts.insert((*t, Part::Within), of);
        }
        self.touch(s, &changes, Lent::Param);
        // Bytes that it was lent and changed are as long as before.
        for (arg, val, place) in places {
            let ty = self.ty(arg);
            let len = self.is_still(s, &place, &val).then(|| self.len(&val));
            let new = self.new_list(&ty, len);
            self.put_back(s, &place, &val, new);
            self.breaks(s, arg);
        }
        Ok(gave)
    }

    /// Follow a statement of a function that is called from here, whose
    /// checks are not of this code.
    fn theirs(&mut self, s: &mut State, stmt: &Stmt) -> Go<()> {
        let counts = std::mem::replace(&mut self.counts, false);
        let done = self.stmt(s, stmt);
        self.counts = counts;
        done.map(drop)
    }

    /// Whether the condition of `contract`, which `def` asks for, stays as it
    /// is if other code runs before `def` does.
    fn stays(&self, s: &State, def: &Rc<FnDef>, contract: &Contract) -> bool {
        let mut lent = false;
        walk_expr(&contract.condition, true, &mut |node, _| {
            if let Node::Expr(Expr::Var(name)) = node {
                // The caller's own list, which it can change.
                lent |= def.params.iter().any(|param| param.name == *name && !param.own)
                    && s.vars.get(name).is_none_or(|var| lends(&var.ty));
            }
        });
        !lent && (self.program).is_steady(&contract.condition, self.program.is_prelude(def))
    }

    /// What a call of `name` gives, with its parameters in `s`.
    fn gives(
        &mut self,
        s: &mut State,
        e: &At<Expr>,
        name: &Rc<str>,
        def: &Rc<FnDef>,
        (key, changes): (&str, &Changes),
        (ret, ty, suspends): (&Ty, &Ty, bool),
    ) -> Go<Val> {
        // What makes an Iter or a Stream runs as the first item is asked for,
        // if ever, and may find something changed since.
        let later = yields(&def.body) || matches!(ret, Ty::Iter(..));
        // What it asks of its caller.
        let asks = before_code(def);
        for stmt in asks {
            let StmtKind::Contract(contract) = &stmt.kind else {
                self.theirs(s, stmt)?;
                continue;
            };
            let right = self.holds_here(s, &contract.condition)? && (!later || self.stays(s, def, contract));
            self.never &= !later;
            if self.counts {
                let call = (&raw const e.node, &raw const **contract);
                *self.found.calls.entry(call).or_insert(true) &= right;
                if self.never {
                    let place = Spot::Expr(&raw const e.node);
                    self.found.never.push((place, contract.title.clone()));
                }
            }
            if !right {
                self.may_fail();
            }
            if !later {
                self.learn_condition(s, &contract.condition)?;
            }
        }
        let types: Vec<Ty> = def
            .params
            .iter()
            .filter_map(|p| Some(s.vars.get(&p.name)?.ty.clone()))
            .collect();
        let types: Vec<&Ty> = types.iter().chain([ret]).collect();
        if !suspends
            && !later
            && self.into.len() < DEEP
            && !self.into.contains(name)
            && self.is_small(def, &types)
        {
            return self.follow_into(s, name, def, asks.len(), ret);
        }
        let same = changes.none()
            && !changes.outside
            && self.any_time().none()
            && !types.iter().any(|ty| self.program.has_code(ty))
            && (ty.width().is_some() || matches!(ty, Ty::Bool | Ty::Char | Ty::Str));
        if same && let Some(called) = s.calls.get(key).cloned() {
            if self.fails == Some(false) && !self.follows(s, Some(&called.ran)) {
                self.may_fail();
            }
            return Ok(called.val);
        }
        self.may_fail();
        // What `old(..)`s in its `ensures` are.
        let after = &def.body.stmts[asks.len()..];
        let code = after.iter().position(
            |stmt| matches!(&stmt.kind, StmtKind::Let(_, _, value, _) if matches!(value.node, Expr::Body(_))),
        );
        let fails = self.fails.take();
        if let Some(code) = code {
            for stmt in &after[..code] {
                self.theirs(s, stmt)?;
            }
        }
        self.forget(s, changes);
        // What it was given for good, it may have changed.
        for param in def.params.iter().filter(|param| param.own) {
            if let Some(ty) = s.vars.get(&param.name).map(|var| var.ty.clone())
                && lends(&ty)
            {
                let val = self.any(&ty);
                s.vars.insert(param.name.clone(), Var::new(val, ty));
            }
        }
        let val = self.any(ret);
        self.learn_rules(s, &val, ret)?;
        if !later
            && let Some(code) = code
            && let StmtKind::Let(result, ..) = &after[code].kind
        {
            s.vars.insert(result.clone(), Var::new(val.clone(), ret.clone()));
            for stmt in &after[code + 1..] {
                if let StmtKind::Contract(contract) = &stmt.kind {
                    self.learn_condition(s, &contract.condition)?;
                }
            }
        }
        self.fails = fails;
        if same {
            s.calls.insert(
                key.into(),
                Called {
                    val: val.clone(),
                    ran: Fact::True,
                },
            );
        }
        Ok(val)
    }

    /// Whether a call of `def`, which takes and gives these `types`, is
    /// followed into its code: little of it, that runs once.
    fn is_small(&mut self, def: &Rc<FnDef>, types: &[&Ty]) -> bool {
        let Small { small, ends, asks } = self.small(def);
        let given = || types.iter().any(|ty| self.program.is_ended(ty));
        small && (self.ends || !(ends || asks && given()))
    }

    fn small(&mut self, def: &Rc<FnDef>) -> Small {
        if let Some(known) = self.small.get(&Rc::as_ptr(def)) {
            return *known;
        }
        let known = self.size_up(def);
        self.small.insert(Rc::as_ptr(def), known);
        known
    }

    fn size_up(&self, def: &Rc<FnDef>) -> Small {
        let mut size = 0;
        let mut plain = true;
        visit(&def.body, false, &mut |node, _| {
            size += 1;
            plain &= !matches!(
                node,
                Node::Expr(
                    Expr::WhileLet(..)
                        | Expr::For(..)
                        | Expr::Fn(_)
                        | Expr::Body(_)
                        | Expr::Defer(..)
                        | Expr::Timed(..)
                        | Expr::Await(_)
                ) | Node::Stmt(StmtKind::Yield(_) | StmtKind::Fn(_))
            );
            // One that goes on for good only stops the program.
            if let Node::Expr(Expr::While(cond, _)) = node {
                plain &= matches!(cond.node, Expr::Bool(true));
            }
        });
        let ty = def
            .name
            .as_ref()
            .and_then(|name| self.program.checker.globals().get(name));
        let ty = ty.map(|global| &global.scheme.ty);
        Small {
            small: plain && size <= SMALL,
            ends: self.program.ends_in(def, ty, false),
            asks: self.program.ends_in(def, ty, true),
        }
    }

    /// What a call of `def` does and gives, with its parameters in `s`, by
    /// following its code after the first `asks` statements.
    fn follow_into(
        &mut self,
        s: &mut State,
        name: &Rc<str>,
        def: &Rc<FnDef>,
        asks: usize,
        ret: &Ty,
    ) -> Go<Val> {
        // No resource ends in it that ends in the code that calls it.
        let ends = self.ends;
        // A rule is only looked at.
        self.ends &= self.small(def).asks || !self.checking.is_empty();
        let counts = std::mem::replace(&mut self.counts, false);
        // Nor does what it calls count on them, if it cannot.
        let of_contracts = self.of_contracts;
        self.of_contracts &= self.program.counts_on(def);
        let shared = std::mem::take(&mut self.shared);
        let outer = std::mem::replace(&mut self.ret, ret.clone());
        self.into.push(name.clone());
        let broken = s.broken.clone();
        let before = s.facts.len();
        let ways = self.returns(s, |walk, s| walk.stmts(s, &def.body.stmts[asks..]));
        self.into.pop();
        self.ret = outer;
        self.shared = shared;
        self.counts = counts;
        self.of_contracts = of_contracts;
        let val = self.go_on(s, before, ways?)?;
        if ends && !self.ends {
            self.ends = ends;
            self.forget(s, self.any_time());
        }
        // A method checks its object as it returns.
        s.broken.retain(|object| broken.contains(object));
        self.learn_rules(s, &val, ret)?;
        Ok(val)
    }

    /// `take(x.f)` or `replace(x.f, v)`, or of an item, `xs[i]`.
    fn place_form(&mut self, s: &mut State, args: &Args, ty: &Ty) -> Go<Val> {
        let expr = &args.given[0];
        if let Expr::Index(list, index) = &expr.node {
            let check = (Check::Index(&raw const expr.node), expr.pos);
            let new = |walk: &mut Self, s: &mut State| match args.given.get(1) {
                Some(new) => walk.expr(s, new),
                None => Ok(Val::Nil),
            };
            self.set_item(s, (list, index), check, new, |_, _, _, _, _| {})?;
            // Which item it was is not followed.
            let old = self.any(ty);
            self.learn_rules(s, &old, ty)?;
            return Ok(old);
        }
        let (old, place) = self.place(s, expr)?;
        let new = match args.given.get(1) {
            Some(value) => self.expr(s, value)?,
            None if is_counted(ty) => self.new_list(ty, Some(Sum::default())),
            None => Val::Case(
                Sum::number(NONE as i128),
                Rc::new(BTreeMap::from([(NONE, Vec::new())])),
                ty.clone(),
            ),
        };
        // Working out the new one may have changed the old one.
        let gives = match self.is_still(s, &place, &old) {
            true => old.clone(),
            false => self.any(ty),
        };
        self.put_back(s, &place, &old, new);
        self.breaks(s, expr);
        Ok(gives)
    }

    /// Call `builtin` with `args`; it gives a `ty`.
    fn builtin(
        &mut self,
        s: &mut State,
        builtin: &builtins::Builtin,
        args: &[&At<Expr>],
        ty: &Ty,
    ) -> Go<Val> {
        if builtin.effect == Does::Changes {
            return self.changes(s, builtin.name, args, ty);
        }
        let mut vals = self.exprs(s, args)?;
        let types: Vec<Ty> = args.iter().map(|arg| self.ty(arg)).collect();
        if s.dead {
            return Ok(Val::Nil);
        }
        let first = types.first().cloned().unwrap_or(Ty::Nil);
        let numbers = first.width().is_some() || first == Ty::Char;
        let name = builtin.name;
        match name {
            "len" => {
                let len = self.len(&vals[0]);
                let most = Sum::number(Width::S64.max());
                if let Val::Range(..) = vals[0]
                    && !Fact::at_least(&most, &len).is_some_and(|fact| self.follows(s, Some(&fact)))
                {
                    // One too long for an Int says it is as long as an Int
                    // can be.
                    return Ok(self.any(&Ty::Int));
                }
                return Ok(Val::Int(len));
            }
            "byte_len" => return Ok(Val::Int(self.str_len(&vals[0], Part::ByteLen))),
            "char_len" => return Ok(Val::Int(self.str_len(&vals[0], Part::CharLen))),
            "byte_at" | "char_at" => {
                let part = if name == "byte_at" {
                    Part::ByteLen
                } else {
                    Part::CharLen
                };
                let len = self.str_len(&vals[0], part);
                let i = self.number(&vals[1], &Ty::Int);
                self.in_range(s, &i, &len);
                return Ok(self.any(ty));
            }
            "byte_slice" | "substring" => {
                let part = if name == "byte_slice" {
                    Part::ByteLen
                } else {
                    Part::CharLen
                };
                let len = self.str_len(&vals[0], part.clone());
                let (start, end) = (self.number(&vals[1], &Ty::Int), self.number(&vals[2], &Ty::Int));
                self.within_len(s, &start, &end, &len);
                if name == "byte_slice" {
                    // It may start or end inside a character.
                    self.may_fail();
                }
                let cut = self.thing(&Ty::Str);
                let len = self.str_len(&cut, part);
                s.learn(end.minus(&start).and_then(|size| Fact::same(&len, &size)));
                return Ok(cut);
            }
            "list" | "bytes" | "sort" => {
                let len = match &first {
                    Ty::Str if name == "bytes" => self.str_len(&vals[0], Part::ByteLen),
                    Ty::Str => self.str_len(&vals[0], Part::CharLen),
                    Ty::Int => {
                        let size = self.number(&vals[0], &Ty::Int);
                        let fact = Fact::at_least(&size, &Sum::default());
                        self.or_fails(s, fact);
                        size
                    }
                    _ => self.len(&vals[0]),
                };
                // There may be no room for it.
                self.may_fail();
                return Ok(self.new_list(ty, Some(len)));
            }
            "split" => {
                self.may_fail();
                // Without the separator in it, it is one part.
                let parts = self.thing(ty);
                s.learn(Fact::at_least(&self.len(&parts), &Sum::number(1)));
                return Ok(parts);
            }
            "str" if first == Ty::Str => return Ok(vals.swap_remove(0)),
            "str" if first == Ty::Char => {
                let text = self.thing(&Ty::Str);
                let Val::Thing(t, _) = &text else { return Ok(text) };
                self.parts.insert((*t, Part::CharLen), Val::Int(Sum::number(1)));
                let n = self.number(&vals[0], &first);
                let ascii = Fact::more(&Sum::number(128), &n);
                if self.follows(s, ascii.as_ref()) {
                    self.parts.insert((*t, Part::ByteLen), Val::Int(Sum::number(1)));
                }
                self.may_fail();
                return Ok(text);
            }
            "utf8" => {
                let text = self.thing(&Ty::Str);
                let (size, len) = (self.str_len(&text, Part::ByteLen), self.len(&vals[0]));
                s.learn(Fact::same(&size, &len));
                let is_text = self.between(0, 1);
                self.may_fail();
                let held = BTreeMap::from([(SOME, vec![text]), (NONE, Vec::new())]);
                return Ok(Val::Case(is_text, Rc::new(held), ty.clone()));
            }
            "slice" => {
                let (start, end) = (self.number(&vals[1], &Ty::Int), self.number(&vals[2], &Ty::Int));
                return Ok(self.slice(s, &vals[0], ty, &start, &end));
            }
            "min" | "max" if numbers => {
                let (a, b) = (self.number(&vals[0], &first), self.number(&vals[1], &first));
                let x = self.unknowns.new_between(None, None);
                let out = Sum::unknown(x);
                let bound = |of: &Sum| match name {
                    "min" => Fact::at_least(of, &out),
                    _ => Fact::at_least(&out, of),
                };
                let facts = [
                    bound(&a),
                    bound(&b),
                    Fact::same(&out, &a)
                        .zip(Fact::same(&out, &b))
                        .map(|(a, b)| Fact::either(a, b)),
                ];
                for fact in facts.into_iter().flatten() {
                    self.unknowns.define(x, fact);
                }
                return Ok(Val::Int(out));
            }
            "abs" if numbers => {
                let a = self.number(&vals[0], &first);
                let zero = Sum::default();
                if let (Some(up), Some(minus)) = (Fact::at_least(&a, &zero), a.times(-1)) {
                    let x = self.unknowns.new_between(Some(0), None);
                    let out = Sum::unknown(x);
                    if let (Some(same), Some(other)) = (Fact::same(&out, &a), Fact::same(&out, &minus)) {
                        let facts = Fact::either(Fact::both(up.clone(), same), Fact::both(up.not(), other));
                        self.unknowns.define(x, facts);
                    }
                    if let Some(width) = first.width() {
                        return Ok(self.fit(s, Some(out), width));
                    }
                }
            }
            "assert" => {
                let so = self.truth(&vals[0]);
                self.or_fails(s, Some(so));
                return Ok(Val::Nil);
            }
            "todo" | "panic" => {
                self.may_fail();
                s.dead = true;
                return Ok(Val::Nil);
            }
            "int" | "u8" | "u16" | "u32" | "u64" | "s8" | "s16" | "s32" if numbers => {
                if let Some(width) = ty.width() {
                    let n = self.number(&vals[0], &first);
                    return Ok(self.fit(s, Some(n), width));
                }
            }
            "char" if numbers => {
                let n = self.number(&vals[0], &first);
                if self.fails == Some(false) {
                    // There are numbers past these that are no character.
                    let plain = Fact::at_least(&n, &Sum::default())
                        .zip(Fact::at_least(&Sum::number(0xd7ff), &n))
                        .map(|(a, b)| Fact::both(a, b));
                    if !self.follows(s, plain.as_ref()) {
                        self.may_fail();
                    }
                }
                let fails = self.fails.take();
                self.within(s, &n, 0, 0x10_ffff);
                self.fails = fails;
                return Ok(Val::Int(n));
            }
            "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "signed" | "unsigned" => {
                let a = self.number(&vals[0], &first);
                let whole = match (name, vals.get(1)) {
                    ("wrapping_add", Some(b)) => a.plus(1, &self.number(b, &first)),
                    ("wrapping_sub", Some(b)) => a.minus(&self.number(b, &first)),
                    ("wrapping_mul", Some(b)) => {
                        let b = self.number(b, &first);
                        self.product(&a, &b)
                    }
                    _ => Some(a),
                };
                let val = self.any(ty);
                if let (Val::Int(out), Some(whole), Some(width)) = (&val, whole, ty.width()) {
                    let fits = Fact::at_least(&whole, &Sum::number(width.min()))
                        .zip(Fact::at_least(&Sum::number(width.max()), &whole))
                        .map(|(a, b)| Fact::both(a, b));
                    s.learn(
                        fits.zip(Fact::same(out, &whole))
                            .map(|(fits, same)| Fact::either(fits.not(), same)),
                    );
                }
                return Ok(val);
            }
            "u16_be" | "u16_le" | "u32_be" | "u32_le" | "u64_be" | "u64_le" => {
                let size = ty.width().map_or(0, |width| i128::from(width.bits() / 8));
                self.bytes_at(s, &vals[0], &vals[1], &Sum::number(size));
                return Ok(self.any(ty));
            }
            _ => {}
        }
        self.may_fail();
        match builtin.effect {
            Does::Nothing | Does::Prints => {}
            Does::Changes => {}
            Does::Runs => {
                let changes = self.program.of_values().clone();
                self.calls_out(s, &changes)?;
            }
            Does::Waits => {
                let changes = self.program.anything().clone();
                self.calls_out(s, &changes)?;
            }
        }
        Ok(self.any(ty))
    }

    /// Call the built-in `name`, which changes the list its first argument is.
    fn changes(&mut self, s: &mut State, name: &str, args: &[&At<Expr>], ty: &Ty) -> Go<Val> {
        let types: Vec<Ty> = args.iter().map(|arg| self.ty(arg)).collect();
        self.change(s, args[0], &args[1..], |walk, s, list, vals| {
            let one = Sum::number(1);
            let len = walk.len(list);
            let mut out = Val::Nil;
            let len = match name {
                "push" => len.plus(1, &one),
                "insert" => {
                    let i = walk.number(&vals[0], &Ty::Int);
                    walk.within_len(s, &i, &i, &len);
                    len.plus(1, &one)
                }
                "push_str" => {
                    let more = walk.str_len(&vals[0], Part::ByteLen);
                    len.plus(1, &more)
                }
                "push_bytes" | "push_all" => {
                    let more = walk.len(&vals[0]);
                    len.plus(1, &more)
                }
                "pop" | "pop_first" => {
                    let some = Fact::at_least(&len, &one);
                    walk.or_fails(s, some);
                    let which = match name {
                        "pop" => len.minus(&one),
                        _ => Some(Sum::default()),
                    };
                    out = match (list, which) {
                        (Val::Thing(t, _), Some(which)) => walk.part(*t, Part::At(which), ty),
                        _ => walk.any(ty),
                    };
                    walk.learn_rules(s, &out, ty)?;
                    len.minus(&one)
                }
                "set_be" | "set_le" => {
                    let size = types.get(2).and_then(Ty::width);
                    let size = size.map_or(0, |width| i128::from(width.bits() / 8));
                    walk.bytes_at(s, list, &vals[0], &Sum::number(size));
                    Some(len)
                }
                "set_bytes" => {
                    let size = walk.len(&vals[1]);
                    walk.bytes_at(s, list, &vals[0], &size);
                    Some(len)
                }
                _ => {
                    walk.may_fail();
                    out = walk.any(ty);
                    None
                }
            };
            Ok((len, out))
        })
    }

    /// It fails unless `bytes` has `size` bytes at `at`.
    fn bytes_at(&mut self, s: &mut State, bytes: &Val, at: &Val, size: &Sum) {
        let len = self.len(bytes);
        let at = self.number(at, &Ty::Int);
        match at.plus(1, size) {
            Some(end) => self.within_len(s, &at, &end, &len),
            None => self.may_fail(),
        }
    }

    // Maps and Sets.

    /// What says that the Map or Set `map` has `key`.
    fn has(&mut self, map: &Val, key: &Val) -> Fact {
        if self.len(map).known() == Some(0) {
            return Fact::False;
        }
        let any = |walk: &mut Self| {
            let any = walk.any(&Ty::Bool);
            walk.truth(&any)
        };
        // Of other types, `==` is the program's.
        let (Val::Thing(t, _), Val::Int(_) | Val::Thing(_, Ty::Str)) = (map, key) else {
            return any(self);
        };
        let key = (*t, format!("{key:?}"));
        if let Some(known) = self.has.get(&key) {
            return known.clone();
        }
        let has = any(self);
        if let (Fact::NotNegative(sum), Some(some)) = (&has, Fact::at_least(&self.len(map), &Sum::number(1)))
            && let Some((x, _)) = sum.terms.first()
        {
            self.unknowns.define(*x, Fact::either(has.not(), some));
        }
        self.has.insert(key, has.clone());
        has
    }

    /// Say that `map` has `key`, or has not.
    fn say_has(&mut self, map: &Val, key: &Val, has: Fact) {
        if let (Val::Thing(t, _), Val::Int(_) | Val::Thing(_, Ty::Str)) = (map, key) {
            self.has.insert((*t, format!("{key:?}")), has);
        }
    }

    /// `map` once `key` is in it.
    fn with_key(&mut self, s: &mut State, map: &Val, key: &Val) -> Val {
        let has = self.has(map, key);
        let len = self.len(map);
        let ty = self.type_of(map);
        let new = self.new_list(&ty, None);
        self.say_has(&new, key, Fact::True);
        let now = self.len(&new);
        let more = len.and(1).and_then(|more| Fact::same(&now, &more));
        if let Some((same, more)) = Fact::same(&now, &len).zip(more) {
            s.assume(Fact::either(
                Fact::both(has.clone(), same),
                Fact::both(has.not(), more),
            ));
        }
        self.may_fail();
        new
    }

    /// Call `name` if it is a method of a Map or Set that is known here:
    /// what it gives.
    fn collection(&mut self, s: &mut State, name: &str, args: &[&At<Expr>], ty: &Ty) -> Go<Option<Val>> {
        let Some((of, method)) = name.split_once('.') else {
            return Ok(None);
        };
        if of != "Map" && of != "Set" {
            return Ok(None);
        }
        let out = match method {
            "new" => return Ok(Some(self.new_list(ty, Some(Sum::default())))),
            "len" => {
                let map = self.expr(s, args[0])?;
                return Ok(Some(Val::Int(self.len(&map))));
            }
            "copy" => {
                let map = self.expr(s, args[0])?;
                let len = self.len(&map);
                self.may_fail();
                self.new_list(ty, Some(len))
            }
            "contains_key" | "contains" => {
                let vals = self.exprs(s, args)?;
                Val::Bool(Rc::new(self.has(&vals[0], &vals[1])))
            }
            "get" => {
                let vals = self.exprs(s, args)?;
                let has = self.has(&vals[0], &vals[1]);
                self.option(s, &has, ty)?
            }
            "insert" | "remove" | "clear" => {
                let (map, place) = self.place(s, args[0])?;
                let mut vals = Vec::new();
                for arg in &args[1..] {
                    vals.push(self.expr(s, arg)?);
                }
                let map_ty = self.ty(args[0]);
                let was = map.clone();
                let map = match self.is_still(s, &place, &map) {
                    true => map,
                    false => self.any(&map_ty),
                };
                let (new, out) = match method {
                    "insert" => (self.with_key(s, &map, &vals[0]), Val::Nil),
                    "clear" => (self.new_list(&map_ty, Some(Sum::default())), Val::Nil),
                    _ => {
                        let has = self.has(&map, &vals[0]);
                        let len = self.len(&map);
                        let new = self.new_list(&map_ty, None);
                        self.say_has(&new, &vals[0], Fact::False);
                        let now = self.len(&new);
                        let less = len.and(-1).and_then(|less| Fact::same(&now, &less));
                        if let Some((same, less)) = Fact::same(&now, &len).zip(less) {
                            s.assume(Fact::either(
                                Fact::both(has.clone(), less),
                                Fact::both(has.not(), same),
                            ));
                        }
                        let out = match ty {
                            Ty::Bool => Val::Bool(Rc::new(has)),
                            _ => self.option(s, &has, ty)?,
                        };
                        (new, out)
                    }
                };
                self.changed_into(s, &place, &was, new, &map_ty);
                self.breaks(s, args[0]);
                out
            }
            _ => return Ok(None),
        };
        let reads = matches!(method, "contains_key" | "contains" | "get");
        if reads && args.get(1).is_some_and(|key| is_plain(&self.ty(key))) {
            return Ok(Some(out));
        }
        // The keys' `hash` and `==`, and the `drop` of what goes.
        let changes = self.program.of(name).clone();
        self.may_fail();
        self.calls_out(s, &changes)?;
        Ok(Some(out))
    }

    /// An Option, of the type `ty`, that is a Some if `has`.
    fn option(&mut self, s: &mut State, has: &Fact, ty: &Ty) -> Go<Val> {
        let val = self.any(ty);
        let case = self.case_of(&val);
        if let Some((some, none)) =
            Fact::same(&case, &Sum::number(SOME as i128)).zip(Fact::same(&case, &Sum::number(NONE as i128)))
        {
            s.assume(Fact::either(
                Fact::both(has.clone(), some),
                Fact::both(has.not(), none),
            ));
        }
        Ok(val)
    }
}

// Loops.
impl Walk<'_, '_> {
    /// Follow a loop, for what is known after it.
    ///
    /// What a round can change is unknown at its start, so the code is
    /// followed from there once, for all rounds. To know more, there are
    /// guesses: that a number is no less than before the loop, or grows by
    /// the same each round, or that what was known of it still is. Those
    /// that are true before the loop, and true after a round if all were
    /// before it, are true in every round.
    fn rounds(&mut self, s: &mut State, over: &Over<'_>, body: &Rc<Block>) -> Go<()> {
        let mut does = self.program.scan(body, self.inside);
        match over {
            Over::While(cond) => self.program.scan_expr(cond, self.inside, &mut does),
            Over::WhileLet(_, value) => self.program.scan_expr(value, self.inside, &mut does),
            Over::Unknown(_, _, iter, _) => self.makes_items(iter, &mut does),
            _ => {}
        }
        // What takes an item from this runs its own code then.
        visit(body, false, &mut |node, _| {
            does.own.all |= matches!(node, Node::Stmt(StmtKind::Yield(_)));
        });
        let changes = self.program.of_code(&does);
        self.shows(s, &changes)?;
        let before = s.facts.len();
        let old = (self.unknowns.count(), self.things.len() as u32);
        let (whole, numbers) = self.any_round(s, &does, &changes);
        let mut head = whole.clone();
        // A round may start with what the one before left broken.
        visit(body, false, &mut |node, _| self.may_break(&mut head, node));
        if let Over::While(cond) | Over::WhileLet(_, cond) = over {
            walk_expr(cond, false, &mut |node, _| self.may_break(&mut head, node));
        }
        let around = Around {
            over,
            body,
            count: Sum::unknown(self.unknowns.new_between(Some(0), None)),
        };
        let (counts, trial) = (self.counts, self.trial);
        (self.counts, self.trial) = (false, true);
        // Or leave whole, if its invariants are true again after each round.
        let mut guesses = None;
        let mut heals = false;
        if head.broken != whole.broken {
            let mut from = whole.clone();
            let known = self.guesses(s, &whole, &around, &numbers, old)?;
            known.0.iter().for_each(|guess| from.assume(guess.clone()));
            if self.round_heals(&from, &around)? {
                head = whole;
                guesses = Some(known);
                heals = true;
            }
        }
        let guesses = match guesses {
            Some(guesses) => Ok(guesses),
            None => self.guesses(s, &head, &around, &numbers, old),
        };
        (self.counts, self.trial) = (counts, trial);
        let (guesses, grown) = guesses?;
        for guess in guesses {
            head.assume(guess);
        }
        let (ends, mut after) = self.round(&head, &around)?;
        // What the code says of itself has to be all that a round did.
        let as_told = |end: &State| {
            let broke = |object| !heals && !head.broken.contains(object);
            let same = |(name, var): (&Rc<str>, &Var)| {
                let touched = || s.vars.get(name).is_none_or(|was| was.val != var.val);
                does.assigned.contains(name)
                    || var.lent != Lent::No && touched()
                    || end.vars.get(name).is_some_and(|now| now.val == var.val)
            };
            !end.broken.iter().any(broke) && head.vars.iter().all(same)
        };
        if !ends.iter().all(as_told) {
            return Err(GaveUp);
        }
        // Past the last item, the rounds were as many as there are.
        if let (Over::Numbers(..) | Over::Items(..), Some(out)) = (over, after.first_mut())
            && out.at_end
        {
            out.at_end = false;
            let times = match over {
                Over::Numbers(_, start, end) => {
                    let goes = Fact::at_least(end, start);
                    self.follows(s, goes.as_ref()).then(|| end.minus(start)).flatten()
                }
                Over::Items(_, len, _) => Some(len.clone()),
                _ => None,
            };
            if let Some(times) = times {
                for guess in grown {
                    let fact = guess.after(self, &times);
                    out.learn(fact);
                }
            }
        }
        let ways = after.into_iter().map(|s| (s, Val::Nil)).collect();
        let outside: HashSet<Rc<str>> = s.vars.keys().cloned().collect();
        self.go_on(s, before, ways)?;
        s.vars.retain(|name, _| outside.contains(name));
        Ok(())
    }

    /// What `node` may leave broken, if it runs.
    fn may_break(&mut self, s: &mut State, node: Node<'_>) {
        match node {
            Node::Stmt(StmtKind::Assign(Target::Field(base, field), ..)) if is_self(base) => {
                self.breaks_own(s, base, field);
            }
            node => {
                let program = self.program;
                program.changed_places(&node, &mut |place| self.breaks(s, place));
            }
        }
    }

    /// `defer { cleanup }`, and the function's code after it, `body`. That can
    /// be stopped at any place, so the cleanup knows as little as a round of
    /// a loop with that code.
    fn defer(&mut self, s: &mut State, body: &Rc<Block>, cleanup: &Rc<Block>) -> Go<Val> {
        let does = self.program.scan(body, self.inside);
        let changes = self.program.of_code(&does);
        self.shows(s, &changes)?;
        let (mut stopped, _) = self.any_round(s, &does, &changes);
        visit(body, false, &mut |node, _| self.may_break(&mut stopped, node));
        let before = s.facts.len();
        let ways = self.returns(s, |walk, s| walk.block(s, body))?;
        let val = self.go_on(s, before, ways)?;
        self.block(&mut stopped, cleanup)?;
        let does = self.program.scan(cleanup, self.inside);
        let changes = self.program.of_code(&does);
        self.shows(s, &changes)?;
        (*s, _) = self.any_round(s, &does, &changes);
        visit(cleanup, false, &mut |node, _| self.may_break(s, node));
        Ok(val)
    }

    /// `within limit { body }`. That can go to the else at any place, which
    /// knows as little of it as a `defer` does.
    fn timed(
        &mut self,
        s: &mut State,
        limit: &At<Expr>,
        cleanup: Option<&At<Expr>>,
        body: &Rc<Block>,
    ) -> Go<Val> {
        self.expr(s, limit)?;
        if let Some(time) = cleanup {
            self.expr(s, time)?;
        }
        // One below 0 fails.
        self.may_fail();
        let does = self.program.scan(body, self.inside);
        let changes = self.program.of_code(&does);
        self.shows(s, &changes)?;
        let (mut stopped, _) = self.any_round(s, &does, &changes);
        visit(body, false, &mut |node, _| self.may_break(&mut stopped, node));
        if let Some(ways) = self.elses.last_mut() {
            ways.push(stopped);
        }
        self.block(s, body)
    }

    /// What the code does that makes the items of `iter`.
    fn makes_items(&self, iter: &At<Expr>, does: &mut Doing) {
        self.program.scan_expr(iter, self.inside, does);
        self.program.goes_through(iter, self.inside, does);
    }

    /// What is known at the start of any round, and each number there that a
    /// round may change: what it was before the loop, and is now.
    fn any_round(&mut self, s: &State, does: &Doing, changes: &Changes) -> (State, Vec<(Sum, Unknown)>) {
        let mut head = s.clone();
        let mut numbers: Vec<(Sum, Unknown)> = Vec::new();
        for name in &does.assigned {
            let Some(var) = s.vars.get(name) else { continue };
            let ty = var.ty.clone();
            let val = self.like(&var.val, &ty, &mut numbers);
            let lent = var.lent;
            head.vars.insert(name.clone(), Var { val, ty, lent });
        }
        self.changed(&mut head);
        head.ruled.clear();
        self.forget(&mut head, changes);
        self.touch_lists(&mut head, &does.lists, Lent::Here);
        let mut fields: Vec<_> = s.fields.iter().collect();
        fields.sort_unstable_by_key(|(key, _)| *key);
        for (key, (class, old)) in fields {
            if head.fields.contains_key(key) {
                continue;
            }
            // Its type says how big it can be.
            let own = self.things.get(key.0 as usize).cloned();
            let Some(ty) = own.and_then(|own| self.field_type(&own, &key.1)) else {
                continue;
            };
            let new = self.like(old, &ty, &mut numbers);
            head.fields.insert(key.clone(), (class.clone(), new));
        }
        let mut globals: Vec<_> = s.globals.iter().collect();
        globals.sort_unstable_by_key(|(name, _)| *name);
        for (name, old) in globals {
            if head.globals.contains_key(name) {
                continue;
            }
            let Some(global) = self.program.checker.globals().get(name) else {
                continue;
            };
            let ty = global.scheme.ty.clone();
            let new = self.like(old, &ty, &mut numbers);
            head.globals.insert(name.clone(), new);
        }
        (head, numbers)
    }

    /// Any value of the type of `old`, a `ty`. Of each number in it, and each
    /// length, note what it is in `old`.
    fn like(&mut self, old: &Val, ty: &Ty, numbers: &mut Vec<(Sum, Unknown)>) -> Val {
        match old {
            Val::Int(old) => {
                let new = self.any(ty);
                if let Val::Int(new) = &new
                    && let [(x, 1)] = new.terms[..]
                {
                    numbers.push((old.clone(), x));
                }
                new
            }
            Val::Record(fields, ty) => {
                let mut new = BTreeMap::new();
                for (name, val) in &**fields {
                    let ty = self.field_type(ty, name).unwrap_or(Ty::Nil);
                    new.insert(name.clone(), self.like(val, &ty, numbers));
                }
                Val::Record(Rc::new(new), ty.clone())
            }
            Val::Case(case, held, ty) => {
                let any = self.any(ty);
                let new = self.case_of(&any);
                if let [(x, 1)] = new.terms[..] {
                    numbers.push((case.clone(), x));
                }
                // What one that is another case would hold says nothing.
                let mut holds = BTreeMap::new();
                for (i, vals) in &**held {
                    let types = self.holds(ty, *i);
                    let each = vals.iter().zip(types.iter());
                    let each = each.map(|(val, ty)| self.like(val, ty, numbers)).collect();
                    holds.insert(*i, each);
                }
                Val::Case(new, Rc::new(holds), ty.clone())
            }
            Val::Thing(_, ty) if is_counted(ty) || *ty == Ty::Str => {
                let new = self.thing(ty);
                let len_of = |walk: &mut Self, val: &Val| match ty {
                    Ty::Str => walk.str_len(val, Part::ByteLen),
                    _ => walk.len(val),
                };
                let (was, is) = (len_of(self, old), len_of(self, &new));
                if let [(x, 1)] = is.terms[..] {
                    numbers.push((was, x));
                }
                new
            }
            _ => self.any(ty),
        }
    }

    /// Follow one round from `head`, the round `count`: the states where the
    /// next one starts, and those after the loop.
    fn round(&mut self, head: &State, around: &Around<'_>) -> Go<(Vec<State>, Vec<State>)> {
        let Around { over, body, count } = around;
        let mut s = head.clone();
        let mut done = Vec::new();
        self.loops.push(Ends::default());
        match over {
            Over::While(cond) => {
                let val = self.expr(&mut s, cond)?;
                let so = self.truth(&val);
                let mut out = s.clone();
                out.assume(so.not());
                done.push(out);
                s.assume(so);
            }
            Over::WhileLet(pattern, value) => {
                let val = self.expr(&mut s, value)?;
                let ty = self.ty(value);
                let fits = self.fits(pattern, &val, &ty);
                let mut out = s.clone();
                out.assume(fits.not());
                done.push(out);
                s.assume(fits);
                if !s.dead {
                    self.bind_all(&mut s, pattern, &val, &ty)?;
                    self.lend(&mut s, pattern, value);
                }
            }
            Over::Numbers(name, start, end) => {
                let len = self.len(&Val::Range(start.clone(), end.clone()));
                let mut out = s.clone();
                out.at_end = true;
                out.learn(Fact::same(count, &len));
                done.push(out);
                s.learn(Fact::more(&len, count));
                let val = match start.plus(1, count) {
                    Some(sum) => Val::Int(sum),
                    None => self.any(&Ty::Int),
                };
                self.bind(&mut s, name, val, Ty::Int);
            }
            Over::Items(name, len, ty) => {
                let mut out = s.clone();
                out.at_end = true;
                out.learn(Fact::same(count, len));
                done.push(out);
                s.learn(Fact::more(len, count));
                let val = self.any(ty);
                self.learn_rules(&mut s, &val, ty)?;
                let mut var = Var::new(val, ty.clone());
                var.lent = Lent::Here;
                s.vars.insert((*name).clone(), var);
            }
            Over::Unknown(name, ty, iter, within) => {
                let mut does = Doing::default();
                self.makes_items(iter, &mut does);
                self.calls_out(&mut s, &self.program.of_code(&does))?;
                done.push(s.clone());
                let val = self.any(ty);
                self.learn_rules(&mut s, &val, ty)?;
                if let Some((start, end)) = within {
                    let item = self.number(&val, ty);
                    s.learn(Fact::at_least(&item, start));
                    s.learn(Fact::more(end, &item));
                }
                self.bind(&mut s, name, val, ty.clone());
            }
        }
        if !s.dead {
            self.block(&mut s, body)?;
        }
        let ends = self.loops.pop().unwrap_or_default();
        done.extend(ends.breaks);
        let mut next = ends.nexts;
        next.push(s);
        next.retain(|s| !s.dead);
        done.retain(|s| !s.dead);
        Ok((next, done))
    }

    /// Whether the objects that a round from `head` changes have their
    /// invariants again at its end.
    fn round_heals(&mut self, head: &State, around: &Around<'_>) -> Go<bool> {
        let (exits, loops) = (self.exits.len(), self.loops.len());
        let (ends, _) = self.round(head, around)?;
        self.exits.truncate(exits);
        self.loops.truncate(loops);
        for end in &ends {
            for (_, object) in &end.broken {
                if head.broken.iter().any(|(_, known)| known == object) {
                    continue;
                }
                let ty = self.type_of(object);
                if !self.rules_hold(end, object, &ty)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Facts that are true at the start of every round, and how numbers grow
    /// in each. What there was before the loop has numbers below `unknowns` and
    /// `things`.
    fn guesses(
        &mut self,
        s: &State,
        head: &State,
        around: &Around<'_>,
        numbers: &[(Sum, Unknown)],
        (unknowns, things): (Unknown, u32),
    ) -> Go<(Vec<Fact>, Vec<Grows>)> {
        let count = &around.count;
        let exits = self.exits.len();
        let loops = self.loops.len();
        let mut guesses: Vec<Fact> = Vec::new();
        for (old, new) in numbers {
            let new = Sum::unknown(*new);
            guesses.extend(Fact::at_least(&new, old));
            guesses.extend(Fact::at_least(old, &new));
        }
        // What was known before, of what it is now.
        let mut now: HashMap<Unknown, Sum> = HashMap::default();
        for (old, new) in numbers {
            if let ([(x, 1)], 0) = (&old.terms[..], old.constant) {
                now.insert(*x, Sum::unknown(*new));
            }
        }
        let known = s.facts.iter().rev().filter(|fact| {
            let mut about = false;
            fact.unknowns(&mut |x| about |= now.contains_key(&x));
            about
        });
        guesses.extend(known.take(30).filter_map(|fact| fact.replace(&now)));
        // Whether it is from before the loop, or a part of something that is.
        let is_old = |walk: &Self, x: Unknown| {
            x < unknowns || walk.part_of.get(&x).is_some_and(|thing| *thing < things)
        };
        let (ends, _) = self.round(head, around)?;
        // A round that goes on only if `a < b` may leave `a <= b`.
        for end in &ends {
            let asked = end.facts[head.facts.len()..]
                .iter()
                .filter_map(|fact| match &**fact {
                    Fact::NotNegative(sum) => Some(sum),
                    _ => None,
                });
            let about = |sum: &&Sum| {
                let is_new = |x: Unknown| numbers.iter().any(|(_, new)| *new == x);
                sum.terms.iter().any(|(x, _)| is_new(*x))
                    && sum.terms.iter().all(|(x, _)| is_new(*x) || is_old(self, *x))
            };
            guesses.extend(
                asked
                    .filter(about)
                    .take(20)
                    .filter_map(|sum| sum.and(1).map(Fact::NotNegative)),
            );
        }
        // By how much each number grows in a round, told by what there was
        // before it if it can be.
        let told = |end: &State, sum: Sum| {
            let mut sum = sum;
            for _ in 0..4 {
                let is_known = |x: Unknown| is_old(self, x) || numbers.iter().any(|(_, new)| *new == x);
                let Some((x, _)) = sum.terms.iter().find(|(x, _)| !is_known(*x)).copied() else {
                    break;
                };
                let is = end.facts[head.facts.len()..]
                    .iter()
                    .find_map(|fact| match &**fact {
                        Fact::Zero(zero) => zero.gives(x),
                        _ => None,
                    });
                let Some(is) = is else { break };
                match sum.replace(&HashMap::from_iter([(x, is)])) {
                    Some(told) => sum = told,
                    None => break,
                }
            }
            sum
        };
        let ends = ends
            .iter()
            .map(|end| {
                let each = self.ends_of(head, end, numbers).into_iter();
                each.map(|sum| sum.map(|sum| told(end, sum))).collect()
            })
            .collect::<Vec<Vec<_>>>();
        let mut grown: Vec<Grows> = Vec::new();
        for (i, (old, new)) in numbers.iter().enumerate() {
            let by = |end: &Vec<Option<Sum>>| {
                let by = end[i].as_ref()?.minus(&Sum::unknown(*new))?;
                // Else it is not always the same.
                by.terms.iter().all(|(x, _)| is_old(self, *x)).then_some(by)
            };
            let one = |by: i128, least: bool| {
                let (now, bound) = (Sum::unknown(*new), old.plus(by, count)?);
                if least {
                    Fact::at_least(&now, &bound)
                } else {
                    Fact::at_least(&bound, &now)
                }
            };
            let Some(each) = ends.iter().map(by).collect::<Option<Vec<Sum>>>() else {
                // By one now and then, or none.
                guesses.extend([one(1, false), one(-1, true)].into_iter().flatten());
                continue;
            };
            let Some(by) = each.first() else { continue };
            if each.iter().all(|other| other == by) {
                if by.known() != Some(0) {
                    grown.push(Grows {
                        old: old.clone(),
                        now: *new,
                        by: by.clone(),
                    });
                }
                continue;
            }
            // Not always as much: at least the least, at most the most.
            let known: Option<Vec<i128>> = each.iter().map(Sum::known).collect();
            if let Some((least, most)) = known.and_then(|all| Some((*all.iter().min()?, *all.iter().max()?)))
            {
                guesses.extend([one(least, true), one(most, false)].into_iter().flatten());
            }
        }
        // What it is a multiple of, of the numbers the code divides by.
        let divided: BTreeSet<i128> = self.quotients.keys().filter_map(|(_, by)| by.known()).collect();
        let mut multiples: Vec<(Unknown, i128)> = Vec::new();
        for (old, new) in numbers {
            // Or of what it is one of at the start.
            let by_terms = old.terms.iter().fold(old.constant, |by, (_, n)| divisor(by, *n));
            let mut each: BTreeSet<i128> = divided.iter().copied().filter(|by| *by > 1).take(6).collect();
            each.extend(Some(by_terms).filter(|by| *by > 1 && !old.terms.is_empty()));
            for by in each {
                let by_known = |x: Unknown| self.quotients.contains_key(&(Sum::unknown(x), Sum::number(by)));
                let can =
                    old.constant % by == 0 && old.terms.iter().all(|(x, n)| n % by == 0 || by_known(*x));
                if can && self.is_multiple(s, old, by) {
                    multiples.push((*new, by));
                }
            }
        }
        // Those that are so at the start.
        let first_round = count.terms.first().map(|(x, _)| (*x, Sum::default()));
        let each = numbers.iter().map(|(old, new)| (*new, old.clone()));
        let start: HashMap<Unknown, Sum> = each.chain(first_round).collect();
        let mut kept: Vec<Fact> = Vec::new();
        for guess in guesses {
            if guess == Fact::True || kept.contains(&guess) {
                continue;
            }
            let at_start = guess.replace(&start);
            if self.follows(s, at_start.as_ref()) {
                kept.push(guess);
            }
        }
        // And those of them that a round keeps.
        let mut all = usize::MAX;
        for _ in 0..8 {
            let left = kept.len() + grown.len() + multiples.len();
            if left == 0 || left == all {
                break;
            }
            let mut from = head.clone();
            kept.iter().for_each(|guess| from.assume(guess.clone()));
            for guess in &grown {
                let fact = guess.after(self, count);
                from.learn(fact);
            }
            multiples
                .iter()
                .for_each(|(now, by)| from.learn(self.multiple(*now, *by)));
            let (ends, _) = self.round(&from, around)?;
            all = left;
            for end in &ends {
                let mut next: HashMap<Unknown, Sum> = HashMap::default();
                for ((_, new), sum) in numbers.iter().zip(self.ends_of(head, end, numbers)) {
                    let sum = match sum {
                        Some(sum) => sum,
                        None => Sum::unknown(self.unknowns.new_between(None, None)),
                    };
                    next.insert(*new, sum);
                }
                let more = count.and(1);
                if let (Some((x, _)), Some(more)) = (count.terms.first(), &more) {
                    next.insert(*x, more.clone());
                }
                let mut still = Vec::new();
                for guess in kept {
                    let after = guess.replace(&next);
                    if self.follows(end, after.as_ref()) {
                        still.push(guess);
                    }
                }
                kept = still;
                let mut still = Vec::new();
                for guess in grown {
                    let after = more.as_ref().and_then(|more| guess.after(self, more));
                    let now = HashMap::from_iter([(guess.now, next[&guess.now].clone())]);
                    let after = after.and_then(|after| after.replace(&now));
                    if self.follows(end, after.as_ref()) {
                        still.push(guess);
                    }
                }
                grown = still;
                multiples.retain(|(now, by)| self.is_multiple(end, &next[now], *by));
            }
        }
        self.exits.truncate(exits);
        self.loops.truncate(loops);
        if kept.len() + grown.len() + multiples.len() != all {
            return Ok((Vec::new(), Vec::new()));
        }
        for guess in &grown {
            kept.extend(guess.after(self, count));
        }
        for (now, by) in multiples {
            kept.extend(self.multiple(now, by));
        }
        Ok((kept, grown))
    }

    /// That `x` is a multiple of `by`.
    fn multiple(&mut self, x: Unknown, by: i128) -> Option<Fact> {
        let times = Sum::unknown(self.unknowns.new_between(None, None));
        Fact::same(&Sum::unknown(x), &times.times(by)?)
    }

    /// Whether `sum` is sure to be a multiple of `by`.
    fn is_multiple(&mut self, s: &State, sum: &Sum, by: i128) -> bool {
        let rest = self.divide(sum, &Sum::number(by)).map(|(_, rest)| rest);
        let whole = rest.and_then(|rest| Fact::same(&rest, &Sum::default()));
        self.follows(s, whole.as_ref())
    }

    /// What each of `numbers` is in `end`, where a round from `head` ends.
    fn ends_of(&self, head: &State, end: &State, numbers: &[(Sum, Unknown)]) -> Vec<Option<Sum>> {
        let mut found: HashMap<Unknown, Sum> = HashMap::default();
        for (name, var) in &head.vars {
            if let Some(now) = end.vars.get(name) {
                self.pair(&var.val, &now.val, &mut found);
            }
        }
        for (key, (_, val)) in &head.fields {
            if let Some((_, now)) = end.fields.get(key) {
                self.pair(val, now, &mut found);
            }
        }
        for (name, val) in &head.globals {
            if let Some(now) = end.globals.get(name) {
                self.pair(val, now, &mut found);
            }
        }
        numbers.iter().map(|(_, new)| found.get(new).cloned()).collect()
    }

    /// Note what each number that [`Walk::like`] made in `then` is in `now`.
    fn pair(&self, then: &Val, now: &Val, found: &mut HashMap<Unknown, Sum>) {
        match (then, now) {
            (Val::Int(then), Val::Int(now)) => {
                if let [(x, 1)] = then.terms[..] {
                    found.insert(x, now.clone());
                }
            }
            (Val::Record(then, _), Val::Record(now, _)) => {
                for (name, then) in &**then {
                    if let Some(now) = now.get(name) {
                        self.pair(then, now, found);
                    }
                }
            }
            (Val::Case(then, held, _), Val::Case(now, holds, _)) => {
                self.pair(&Val::Int(then.clone()), &Val::Int(now.clone()), found);
                for (i, held) in &**held {
                    // It holds nothing of this now, so it may as well be
                    // what it was.
                    let other = now.known().is_some_and(|now| now != *i as i128);
                    let vals = if other { Some(held) } else { holds.get(i) };
                    for (then, now) in held.iter().zip(vals.into_iter().flatten()) {
                        self.pair(then, now, found);
                    }
                }
            }
            (Val::Thing(then, ty), Val::Thing(now, _)) => {
                let part = if *ty == Ty::Str { Part::ByteLen } else { Part::Len };
                let len = |t: u32| self.parts.get(&(t, part.clone()));
                if let (Some(then), Some(now)) = (len(*then), len(*now)) {
                    self.pair(then, now, found);
                }
            }
            _ => {}
        }
    }
}
