//! Which functions are pure, worked out from what they do.
//!
//! A pure function changes nothing that was there before it was called,
//! does not print, wait or call another component, and calls nothing that
//! does. It may read anything (a class's `var` field, a global `var`), may
//! fail, and may change what it made itself: a function that builds a string
//! with a `StrBuilder`, or fills a `Map`, is pure. Nobody writes any of this
//! down; what needs a pure expression asks ([`Pass::must_be_pure`]), and the REPL
//! shows it after a function's type ([`Pass::function`]).
//!
//! One bit for each function would not do. `StrBuilder.push` changes the
//! builder it is given, so whether its caller is pure depends on where that
//! builder came from. So each function gets a `Summary`: what it does
//! outside, which of its arguments it changes, keeps or calls, and what its
//! result shares with them. A call applies the callee's summary to what the
//! arguments are.
//!
//! An Iter runs its code as it is read. What the code does counts where the
//! Iter is made, and a function that reads one it was passed is pure if that
//! code is.
//!
//! To know what the arguments are, the pass follows values through a
//! function's code (`Walk`). Everything that can change is a `Thing`:
//! what a parameter was given, what is inside that, what an expression makes,
//! a variable a closure can assign, or something from outside. The value of
//! an expression is the set of things it may be, and each thing has the set
//! of things it may hold. The order code runs in does not matter to it, so
//! the sets only grow, until they stop. Values that never change and hold no
//! functions (an Int, a Str, a record of them) are no things: their set is
//! empty. Where the pass cannot tell, it says that a function is not pure.
//!
//! Types make this sharper: an expression of type `List<Str>` cannot be
//! what a parameter of type `Point` was given, or in it, unless a `Point`
//! holds one (`Types`).
//!
//! It runs only when asked, over the functions the question reaches, on code
//! that has checked, with the types that the checker noted.

use crate::ast::{
    Args, At, Block, Callee, Expr, FieldsPattern, Filled, FnDef, ImplDef, LOOP_STREAM, Maker, Pattern, Piece,
    Pos, Stmt, StmtKind, Target, asks_about, loop_head,
};
use crate::builtins::{self, Does};
use crate::check::{Body, Checker, Kind, collection};
use crate::package::own_name;
use crate::types::Ty;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

/// The code of the functions defined so far, for this pass.
#[derive(Debug, Clone, Default)]
pub struct Defs {
    /// Functions and methods, by their global names.
    fns: BTreeMap<Rc<str>, Rc<FnDef>>,
    /// Traits' default methods, by trait and method: `Show.show`.
    defaults: BTreeMap<Rc<str>, Rc<FnDef>>,
}

impl Defs {
    /// Whether adding `program` can change what the functions here do: it
    /// defines one of them again, or gives a type a trait's methods.
    pub fn changed_by(&self, program: &Block) -> bool {
        program.stmts.iter().any(|stmt| match &stmt.kind {
            StmtKind::Fn(def) => def.name.as_ref().is_some_and(|name| self.fns.contains_key(name)),
            StmtKind::Impl(_) => true,
            _ => false,
        })
    }

    /// The code of them all.
    pub fn all(&self) -> impl Iterator<Item = &Rc<FnDef>> {
        self.fns.values().chain(self.defaults.values())
    }

    /// Add what `program` defines.
    pub fn add(&mut self, program: &Block) {
        // Traits first: an impl can come before its trait.
        for stmt in &program.stmts {
            if let StmtKind::Trait(def) = &stmt.kind {
                let of_trait = format!("{}.", def.name);
                self.defaults.retain(|name, _| !name.starts_with(&of_trait));
                for method in def.methods.iter().filter(|m| m.default) {
                    let name = method.def.name.clone().expect("a method has a name");
                    self.defaults.insert(name, method.def.clone());
                }
            }
        }
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Fn(def) => {
                    if let Some(name) = &def.name {
                        self.fns.insert(name.clone(), def.clone());
                    }
                }
                StmtKind::Impl(def) => self.add_impl(def),
                _ => {}
            }
        }
    }

    fn add_impl(&mut self, def: &ImplDef) {
        // Those it leaves to the trait may have had code of their own.
        for name in self.defaults.keys() {
            if let Some((of, method)) = name.split_once('.')
                && *of == *def.trait_name
            {
                self.fns.remove(&*format!("{}.{method}", def.target));
            }
        }
        for method in &def.methods {
            let name = method.name.clone().expect("a method has a name");
            self.fns.insert(name, method.clone());
        }
    }

    /// The code of the global function `name`: its own, or the default that
    /// its type's impl of `owner` left it.
    pub fn get(&self, name: &str, owner: Option<&Rc<str>>) -> Option<&Rc<FnDef>> {
        let default = || {
            let (_, method) = name.split_once('.')?;
            self.defaults.get(&*format!("{}.{method}", owner?))
        };
        self.fns.get(name).or_else(default)
    }
}

/// Why something is not pure: where, the functions it calls to get there,
/// and what the last of them does.
#[derive(Debug, Clone, PartialEq)]
pub struct Why {
    pub pos: Pos,
    calls: Vec<Rc<str>>,
    does: Rc<str>,
}

impl Why {
    fn new(pos: Pos, does: impl Into<Rc<str>>) -> Why {
        Why {
            pos,
            calls: Vec::new(),
            does: does.into(),
        }
    }

    /// Why a call of `name` at `pos` does what `self` says `name` does.
    fn through(&self, pos: Pos, name: &str) -> Why {
        let mut calls = vec![Rc::from(own_name(name))];
        // A long way there is shown by its two ends.
        match self.calls.len() {
            0..3 => calls.extend(self.calls.iter().cloned()),
            n => calls.extend([self.calls[0].clone(), self.calls[n - 1].clone()]),
        }
        Why {
            pos,
            calls,
            does: self.does.clone(),
        }
    }
}

/// `prints`, or `calls save, which calls log, which prints`.
impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for name in &self.calls {
            write!(f, "calls {name}, which ")?;
        }
        f.write_str(&self.does)
    }
}

/// What is known of a function.
#[derive(Debug, Clone, PartialEq)]
pub enum Purity {
    Pure,
    /// It is if the functions and Iters it is passed are, and the `drop` of
    /// what it is given for good.
    IfPassed,
    Not(Why),
}

/// As the REPL shows it after a function's type.
impl Purity {
    /// What most functions are.
    pub const NOT: &str = "not pure";

    pub fn brief(&self) -> &'static str {
        match self {
            Purity::Pure => "pure",
            Purity::IfPassed => "pure if its arguments are",
            Purity::Not(_) => Purity::NOT,
        }
    }
}

/// Something of a function that its callers can see.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Seen {
    /// What the argument is.
    Param(usize),
    /// Anything in it.
    Within(usize),
    /// Something that was there already.
    Outside,
    /// The global function of this name.
    Function(Rc<str>),
    /// A closure that is not pure, or changes what only it can reach.
    Closure(Rc<str>),
    /// Something the call made.
    New,
}

/// What a call of a function does, to its caller.
#[derive(Debug, Clone, Default)]
struct Summary {
    /// What it does outside its arguments, if anything.
    does: Option<Why>,
    /// The arguments it changes, or changes something in.
    changes: BTreeMap<Seen, Why>,
    /// The functions it was passed that it calls.
    calls: BTreeMap<Seen, Why>,
    /// The Iters it was passed that it asks for items, which runs their code.
    pulls: BTreeMap<Seen, Why>,
    /// Whether it ends something of a type parameter's type, which can have
    /// a `drop`. Not its callers' concern: what made or took that counted
    /// its `drop`.
    ends_any: bool,
    /// What its result may be.
    result: BTreeSet<Seen>,
    /// What the things it makes may hold, and may have as a part.
    new_holds: BTreeSet<Seen>,
    new_parts: BTreeSet<Seen>,
    /// What it puts in its arguments: into which, whether as a part, and
    /// what.
    puts: BTreeSet<(Seen, bool, Seen)>,
}

impl Summary {
    /// Whether `other` says the same, whatever the reasons.
    fn same(&self, other: &Summary) -> bool {
        self.does.is_some() == other.does.is_some()
            && self.changes.keys().eq(other.changes.keys())
            && self.calls.keys().eq(other.calls.keys())
            && self.pulls.keys().eq(other.pulls.keys())
            && self.ends_any == other.ends_any
            && self.result == other.result
            && self.new_holds == other.new_holds
            && self.new_parts == other.new_parts
            && self.puts == other.puts
    }

    /// Add what `other` says that this does not.
    fn add(&mut self, other: Summary) {
        self.does = self.does.take().or(other.does);
        for (seen, why) in other.changes {
            self.changes.entry(seen).or_insert(why);
        }
        for (seen, why) in other.calls {
            self.calls.entry(seen).or_insert(why);
        }
        for (seen, why) in other.pulls {
            self.pulls.entry(seen).or_insert(why);
        }
        self.ends_any |= other.ends_any;
        self.result.extend(other.result);
        self.new_holds.extend(other.new_holds);
        self.new_parts.extend(other.new_parts);
        self.puts.extend(other.puts);
    }

    fn purity(&self) -> Purity {
        if let Some(why) = self.does.as_ref().or(self.changes.values().next()) {
            return Purity::Not(why.clone());
        }
        match self.calls.is_empty() && self.pulls.is_empty() && !self.ends_any {
            true => Purity::Pure,
            false => Purity::IfPassed,
        }
    }
}

/// What a type can hold, itself included.
#[derive(Debug, Default)]
struct Holds {
    /// Nothing in it ever changes, and there are no functions in it.
    fixed: bool,
    /// It can hold a function, and that anything.
    functions: bool,
    /// It can hold a type parameter's type.
    any: bool,
    types: HashSet<Ty>,
    /// The resources in it.
    resources: BTreeSet<Rc<str>>,
}

/// How many types a type can hold before it counts as holding anything.
const MANY_TYPES: usize = 300;

/// What types can hold, each worked out once.
struct Types<'a> {
    checker: &'a Checker,
    known: HashMap<Ty, Rc<Holds>>,
}

impl Types<'_> {
    fn holds(&mut self, ty: &Ty) -> Rc<Holds> {
        if let Some(known) = self.known.get(ty) {
            return known.clone();
        }
        let mut holds = Holds {
            fixed: true,
            ..Holds::default()
        };
        let mut next = vec![ty.erased()];
        while let Some(ty) = next.pop() {
            if !holds.types.insert(ty.clone()) {
                continue;
            }
            match &ty {
                Ty::Nil | Ty::Bool | Ty::Int | Ty::Sized(_) | Ty::Float | Ty::Char | Ty::Str | Ty::Range => {}
                Ty::Bytes => holds.fixed = false,
                Ty::Param(_) => (holds.fixed, holds.functions, holds.any) = (false, true, true),
                Ty::List(item) => {
                    holds.fixed = false;
                    next.push((**item).clone());
                }
                Ty::Iter(..) | Ty::Fn(..) | Ty::Writer | Ty::Var(_) => {
                    (holds.fixed, holds.functions) = (false, true)
                }
                Ty::Tuple(parts) => next.extend(parts.iter().cloned()),
                Ty::Named(name, args) => match self.checker.type_info(name) {
                    Some(info) => {
                        if info.resource || !info.vars.is_empty() {
                            holds.fixed = false;
                        }
                        if info.resource {
                            holds.resources.insert(name.clone());
                        }
                        next.extend(info.body.types().map(|ty| filled(ty, args).erased()));
                    }
                    None => (holds.fixed, holds.functions) = (false, true),
                },
            }
            if holds.types.len() > MANY_TYPES {
                (holds.fixed, holds.functions) = (false, true);
                break;
            }
        }
        let holds = Rc::new(holds);
        self.known.insert(ty.clone(), holds.clone());
        holds
    }

    /// Whether the field `field` of a record, class or resource is part of
    /// it: a list, Bytes, a Map or a Set, which has no other owner.
    fn is_part(&self, ty: &str, field: &str) -> bool {
        let Some(Body::Record(fields)) = self.checker.types().get(ty).map(|info| &info.body) else {
            return false;
        };
        fields
            .iter()
            .any(|(name, ty)| **name == *field && collection(ty).is_some())
    }
}

/// `ty` with `args` for its type parameters.
pub(crate) fn filled(ty: &Ty, args: &[Ty]) -> Ty {
    let all = |tys: &[Ty]| -> Vec<Ty> { tys.iter().map(|ty| filled(ty, args)).collect() };
    match ty {
        Ty::Param(i) => args.get(*i as usize).cloned().unwrap_or(Ty::Param(*i)),
        Ty::List(item) => Ty::list(filled(item, args)),
        Ty::Iter(item, eff) => Ty::iter_eff(filled(item, args), eff.clone()),
        Ty::Tuple(parts) => Ty::tuple(all(parts)),
        Ty::Fn(params, ret, eff) => Ty::func_eff(all(params), filled(ret, args), eff.clone()),
        Ty::Named(name, held) => Ty::Named(name.clone(), all(held).into()),
        ty => ty.clone(),
    }
}

/// Answers which functions and expressions are pure, in code that has
/// checked. It keeps what it works out, so ask one for all that a check
/// needs; one is good until the checker checks another input.
pub struct Pass<'a> {
    checker: &'a Checker,
    types: Types<'a>,
    /// What is known so far. It only grows.
    summaries: BTreeMap<Rc<str>, Summary>,
    /// Who asked for each one, to look again when it grows.
    users: BTreeMap<Rc<str>, BTreeSet<Rc<str>>>,
    /// Functions to look at.
    next: VecDeque<Rc<str>>,
}

impl<'a> Pass<'a> {
    pub fn new(checker: &'a Checker) -> Pass<'a> {
        Pass {
            checker,
            types: Types {
                checker,
                known: HashMap::new(),
            },
            summaries: BTreeMap::new(),
            users: BTreeMap::new(),
            next: VecDeque::new(),
        }
    }

    /// Whether the global function `name` is pure.
    pub fn function(&mut self, name: &Rc<str>) -> Purity {
        self.ask(name, None);
        self.settle();
        self.summaries[name].purity()
    }

    /// Whether the global function `name` does nothing outside its arguments,
    /// which it can change, and calls no function they hold.
    pub fn stays_inside(&mut self, name: &Rc<str>) -> bool {
        self.ask(name, None);
        self.settle();
        let does = &self.summaries[name];
        let inside = |seen: &Seen| matches!(seen, Seen::Param(_) | Seen::Within(_));
        does.does.is_none() && does.calls.is_empty() && does.changes.keys().all(inside)
    }

    /// Whether the method `name` can change its object, or something in it.
    pub fn changes_self(&mut self, name: &Rc<str>) -> bool {
        self.ask(name, None);
        self.settle();
        let changes = &self.summaries[name].changes;
        changes.contains_key(&Seen::Param(0)) || changes.contains_key(&Seen::Within(0))
    }

    /// Fail unless `expr` is pure, with where and why. `names` are the names
    /// it can use besides the globals, with their types: a function's
    /// parameters, say. A call of a function in one of them is refused, as
    /// nothing says that one is pure.
    ///
    /// The reason reads after "it": `calls save, which prints`.
    pub fn must_be_pure(&mut self, names: &[(Rc<str>, Ty)], expr: &At<Expr>) -> Result<(), Why> {
        // First which functions it needs to know of, then with what they do.
        loop {
            let found = self.look_at(names, expr);
            if self.next.is_empty() {
                return found.map_or(Ok(()), Err);
            }
            self.settle();
        }
    }

    /// Why `expr` is not pure, by what is known so far.
    fn look_at(&mut self, names: &[(Rc<str>, Ty)], expr: &At<Expr>) -> Option<Why> {
        let mut walk = Walk::new(self, None, names.iter().map(|(_, ty)| ty.clone()).collect());
        loop {
            walk.grew = false;
            walk.scopes = vec![HashMap::new()];
            for (i, name) in names.iter().enumerate() {
                let given = Things::from([walk.thing(What::Param(i))]);
                let given = walk.fitting(given, &name.1);
                walk.define(place(name), &name.0, given);
            }
            walk.expr(expr);
            if !walk.grew {
                break;
            }
        }
        let doing = walk.doing.remove(&NO_FN).unwrap_or_default();
        let done = doing.changes.into_iter().chain(doing.calls).chain(doing.pulls);
        let mut of_given =
            done.filter(|(thing, _)| matches!(walk.things[*thing].what, What::Param(_) | What::Within(_)));
        doing.does.or_else(|| of_given.next().map(|(_, why)| why))
    }

    /// Look at a function again if one it asked about turned out to do more,
    /// until none does.
    fn settle(&mut self) {
        while let Some(name) = self.next.pop_front() {
            let found = self.look(&name);
            let known = self.summaries.entry(name.clone()).or_default();
            let mut grown = known.clone();
            grown.add(found);
            if grown.same(known) {
                continue;
            }
            *known = grown;
            for user in self.users.get(&name).into_iter().flatten() {
                if !self.next.contains(user) {
                    self.next.push_back(user.clone());
                }
            }
        }
    }

    /// What the function `name` does, by what is known so far.
    fn look(&mut self, name: &Rc<str>) -> Summary {
        let checker = self.checker;
        let Some(def) = checker.defs.get(name, checker.owner(name)) else {
            return Summary {
                does: Some(Why::new(Pos::line(1), "has no code to look at")),
                ..Summary::default()
            };
        };
        let params = match checker.recorded().fns.get(&(&**def as *const FnDef)) {
            Some(Ty::Fn(params, ..)) => params.to_vec(),
            _ => vec![Ty::Var(0); def.params.len()],
        };
        let mut walk = Walk::new(self, Some(name.clone()), params);
        loop {
            walk.grew = false;
            walk.function(def);
            if !walk.grew {
                break walk.summary(def);
            }
        }
    }

    /// The summary of `name`, for the code of `user`.
    fn ask(&mut self, name: &Rc<str>, user: Option<&Rc<str>>) -> Summary {
        if let Some(user) = user {
            self.users.entry(name.clone()).or_default().insert(user.clone());
        }
        if let Some(known) = self.summaries.get(name) {
            return known.clone();
        }
        self.summaries.insert(name.clone(), Summary::default());
        self.next.push_back(name.clone());
        Summary::default()
    }
}

/// Something that can change, or a function, in a [`Walk`]: its number.
type Thing = usize;
type Things = BTreeSet<Thing>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum What {
    /// What the function was given for this parameter.
    Param(usize),
    /// Anything in that.
    Within(usize),
    /// Something from outside: a global, or what a closure is given.
    Outside,
    /// What the expression (or statement) at this address makes; the
    /// number tells apart what one makes.
    Made(usize, u8),
    /// The function written here.
    Closure(*const FnDef),
    /// The global function of this name.
    Function(Rc<str>),
    /// A closure from elsewhere that is not pure, and what it does.
    Other(Rc<str>),
    /// The variable of this number, which a closure assigns.
    Var(usize),
}

struct Info {
    what: What,
    /// The function whose code made it, which can change it freely.
    owner: *const FnDef,
    /// What may be in it.
    holds: Things,
    /// The lists and the like that are its fields.
    parts: Things,
}

/// What the code of one function, or of a closure in it, does.
#[derive(Default)]
struct Doing {
    does: Option<Why>,
    changes: BTreeMap<Thing, Why>,
    calls: BTreeMap<Thing, Why>,
    pulls: BTreeMap<Thing, Why>,
    result: Things,
}

/// Note that code does something to `thing`, for the first reason found.
/// Whether that is new.
fn note(found: &mut BTreeMap<Thing, Why>, thing: Thing, why: &Why) -> bool {
    let new = !found.contains_key(&thing);
    found.entry(thing).or_insert_with(|| why.clone());
    new
}

struct Variable {
    value: Things,
    owner: *const FnDef,
}

/// The walk through one function's code.
struct Walk<'p, 'a> {
    pass: &'p mut Pass<'a>,
    /// The function, if it is one: an expression on its own is not.
    name: Option<Rc<str>>,
    params: Vec<Ty>,
    things: Vec<Info>,
    numbers: HashMap<What, Thing>,
    variables: Vec<Variable>,
    /// A variable's number, by where it is defined and its name.
    defined: HashMap<(usize, Rc<str>), usize>,
    scopes: Vec<HashMap<Rc<str>, usize>>,
    /// The functions around the code, innermost last.
    inside: Vec<*const FnDef>,
    /// The [`Expr::Body`]s around the code: the function each is in, and
    /// what the returns so far gave it.
    bodies: Vec<(*const FnDef, Things)>,
    doing: HashMap<*const FnDef, Doing>,
    pos: Pos,
    /// Whether anything was found since this was last false.
    grew: bool,
}

/// The function that an expression on its own is in.
const NO_FN: *const FnDef = std::ptr::null();

/// Where `node` is, as a key.
fn place<T>(node: &T) -> usize {
    node as *const T as usize
}

impl<'p, 'a> Walk<'p, 'a> {
    fn new(pass: &'p mut Pass<'a>, name: Option<Rc<str>>, params: Vec<Ty>) -> Walk<'p, 'a> {
        Walk {
            pass,
            name,
            params,
            things: Vec::new(),
            numbers: HashMap::new(),
            variables: Vec::new(),
            defined: HashMap::new(),
            scopes: Vec::new(),
            inside: Vec::new(),
            bodies: Vec::new(),
            doing: HashMap::new(),
            pos: Pos::line(1),
            grew: false,
        }
    }

    // Things.

    fn thing(&mut self, what: What) -> Thing {
        if let Some(&n) = self.numbers.get(&what) {
            return n;
        }
        let n = self.things.len();
        let owner = self.inside.last().copied().unwrap_or(NO_FN);
        self.things.push(Info {
            what: what.clone(),
            owner,
            holds: Things::new(),
            parts: Things::new(),
        });
        self.numbers.insert(what.clone(), n);
        self.grew = true;
        match what {
            What::Param(i) => {
                let within = self.thing(What::Within(i));
                self.things[n].holds.insert(within);
            }
            What::Within(_) | What::Outside => {
                self.things[n].holds.insert(n);
            }
            _ => {}
        }
        n
    }

    /// The global function `name`, as a value: it holds what it gives back,
    /// but for what it is given.
    fn function_value(&mut self, name: &Rc<str>) -> Thing {
        let what = What::Function(name.clone());
        if let Some(&known) = self.numbers.get(&what) {
            return known;
        }
        let function = self.thing(what);
        let summary = self.ask(name);
        let given = [&summary.result, &summary.new_holds, &summary.new_parts];
        for seen in given.into_iter().flatten() {
            if !matches!(seen, Seen::Param(_) | Seen::Within(_)) {
                // Its name stands for the place of the call.
                let value = self.at_call(name.as_ptr() as usize, seen, &[]);
                self.put(&Things::from([function]), &value, false);
            }
        }
        function
    }

    fn outside(&mut self) -> Things {
        Things::from([self.thing(What::Outside)])
    }

    /// Something new, made at `node`, holding `held`.
    fn made(&mut self, node: usize, which: u8, held: &Things) -> Things {
        let new = Things::from([self.thing(What::Made(node, which))]);
        self.put(&new, held, false);
        new
    }

    /// Put `value` in each of `into`: as a part of it, or not.
    fn put(&mut self, into: &Things, value: &Things, part: bool) {
        for &thing in into {
            let info = &mut self.things[thing];
            let held = if part { &mut info.parts } else { &mut info.holds };
            let before = held.len();
            held.extend(value);
            self.grew |= held.len() > before;
        }
    }

    /// What may be in `things`, but for their parts.
    fn held(&self, things: &Things) -> Things {
        things
            .iter()
            .flat_map(|&t| self.things[t].holds.clone())
            .collect()
    }

    /// `things`, and their parts.
    fn with_parts(&self, things: &Things) -> Things {
        self.reach(things, |info| vec![&info.parts])
    }

    /// `things`, and all that can be reached from them.
    fn all_in(&self, things: &Things) -> Things {
        self.reach(things, |info| vec![&info.holds, &info.parts])
    }

    fn reach(&self, things: &Things, through: impl Fn(&Info) -> Vec<&Things>) -> Things {
        let mut found = things.clone();
        let mut next: Vec<Thing> = things.iter().copied().collect();
        while let Some(thing) = next.pop() {
            for held in through(&self.things[thing]) {
                next.extend(held.iter().filter(|&&t| found.insert(t)));
            }
        }
        found
    }

    /// Those of `things` that something of type `ty` can be.
    fn fitting(&mut self, things: Things, ty: &Ty) -> Things {
        if things.is_empty() {
            return things;
        }
        let holds = self.pass.types.holds(ty);
        if holds.fixed {
            return Things::new();
        }
        if holds.functions {
            return things;
        }
        let ty = ty.erased();
        let fits = |walk: &mut Self, thing: Thing| match walk.things[thing].what {
            What::Param(i) | What::Within(i) => {
                let given = walk.pass.types.holds(&walk.params[i]);
                given.functions || given.types.contains(&ty)
            }
            _ => true,
        };
        things.into_iter().filter(|&t| fits(self, t)).collect()
    }

    // What the code does.

    fn doing(&mut self) -> &mut Doing {
        let inside = self.inside.last().copied().unwrap_or(NO_FN);
        self.doing.entry(inside).or_default()
    }

    /// The code does something that is not pure.
    fn does(&mut self, why: Why) {
        let doing = self.doing();
        if doing.does.is_none() {
            doing.does = Some(why);
            self.grew = true;
        }
    }

    /// The code changes `things`.
    fn change(&mut self, things: &Things, why: &Why) {
        for &thing in things {
            if self.things[thing].what == What::Outside {
                self.does(why.clone());
                continue;
            }
            let new = note(&mut self.doing().changes, thing, why);
            self.grew |= new;
        }
    }

    /// The code calls what is in `functions`, with `args`, for what they
    /// may give back. `why` says how, if one of them does anything.
    fn run(&mut self, node: usize, functions: &Things, args: &Things, why: &Why) -> Things {
        let mut result = self.all_in(args);
        let mut seen = functions.clone();
        let mut next: Vec<Thing> = functions.iter().copied().collect();
        while let Some(function) = next.pop() {
            match self.things[function].what.clone() {
                What::Param(i) | What::Within(i) => {
                    if self.pass.types.holds(&self.params[i].clone()).functions {
                        let new = note(&mut self.doing().calls, function, why);
                        self.grew |= new;
                        result.extend(self.all_in(&Things::from([function])));
                    }
                }
                What::Outside => {
                    self.does(why.clone());
                    result.insert(function);
                }
                What::Other(does) => {
                    let mut why = Why::new(self.pos, does);
                    why.calls.push("a function".into());
                    self.does(why);
                    result.extend(self.outside());
                }
                // One of the things a call made can be a function it was
                // given, or one it made.
                What::Made(..) => {
                    result.extend(self.all_in(&Things::from([function])));
                    let info = &self.things[function];
                    next.extend(info.holds.iter().chain(&info.parts).filter(|&&t| seen.insert(t)));
                }
                What::Closure(def) => result.extend(self.run_closure(def)),
                What::Function(name) => {
                    let (summary, pos) = (self.ask(&name), self.pos);
                    let first = summary.does.iter().chain(summary.changes.values());
                    let passed = summary.calls.values().chain(summary.pulls.values());
                    if let Some(first) = first.chain(passed).next() {
                        self.does(first.through(pos, &name));
                    }
                    result.extend(self.all_in(&Things::from([function])));
                }
                What::Var(_) => {}
            }
        }
        let new = self.made(node, 1, &result);
        result.extend(new);
        result
    }

    /// The code runs the closure `def`, which is written in it (or in a
    /// function around it): it does what that does.
    fn run_closure(&mut self, def: *const FnDef) -> Things {
        let Some(closure) = self.doing.get(&def) else {
            return Things::new();
        };
        let result = closure.result.clone();
        let (does, changes, calls, pulls) = (
            closure.does.clone(),
            closure.changes.clone(),
            closure.calls.clone(),
            closure.pulls.clone(),
        );
        if let Some(why) = does {
            self.does(why);
        }
        for (thing, why) in changes {
            self.change(&Things::from([thing]), &why);
        }
        for (thing, why) in calls {
            let new = note(&mut self.doing().calls, thing, &why);
            self.grew |= new;
        }
        for (thing, why) in pulls {
            self.pull(&Things::from([thing]), &why);
        }
        result
    }

    /// The code asks the Iters `iters` for items. What one made here (or in
    /// a function called here) does counted when it was made, so only those
    /// from elsewhere matter.
    fn pull(&mut self, iters: &Things, why: &Why) {
        for &iter in iters {
            match self.things[iter].what {
                What::Param(i) | What::Within(i) => {
                    if self.pass.types.holds(&self.params[i].clone()).functions {
                        let new = note(&mut self.doing().pulls, iter, why);
                        self.grew |= new;
                    }
                }
                What::Outside => self.does(why.clone()),
                _ => {}
            }
        }
    }

    fn ask(&mut self, name: &Rc<str>) -> Summary {
        self.pass.ask(name, self.name.as_ref())
    }

    /// A call at `node` of the global function `name`, with `args`, for
    /// what it may give back.
    fn call(&mut self, node: usize, name: &Rc<str>, args: &[Things]) -> Things {
        let summary = self.ask(name);
        let pos = self.pos;
        if let Some(why) = &summary.does {
            self.does(why.through(pos, name));
        }
        for (seen, why) in &summary.changes {
            let things = self.at_call(node, seen, args);
            self.change(&things, &why.through(pos, name));
        }
        let all: Things = args.iter().flatten().copied().collect();
        let mut result = Things::new();
        for (seen, why) in &summary.calls {
            let functions = self.at_call(node, seen, args);
            result.extend(self.run(node, &functions, &all, &why.through(pos, name)));
        }
        for (seen, why) in &summary.pulls {
            let iters = self.at_call(node, seen, args);
            self.pull(&iters, &why.through(pos, name));
        }
        for (into, part, value) in &summary.puts {
            let (into, value) = (self.at_call(node, into, args), self.at_call(node, value, args));
            self.put(&into, &value, *part);
        }
        for (held, part) in [(&summary.new_holds, false), (&summary.new_parts, true)] {
            for seen in held {
                let new = self.at_call(node, &Seen::New, args);
                let value = self.at_call(node, seen, args);
                self.put(&new, &value, part);
            }
        }
        // What the functions it calls give back can be in what it does.
        if summary.result.contains(&Seen::New) {
            let new = self.at_call(node, &Seen::New, args);
            self.put(&new, &result, false);
        }
        for seen in &summary.result {
            result.extend(self.at_call(node, seen, args));
        }
        result
    }

    /// What `seen`, of the function called at `node` with `args`, is here.
    fn at_call(&mut self, node: usize, seen: &Seen, args: &[Things]) -> Things {
        match seen {
            Seen::Param(i) => args.get(*i).map_or_else(Things::new, |arg| self.with_parts(arg)),
            Seen::Within(i) => {
                let Some(arg) = args.get(*i) else {
                    return Things::new();
                };
                let mut inner = self.held(&self.with_parts(arg));
                inner.extend(self.with_parts(arg).difference(arg));
                self.all_in(&inner)
            }
            Seen::Outside => self.outside(),
            Seen::Function(name) => Things::from([self.function_value(name)]),
            Seen::Closure(does) => Things::from([self.thing(What::Other(does.clone()))]),
            Seen::New => self.made(node, 0, &Things::new()),
        }
    }

    /// The code owns `value`, of type `ty`: when it is done with it, the
    /// `drop` of each resource in it runs.
    fn owns(&mut self, node: usize, value: &Things, ty: &Ty) {
        for resource in &self.pass.types.holds(ty).resources {
            let drop: Rc<str> = format!("{resource}.drop").into();
            if self.pass.checker.globals().contains_key(&drop) {
                self.call(node, &drop, std::slice::from_ref(value));
            }
        }
    }

    // What its callers see.

    /// Whether `thing` is `def`'s own, or a function's in it.
    fn own(&self, thing: Thing, def: *const FnDef) -> bool {
        let info = &self.things[thing];
        matches!(info.what, What::Made(..) | What::Var(_)) && info.owner == def
    }

    /// What callers see of `things`, and of all that they reach that this
    /// code made.
    fn seen(&self, things: &Things) -> BTreeSet<Seen> {
        let mut out = BTreeSet::new();
        for &thing in things {
            let seen = match &self.things[thing].what {
                What::Param(i) => Some(Seen::Param(*i)),
                What::Within(i) => Some(Seen::Within(*i)),
                What::Outside => Some(Seen::Outside),
                What::Function(name) => Some(Seen::Function(name.clone())),
                What::Other(does) => Some(Seen::Closure(does.clone())),
                What::Made(..) => Some(Seen::New),
                What::Var(_) => None,
                What::Closure(def) => {
                    let doing = self.doing.get(def);
                    let changes = doing.and_then(|d| d.changes.iter().find(|(t, _)| !self.own(**t, *def)));
                    let why = doing
                        .and_then(|d| d.does.as_ref())
                        .or(changes.map(|(_, why)| why));
                    if let Some(why) = why {
                        out.insert(Seen::Closure(why.to_string().into()));
                    }
                    Some(Seen::New)
                }
            };
            out.extend(seen);
        }
        out
    }

    /// Whether `thing` is new to the callers.
    fn is_new(&self, thing: Thing) -> bool {
        matches!(self.things[thing].what, What::Made(..) | What::Closure(_))
    }

    /// The summary of `def`, whose code this walked.
    fn summary(&mut self, def: &FnDef) -> Summary {
        let doing = self.doing.remove(&(def as *const FnDef)).unwrap_or_default();
        let mut puts = BTreeSet::new();
        // All that the callers can come to hold.
        let mut out = doing.result.clone();
        for (thing, info) in self.things.iter().enumerate() {
            let into = match info.what {
                What::Param(i) => Seen::Param(i),
                What::Within(i) => Seen::Within(i),
                _ => continue,
            };
            for (value, part) in [(&info.holds, false), (&info.parts, true)] {
                let mut value = value.clone();
                value.remove(&thing);
                out.extend(&value);
                puts.extend(self.seen(&value).into_iter().map(|v| (into.clone(), part, v)));
            }
        }
        // What is in a parameter's argument is, before anything is put there.
        puts.retain(|(into, _, value)| !matches!((into, value), (Seen::Param(i), Seen::Within(j)) if i == j));
        let new: Things = self
            .all_in(&out)
            .into_iter()
            .filter(|&t| self.is_new(t))
            .collect();
        let of_new = |held: fn(&Info) -> &Things| -> Things {
            new.iter().flat_map(|&t| held(&self.things[t]).clone()).collect()
        };
        let (holds, parts) = (of_new(|i| &i.holds), of_new(|i| &i.parts));
        // An `own` parameter's list, or a resource, is the function's now:
        // nobody else sees it change.
        let mine = |i: usize| {
            let ty = &self.params[i];
            def.params.get(i).is_some_and(|p| p.own)
                && (collection(ty).is_some()
                    || matches!(ty, Ty::Named(name, _) if self.pass.checker.type_info(name).is_some_and(|t| t.resource)))
        };
        let of_params = |found: BTreeMap<Thing, Why>| -> BTreeMap<Seen, Why> {
            let mut seen = BTreeMap::new();
            for (thing, why) in found {
                match self.things[thing].what {
                    What::Param(i) => seen.insert(Seen::Param(i), why),
                    What::Within(i) => seen.insert(Seen::Within(i), why),
                    _ => None,
                };
            }
            seen
        };
        let mut changes = of_params(doing.changes);
        changes.retain(|seen, _| !matches!(seen, Seen::Param(i) if mine(*i)));
        let ends_any = def
            .params
            .iter()
            .zip(&self.params)
            .any(|(param, ty)| param.own && self.pass.types.holds(ty).any);
        Summary {
            does: doing.does,
            changes,
            calls: of_params(doing.calls),
            pulls: of_params(doing.pulls),
            ends_any,
            result: self.seen(&doing.result),
            new_holds: self.seen(&holds),
            new_parts: self.seen(&parts),
            puts,
        }
    }

    // Names.

    /// Define `name` at `node` in the innermost scope, with `value`.
    fn define(&mut self, node: usize, name: &Rc<str>, value: Things) {
        let owner = self.inside.last().copied().unwrap_or(NO_FN);
        let next = self.variables.len();
        let n = *self.defined.entry((node, name.clone())).or_insert(next);
        if n == next {
            self.variables.push(Variable {
                value: Things::new(),
                owner,
            });
        }
        self.assign(n, value);
        self.scopes.last_mut().expect("a scope").insert(name.clone(), n);
    }

    fn assign(&mut self, variable: usize, value: Things) {
        let known = &mut self.variables[variable].value;
        let before = known.len();
        known.extend(value);
        self.grew |= known.len() > before;
    }

    fn local(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    /// The value of the local `n`. A closure that uses one of the code
    /// around it holds what is in it.
    fn read(&mut self, n: usize) -> Things {
        let Variable { value, owner } = &self.variables[n];
        let (value, owner) = (value.clone(), *owner);
        self.capture(&value, owner);
        value
    }

    /// The closures that the code is in, up to `owner`'s own code, hold
    /// `value`.
    fn capture(&mut self, value: &Things, owner: *const FnDef) {
        for def in self
            .inside
            .clone()
            .into_iter()
            .rev()
            .take_while(|def| *def != owner)
        {
            let closure = Things::from([self.thing(What::Closure(def))]);
            self.put(&closure, value, false);
        }
    }

    /// Take `value` apart as `pattern` does, naming its parts.
    fn bind(&mut self, node: usize, pattern: &Pattern, value: &Things) {
        match pattern {
            Pattern::Bind(name) => self.define(node, name, value.clone()),
            Pattern::Case(_, Some(inner)) => {
                let held = self.held(value);
                self.bind(node, inner, &held);
            }
            Pattern::Tuple(parts) => {
                let held = self.held(value);
                parts.iter().for_each(|p| self.bind(node, p, &held));
            }
            Pattern::Fields(FieldsPattern { name, fields, .. }) => {
                for (field, inner) in fields {
                    let held = match name {
                        Maker::Record(ty) => self.field(value, ty, field),
                        Maker::Case(_) => self.held(value),
                    };
                    self.bind(node, inner, &held);
                }
            }
            Pattern::Or(either) => either.iter().for_each(|p| self.bind(node, p, value)),
            _ => {}
        }
    }

    /// The field `field` of `value`, of the type `ty`.
    fn field(&self, value: &Things, ty: &str, field: &str) -> Things {
        match self.pass.types.is_part(ty, field) {
            true => self.with_parts(value),
            false => self.held(value),
        }
    }

    // Code.

    /// Walk the function `def`, whose parameters the summary is about.
    fn function(&mut self, def: &FnDef) {
        self.pos = def.pos;
        self.scopes = vec![HashMap::new()];
        self.inside = vec![def];
        for (i, param) in def.params.iter().enumerate() {
            let given = Things::from([self.thing(What::Param(i))]);
            let ty = self.params[i].clone();
            let given = self.fitting(given, &ty);
            if param.own {
                self.owns(place(param), &given, &ty);
            }
            self.define(place(param), &param.name, given);
        }
        self.body(def);
    }

    /// Walk the code of `def`, for its result.
    fn body(&mut self, def: &FnDef) {
        let value = self.block(&def.body);
        self.returns(&value);
    }

    fn returns(&mut self, value: &Things) {
        let inside = self.inside.last().copied().unwrap_or(NO_FN);
        let result = match self.bodies.last_mut() {
            Some((def, result)) if *def == inside => {
                result.extend(value);
                return;
            }
            _ => &mut self.doing().result,
        };
        let before = result.len();
        result.extend(value);
        let grew = result.len() > before;
        self.grew |= grew;
    }

    /// The closure `def`: what it may be given can come from anywhere.
    fn closure(&mut self, def: &Rc<FnDef>) -> Things {
        let closure = Things::from([self.thing(What::Closure(&**def))]);
        let (pos, inside) = (self.pos, std::mem::take(&mut self.inside));
        self.inside = inside.clone();
        self.inside.push(&**def);
        self.scopes.push(HashMap::new());
        let ty = self
            .pass
            .checker
            .recorded()
            .fns
            .get(&(&**def as *const FnDef))
            .cloned();
        for (i, param) in def.params.iter().enumerate() {
            let mut given = self.outside();
            if let Some(Ty::Fn(params, ..)) = &ty {
                given = self.fitting(given, &params[i]);
            }
            self.define(place(param), &param.name, given);
        }
        self.body(def);
        self.scopes.pop();
        self.inside = inside;
        self.pos = pos;
        // Whoever has it can get what it gives back.
        let result = self
            .doing
            .get(&(&**def as *const FnDef))
            .map(|d| d.result.clone());
        self.put(&closure, &result.unwrap_or_default(), false);
        closure
    }

    /// Walk `block` in a scope of its own, for its value.
    fn block(&mut self, block: &Block) -> Things {
        self.scopes.push(HashMap::new());
        // Its functions can be called before the line they are on.
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind
                && let Some(name) = &def.name
            {
                let closure = Things::from([self.thing(What::Closure(&**def))]);
                self.define(place(&**def), name, closure);
            }
        }
        let mut value = Things::new();
        for stmt in &block.stmts {
            value = self.stmt(stmt);
        }
        self.scopes.pop();
        value
    }

    fn stmt(&mut self, stmt: &Stmt) -> Things {
        self.pos = stmt.pos;
        let node = place(stmt);
        match &stmt.kind {
            StmtKind::Let(name, _, value, _) => {
                let value = self.expr(value);
                self.define(node, name, value);
            }
            StmtKind::Unpack(pattern, value) => {
                let value = self.expr(value);
                self.bind(node, pattern, &value);
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                let value = self.expr(value);
                self.block(otherwise);
                self.bind(node, &pattern.node, &value);
            }
            StmtKind::Fn(def) => {
                self.closure(def);
            }
            StmtKind::Assign(target, op, value) => self.assignment(target, op.is_some(), value),
            StmtKind::Return(value) => {
                if let Some(value) = value {
                    let value = self.expr(value);
                    self.returns(&value);
                }
            }
            StmtKind::Yield(value) => {
                let value = self.expr(value);
                let def = self.inside.last().copied().unwrap_or(NO_FN);
                let items = self.made(def as usize, 2, &value);
                self.returns(&items);
            }
            StmtKind::Expr(expr) => return self.expr(expr),
            StmtKind::Contract(contract) => {
                self.expr(&contract.condition);
                for (_, value) in &contract.shown {
                    self.expr(value);
                }
            }
            StmtKind::Type(_)
            | StmtKind::Trait(_)
            | StmtKind::Impl(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Test(..) => {}
        }
        Things::new()
    }

    /// `target = value`, or with `op`, `target op= value`.
    fn assignment(&mut self, target: &Target, op: bool, value: &At<Expr>) {
        let pos = self.pos;
        match target {
            Target::Var(name) => {
                let value = self.expr(value);
                self.pos = pos;
                self.assign_name(name, &value, op);
            }
            Target::Index(list, index) => {
                let into = self.expr(list);
                let mut value = self.expr(value);
                // A Map's key goes in too.
                value.extend(self.expr(index));
                self.change(&into, &changing(pos, list));
                self.put(&into, &value, false);
            }
            Target::Field(base, field) => {
                let into = self.expr(base);
                let value = self.expr(value);
                self.change(&into, &changing(pos, base));
                self.set_field(&into, base, field, &value);
            }
        }
    }

    fn assign_name(&mut self, name: &Rc<str>, value: &Things, op: bool) {
        let why = Why::new(self.pos, format!("changes {}", own_name(name)));
        let Some(n) = self.local(name) else {
            self.does(why);
            return;
        };
        if op {
            // A list in it may grow where it is.
            let held = self.held(value);
            let into = self.read(n);
            self.change(&into, &why);
            self.put(&into, &held, false);
        }
        self.assign(n, value.clone());
        // A closure changes a variable of the code around it.
        let owner = self.variables[n].owner;
        if self.inside.last() != Some(&owner) && !self.inside.is_empty() {
            let variable = self.thing(What::Var(n));
            self.things[variable].owner = owner;
            self.change(&Things::from([variable]), &why);
            self.capture(value, owner);
        }
    }

    fn set_field(&mut self, into: &Things, base: &At<Expr>, field: &str, value: &Things) {
        let part = match self.ty(base) {
            Some(Ty::Named(name, _)) => self.pass.types.is_part(&name, field),
            _ => false,
        };
        self.put(into, value, part);
    }

    fn ty(&self, expr: &Expr) -> Option<Ty> {
        let recorded: &'a crate::check::Recorded = self.pass.checker.recorded();
        recorded.exprs.get(&(expr as *const Expr)).cloned()
    }

    /// Walk `expr`, for what its value may be.
    fn expr(&mut self, expr: &At<Expr>) -> Things {
        self.pos = expr.pos;
        let value = self.value(expr);
        match self.ty(expr) {
            Some(ty) => self.fitting(value, &ty),
            None => value,
        }
    }

    /// Walk each of `exprs`, for what any of them may be.
    fn exprs<'e>(&mut self, exprs: impl IntoIterator<Item = &'e At<Expr>>) -> Things {
        exprs.into_iter().flat_map(|e| self.expr(e)).collect()
    }

    fn value(&mut self, at: &At<Expr>) -> Things {
        let expr = &at.node;
        let node = place(expr);
        match expr {
            Expr::Nil
            | Expr::Bool(_)
            | Expr::Int(..)
            | Expr::Float(_)
            | Expr::Char(..)
            | Expr::Str(_)
            | Expr::Case(_) => Things::new(),
            Expr::Var(name) => self.named(name),
            Expr::List(items, _) | Expr::Tuple(items) => {
                let held = self.exprs(items);
                self.made(node, 0, &held)
            }
            Expr::Await(e) => self.expr(e),
            Expr::Unary(_, e) => {
                self.expr(e);
                Things::new()
            }
            Expr::Binary(_, a, b) => {
                // Two lists make a new one, of the items of both.
                let both = self.exprs([&**a, &**b]);
                let items = self.held(&both);
                self.made(node, 0, &items)
            }
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Range(a, b) => {
                self.exprs([&**a, &**b]);
                Things::new()
            }
            Expr::Index(base, index) => {
                let base = self.expr(base);
                self.expr(index);
                self.held(&base)
            }
            Expr::Field(base, field) => {
                let value = self.expr(base);
                match self.ty(base) {
                    Some(Ty::Named(ty, _)) => self.field(&value, &ty, field),
                    _ => self.all_in(&value),
                }
            }
            Expr::Try(e) => {
                // A None or an Err goes back as it is.
                let value = self.expr(e);
                self.returns(&value);
                self.held(&value)
            }
            Expr::Block(block) => self.block(block),
            // What a return in it gives is its value.
            Expr::Body(block) => {
                let def = self.inside.last().copied().unwrap_or(NO_FN);
                self.bodies.push((def, Things::new()));
                let mut value = self.block(block);
                let (_, returned) = self.bodies.pop().expect("its own");
                value.extend(returned);
                value
            }
            Expr::If(cond, then, otherwise) => {
                self.expr(cond);
                let mut value = self.block(then);
                if let Some(otherwise) = otherwise {
                    value.extend(self.expr(otherwise));
                }
                value
            }
            Expr::While(cond, body) => {
                self.expr(cond);
                self.block(body);
                Things::new()
            }
            Expr::WhileLet(pattern, value, body) => {
                let value = self.expr(value);
                self.scopes.push(HashMap::new());
                self.bind(node, &pattern.node, &value);
                self.block(body);
                self.scopes.pop();
                Things::new()
            }
            Expr::For(name, iter, body, stream) => {
                let iter = match &iter.node {
                    Expr::Await(inner) => inner,
                    _ => iter,
                };
                debug_assert!(std::ptr::eq(loop_head(iter), &**iter));
                let items = self.expr(iter);
                if let Some(Ty::Iter(item, _)) = self.ty(iter) {
                    self.pos = iter.pos;
                    self.pull(
                        &items,
                        &Why::new(iter.pos, "asks an Iter for items, which could do anything"),
                    );
                    // The loop owns each item.
                    let each = self.held(&items);
                    self.owns(node, &each, &item);
                }
                self.scopes.push(HashMap::new());
                match stream.get() {
                    Some(stream) => {
                        self.define(node, &LOOP_STREAM.into(), items);
                        self.expr(stream);
                    }
                    None => {
                        let items = self.held(&items);
                        self.define(node, name, items);
                        self.block(body);
                    }
                }
                self.scopes.pop();
                Things::new()
            }
            Expr::Match(value, arms, _) => {
                let value = self.expr(value);
                let mut result = Things::new();
                for arm in arms {
                    self.scopes.push(HashMap::new());
                    self.bind(place(arm), &arm.pattern, &value);
                    if let Some(guard) = &arm.guard {
                        self.expr(guard);
                    }
                    result.extend(self.expr(&arm.body));
                    self.scopes.pop();
                }
                result
            }
            Expr::Interp(pieces) => {
                for piece in pieces {
                    if let Piece::Code(e) = piece {
                        self.expr(e);
                    }
                }
                Things::new()
            }
            Expr::Record(name, fields, base, defaults) => {
                let new = self.made(node, 0, &Things::new());
                for (field, value) in fields.iter().chain(Filled::defaults(defaults)) {
                    let value = self.expr(value);
                    let part = matches!(name, Maker::Record(ty) if self.pass.types.is_part(ty, field));
                    self.put(&new, &value, part);
                }
                if let Some(base) = base {
                    let base = self.expr(base);
                    let (held, parts) = (self.held(&base), self.with_parts(&base));
                    self.put(&new, &held, false);
                    self.put(&new, &parts, true);
                }
                self.pos = at.pos;
                if let Some(ty) = self.ty(expr) {
                    self.owns(node, &new, &ty);
                }
                new
            }
            Expr::Fn(def) => match &def.builtin {
                Some(name) => self.builtin_value(name),
                None => self.closure(def),
            },
            Expr::Call(callee, args, chosen) => {
                let chosen = chosen.borrow().clone();
                self.called(at, |walk| match (&chosen, &callee.node) {
                    (Some(f), _) => {
                        let args = walk.args(None, args);
                        walk.pos = at.pos;
                        walk.call(node, f, &args)
                    }
                    (None, Expr::Case(_)) => {
                        let held = walk.exprs(args.all());
                        walk.made(node, 0, &held)
                    }
                    (None, Expr::Var(name)) => walk.call_name(at, name, args),
                    (None, _) => {
                        let function = walk.expr(callee);
                        let args = walk.args(None, args).into_iter().flatten().collect();
                        walk.pos = at.pos;
                        walk.run(node, &function, &args, &unknown(at.pos, "a function"))
                    }
                })
            }
            // Whether an interface is there never changes while code runs.
            Expr::Method(..) if asks_about(expr).is_some() => Things::new(),
            Expr::Method(receiver, name, args, chosen) => {
                let chosen = chosen.borrow().clone();
                self.called(at, |walk| match &chosen {
                    Callee::Static(f) => {
                        let args = walk.args(None, args);
                        walk.pos = at.pos;
                        walk.call(node, f, &args)
                    }
                    Callee::Method(f) => {
                        let args = walk.args(Some(receiver), args);
                        walk.pos = at.pos;
                        walk.call(node, f, &args)
                    }
                    Callee::Trait(method) => {
                        // Any type's that has it.
                        let args = walk.args(Some(receiver), args);
                        walk.pos = at.pos;
                        let methods = walk.pass.checker.trait_methods_named(method);
                        methods.iter().flat_map(|f| walk.call(node, f, &args)).collect()
                    }
                    Callee::Builtin => {
                        let args = walk.args(Some(receiver), args);
                        walk.pos = at.pos;
                        walk.call_builtin(at, name, Some(receiver), &args)
                    }
                })
            }
        }
    }

    /// The call `at`, walked by `walk`: what it gives back is the code's,
    /// so what it does as that ends too.
    fn called(&mut self, at: &At<Expr>, walk: impl FnOnce(&mut Self) -> Things) -> Things {
        let value = walk(self);
        self.pos = at.pos;
        if let Some(ty) = self.ty(at) {
            self.owns(place(&at.node), &value, &ty);
        }
        value
    }

    fn args(&mut self, receiver: Option<&At<Expr>>, args: &Args) -> Vec<Things> {
        let all = receiver.into_iter().chain(args.all());
        all.map(|arg| self.expr(arg)).collect()
    }

    /// The value of the variable or function `name`.
    fn named(&mut self, name: &Rc<str>) -> Things {
        if let Some(n) = self.local(name) {
            return self.read(n);
        }
        match self.pass.checker.globals().get(name).map(|g| g.kind) {
            Some(Kind::Fn) => Things::from([self.function_value(name)]),
            Some(_) => self.outside(),
            None => Things::new(),
        }
    }

    /// A built-in passed on as a value.
    fn builtin_value(&mut self, name: &Rc<str>) -> Things {
        if self.local(name).is_some() || self.pass.checker.globals().contains_key(name) {
            return self.named(name);
        }
        match builtins::find(name).map(|b| b.effect) {
            Some(Does::Nothing) => Things::new(),
            _ => {
                let why: Rc<str> = own_doing(name).into();
                Things::from([self.thing(What::Other(why))])
            }
        }
    }

    /// `name(args)`, at `at`.
    fn call_name(&mut self, at: &At<Expr>, name: &Rc<str>, args: &Args) -> Things {
        let node = place(&at.node);
        let checker = self.pass.checker;
        let global = checker.globals().get(name).map(|g| g.kind);
        if self.local(name).is_some() || global.is_some_and(|kind| kind != Kind::Fn) {
            let function = self.named(name);
            let args = self.args(None, args).into_iter().flatten().collect();
            self.pos = at.pos;
            return self.run(node, &function, &args, &unknown(at.pos, own_name(name)));
        }
        if global.is_some() {
            let args = self.args(None, args);
            self.pos = at.pos;
            return self.call(node, name, &args);
        }
        if **name == *crate::module::HOST {
            self.args(None, args);
            self.does(Why::new(at.pos, "calls another component"));
            return self.outside();
        }
        if builtins::is_place_form(name, args.given.len()) {
            return self.place_form(at, &args.given);
        }
        let first = args.given.first();
        let args = self.args(None, args);
        self.pos = at.pos;
        self.call_builtin(at, name, first, &args)
    }

    /// `take(place)` or `replace(place, value)`: gives what was there.
    fn place_form(&mut self, at: &At<Expr>, args: &[At<Expr>]) -> Things {
        let old = self.expr(&args[0]);
        let value = self.exprs(&args[1..]);
        self.pos = at.pos;
        match &args[0].node {
            Expr::Var(name) => self.assign_name(name, &value, false),
            Expr::Field(base, field) => {
                let into = self.expr(base);
                self.change(&into, &changing(at.pos, base));
                self.set_field(&into, base, field, &value);
            }
            Expr::Index(base, _) => {
                let into = self.expr(base);
                self.change(&into, &changing(at.pos, base));
                self.put(&into, &value, false);
            }
            _ => {}
        }
        old
    }

    /// The call `at` of the built-in `name`, with `args`, of which `first`
    /// is the first.
    fn call_builtin(
        &mut self,
        at: &At<Expr>,
        name: &str,
        first: Option<&At<Expr>>,
        args: &[Things],
    ) -> Things {
        let node = place(&at.node);
        let none = Things::new();
        let on = args.first().unwrap_or(&none);
        let effect = builtins::find(name).map_or(Does::Prints, |b| b.effect);
        match (effect, first) {
            (Does::Nothing, _) => {}
            (Does::Changes, Some(first)) => {
                self.change(on, &changing(at.pos, first));
                for value in &args[1..] {
                    self.put(on, value, false);
                }
            }
            (Does::Runs, _) => {
                let functions = self.held(on);
                let results = self.run(
                    node,
                    &functions,
                    &none,
                    &unknown(at.pos, "the functions in a list"),
                );
                return self.made(node, 0, &results);
            }
            _ => self.does(Why::new(at.pos, own_doing(name))),
        }
        match name {
            // A copy: new, with the same items.
            "list" | "bytes" | "slice" | "sort" => {
                let items = self.held(on);
                self.made(node, 0, &items)
            }
            "pop" => self.held(on),
            // Whatever its type lets it be.
            _ => self.all_in(&args.iter().flatten().copied().collect()),
        }
    }
}

/// What a call of the built-in `name`, which is not pure, does.
fn own_doing(name: &str) -> String {
    match name {
        "print" => "prints".into(),
        "yield_now" => "lets other tasks run".into(),
        "__written" => "runs what writes the Stream".into(),
        "__stop" => "ends what writes the Stream".into(),
        _ => format!("calls {name}"),
    }
}

/// Why code that changes what `place` is, is not pure.
fn changing(pos: Pos, place: &Expr) -> Why {
    let mut root = place;
    loop {
        root = match root {
            Expr::Field(base, _) | Expr::Index(base, _) => &base.node,
            Expr::Var(name) => break Why::new(pos, format!("changes {}", own_name(name))),
            _ => break Why::new(pos, "changes something it did not make"),
        };
    }
}

/// Why code that calls `what`, a value, may not be pure.
fn unknown(pos: Pos, what: &str) -> Why {
    Why::new(pos, format!("calls {what}, which could do anything"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Outcome, Session};

    /// A session with `source` in it.
    fn session(source: &str) -> Session {
        let mut session = Session::default();
        let Outcome::Done(lines) = session.eval(source) else {
            panic!("incomplete: {source}");
        };
        assert!(!lines.iter().any(|l| l.contains("error")), "{lines:?}\n{source}");
        session
    }

    /// What `:type` says of `name`, without its type.
    fn pure(session: &mut Session, name: &str) -> String {
        let Outcome::Done(lines) = session.eval(&format!(":type {name}")) else {
            panic!("a command is complete");
        };
        let at = lines[0].find(", pure").or_else(|| lines[0].find(", not pure"));
        format!("{name} is {}", &lines[0][at.expect("its purity") + 2..])
    }

    /// Check what is said of `f` in each `(source, ...)`: what comes after
    /// "f is ".
    fn says(cases: &[(&str, &str)]) {
        let mut wrong = Vec::new();
        for (source, want) in cases {
            let got = pure(&mut session(source), "f");
            if got != format!("f is {want}") {
                wrong.push(format!("{source}\n  got  {got}\n  want f is {want}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }

    const COUNTER: &str = "class Counter { var n: Int }
fn Counter.bump(self) -> Nil { self.n += 1 }
";

    #[test]
    fn code_that_only_works_out_its_result_is_pure() {
        says(&[
            ("fn f(a: Int) -> Int { a * 2 + 1 }", "pure"),
            // It may fail, and read what can change.
            ("fn f(a: Int) -> Int { assert(a > 0, \"no\"); 10 / a }", "pure"),
            ("var n = 0\nfn f() -> Int { n }", "pure"),
            (
                "fn f(n: Int) -> Int { if n < 2 { n } else { f(n - 1) + f(n - 2) } }",
                "pure",
            ),
            // What it changes, it made.
            (
                "fn f(n: Int) -> List<Int> { var out = []; for i in 0..n { out.push(i) }; out }",
                "pure",
            ),
            (
                "fn f(s: Str) -> Str { let b = StrBuilder(); b.push(s); b.push(s); b.to_str() }",
                "pure",
            ),
            (
                "fn f(xs: List<Str>) -> Int { var m = Map(); for x in xs { m[x] = 1; m[x] += 1; m.insert(x, 3) }; m.len() }",
                "pure",
            ),
            (
                "fn f(xs: List<Int>) -> List<Int> { var ys = list(xs); ys.push(1); ys.sort() }",
                "pure",
            ),
            (
                "fn f(xs: List<Int>) -> Int { xs.iter().map(fn(x) { x * 2 }).filter(fn(x) { x > 2 }).sum() }",
                "pure",
            ),
            (
                "fn f(xs: List<Int>) -> Int { var n = 0; let add = fn(x) { n += x }; for x in xs { add(x) }; n }",
                "pure",
            ),
            (
                "fn f(b: Bytes) -> Bytes { var c = bytes(b); c[0] = 1; c }",
                "pure",
            ),
            // A list it owns is its own to change.
            ("fn f(own xs: List<Int>) -> List<Int> { xs.push(1); xs }", "pure"),
            ("fn f() -> Int { let _g = fn(x: Int) { print(x); 1 }; 2 }", "pure"),
        ]);
    }

    #[test]
    fn code_that_does_more_is_not() {
        says(&[
            ("fn f() -> Nil { print(1) }", "not pure: it prints"),
            (
                "fn a() -> Nil { print(1) }\nfn b() -> Nil { a() }\nfn f() -> Int { b(); 1 }",
                "not pure: it calls b, which calls a, which prints",
            ),
            ("var n = 0\nfn f() -> Nil { n += 1 }", "not pure: it changes n"),
            (
                "var xs = [1]\nfn f() -> Nil { xs.push(1) }",
                "not pure: it changes xs",
            ),
            (
                "fn f() -> Nil { await yield_now() }",
                "not pure: it lets other tasks run",
            ),
            (
                "fn f(xs: List<Int>) -> Int { xs.iter().map(print).count() }",
                "not pure: it calls a function, which prints",
            ),
        ]);
    }

    #[test]
    fn changes_to_what_it_is_given_count() {
        let counter = |rest: &str| -> &'static str { format!("{COUNTER}{rest}").leak() };
        says(&[
            (
                counter("fn f(c: Counter) -> Nil { c.n = 1 }"),
                "not pure: it changes c",
            ),
            (
                counter("fn f(c: Counter) -> Nil { c.bump() }"),
                "not pure: it calls Counter.bump, which changes self",
            ),
            (
                counter("fn f() -> Int { let c = Counter { n: 0 }; c.bump(); c.n }"),
                "pure",
            ),
            // Through other names, lists, records and calls.
            (
                counter("fn f(cs: List<Counter>) -> Nil { for c in cs { c.bump() } }"),
                "not pure: it calls Counter.bump, which changes self",
            ),
            (
                counter("fn f(c: Counter) -> Nil { var cs = []; cs.push(c); cs[0].n = 2 }"),
                "not pure: it changes cs",
            ),
            (
                counter(
                    "record Pair { a: Counter, b: Int }\nfn f(c: Counter) -> Nil { let p = Pair { a: c, b: 1 }; p.a.n = 2 }",
                ),
                "not pure: it changes p",
            ),
            (
                counter("fn id(c: Counter) -> Counter { c }\nfn f(c: Counter) -> Nil { id(c).n = 1 }"),
                "not pure: it changes something it did not make",
            ),
            (
                counter("fn f(c: Counter) -> Nil { var m = Map(); m.insert(1, c); m[1].n = 1 }"),
                "not pure: it changes m",
            ),
            (
                counter("fn f(c: Counter) -> Nil { let g = fn() { c.n += 1 }; g() }"),
                "not pure: it changes c",
            ),
            // What a return gives, when a contract looks at it first.
            (
                counter(
                    "fn id(c: Counter) -> Counter ensures result.n == old(c.n) { if c.n > 0 { return c }; Counter { n: c.n } }\nfn f(c: Counter) -> Nil { id(c).n = 1 }",
                ),
                "not pure: it changes something it did not make",
            ),
            (
                counter(
                    "fn f(c: Counter) -> Counter ensures result.n > 0 { let d = Counter { n: 1 }; if c.n > 0 { return d }; d.bump(); d }",
                ),
                "pure",
            ),
            // A new one put in what it made is not the one it was given.
            (
                counter("fn f(c: Counter) -> Int { let cs = [Counter { n: c.n }]; cs[0].n = 2; cs[0].n }"),
                "pure",
            ),
            // The items of a group are not the group.
            (
                "record P { k: Int, tags: List<Str> }\nfn f(ps: List<P>) -> Int { var g = Map(); for p in ps { if !g.contains_key(p.k) { g[p.k] = [] }; g[p.k].push(p.k) }; g.len() }",
                "pure",
            ),
        ]);
    }

    #[test]
    fn reading_a_stream_counts_and_writing_one_may_not() {
        says(&[
            (
                "fn f(n: Int) -> Stream<Int, Str> { for i in 0..n { yield i } }",
                "pure",
            ),
            (
                "fn f() -> Stream<Int, Str> { print(1); yield 1 }",
                "not pure: it prints",
            ),
            (
                "fn f(s: Stream<Int, Str>) -> Nil { while let Some(_) = await s.next() { } }",
                "not pure: it calls Stream.next, which runs what writes the Stream",
            ),
            // The loop owns the Stream, and drops it.
            (
                "fn count(n: Int) -> Stream<Int, Str> { for i in 0..n { yield i } }\nfn f() -> Int { var n = 0; for await _ in count(3) { n += 1 }; n }",
                "not pure: it calls Stream.drop, which ends what writes the Stream",
            ),
            (
                "fn f(own s: Stream<Int, Str>) -> Int { 1 }",
                "not pure: it calls Stream.drop, which ends what writes the Stream",
            ),
        ]);
    }

    #[test]
    fn what_a_returned_closure_gives_back_counts() {
        let counter = |rest: &str| -> &'static str { format!("{COUNTER}{rest}").leak() };
        says(&[
            (
                counter(
                    "fn mk(a: Counter) -> fn() -> Counter { fn() { a } }\nfn f(a: Counter) -> Nil { mk(a)().n = 1 }",
                ),
                "not pure: it changes something it did not make",
            ),
            (
                counter(
                    "fn mk(own xs: List<Counter>) -> fn() -> Counter { fn() { xs[0] } }\nfn f(a: Counter) -> Nil { mk([a])().n = 1 }",
                ),
                "not pure: it changes something it did not make",
            ),
        ]);
    }

    #[test]
    fn a_type_parameter_can_be_anything() {
        let counter = |rest: &str| -> &'static str { format!("{COUNTER}{rest}").leak() };
        const RUNNER: &str = "trait Runner { fn go(self) -> Nil }
record B { press: fn() -> Nil }
impl Runner for B { fn go(self) -> Nil { let g = self.press; g() } }
";
        let runner = |rest: &str| -> &'static str { format!("{RUNNER}{rest}").leak() };
        const HAS: &str = "trait Has { fn k(self) -> Counter }
record H { c: Counter }
impl Has for H { fn k(self) -> Counter { self.c } }
fn t<T: Has>(x: T) -> Nil { x.k().n = 7 }
";
        let has = |rest: &str| counter(&format!("{HAS}{rest}"));
        says(&[
            (
                runner("fn f<T: Runner>(x: T) -> Nil { x.go() }"),
                "pure if its arguments are",
            ),
            (
                runner(
                    "fn g<T: Runner>(x: T) -> Nil { x.go() }\nfn f() -> Nil { g(B { press: fn() { print(1) } }) }",
                ),
                "not pure: it prints",
            ),
            (
                has("fn f(h: H) -> Nil { t(h) }"),
                "not pure: it calls t, which changes something it did not make",
            ),
            (
                has("fn f<T: Has>(x: T) -> Nil { x.k().n = 7 }"),
                "not pure: it changes something it did not make",
            ),
            (
                counter(
                    "fn g<T>(x: T, g: fn(T) -> Counter) -> Nil { (await g(x)).n = 1 }\nfn id(c: Counter) -> Counter { c }\nfn f(c: Counter) -> Nil { g(c, id) }",
                ),
                "not pure: it calls g, which changes something it did not make",
            ),
            // It ends what it is given for good, which can have a drop.
            (
                "fn f<T>(own x: T) -> Nil { drop(x) }",
                "pure if its arguments are",
            ),
            // Its caller has nothing to do with that, but for what it made.
            (
                "fn eat<T>(own x: T) -> Nil { drop(x) }\nfn f(n: Int) -> Nil { eat(n) }",
                "pure",
            ),
            (
                "resource R { n: Int }\nfn R.drop(self) { print(self.n) }\nfn eat<T>(own x: T) -> Nil { drop(x) }\nfn f() -> Nil { eat(R { n: 1 }) }",
                "not pure: it calls R.drop, which prints",
            ),
        ]);
    }

    #[test]
    fn an_iter_it_is_passed_runs_as_it_is_read() {
        says(&[
            (
                "fn f(xs: Iter<Int>) -> Int { var n = 0; for await x in xs { n += x }; n }",
                "pure if its arguments are",
            ),
            (
                "fn f(xs: Iter<Int>) -> Int { await xs.sum() }",
                "pure if its arguments are",
            ),
            // It reads one through another.
            (
                "fn g(xs: Iter<Int>) -> Int { await xs.sum() }\nfn f(xs: Iter<Int>) -> Int { await g(xs.map(fn(x) { x + 1 })) }",
                "pure if its arguments are",
            ),
            // Making the Iter counts what it does.
            (
                "fn pr() -> Iter<Int> { print(1); yield 1 }\nfn f() -> Int { pr().sum() }",
                "not pure: it calls pr, which prints",
            ),
            // Nothing runs to read a list's.
            ("fn f<T>(xs: List<T>) -> Int { xs.iter().count() }", "pure"),
            ("fn f(gs: List<fn() -> Int>) -> Int { gs.iter().count() }", "pure"),
            // The loop ends each resource.
            (
                "resource R { n: Int }\nfn R.drop(self) { print(self.n) }\nfn f(rs: Iter<R>) -> Int { var n = 0; for await r in rs { n += r.n }; n }",
                "not pure: it calls R.drop, which prints",
            ),
        ]);
    }

    #[test]
    fn an_impl_can_come_before_its_trait() {
        let mut session = session(
            "record P { x: Int }\ntrait T { fn a(self) -> Int }\nimpl T for P { fn a(self) -> Int { 2 } }\nfn f(p: P) -> Int { p.a() }",
        );
        assert_eq!(pure(&mut session, "f"), "f is pure");
        session.eval("impl T for P { }\ntrait T { fn a(self) -> Int { print(1); 1 } }");
        assert_eq!(
            pure(&mut session, "f"),
            "f is not pure: it calls P.a, which prints"
        );
    }

    #[test]
    fn functions_it_is_passed_decide() {
        says(&[
            (
                "fn f(g: fn(Int) -> Int) -> Int { await g(1) }",
                "pure if its arguments are",
            ),
            (
                "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn f() -> Int { a(fn(x) { x + 1 }) }",
                "pure",
            ),
            (
                "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn f() -> Int { a(fn(x) { print(x); x }) }",
                "not pure: it prints",
            ),
            (
                "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn b(x: Int) -> Int { x }\nfn f() -> Int { a(b) }",
                "pure",
            ),
            (
                "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn b(x: Int) -> Int { print(x); x }\nfn f() -> Int { a(b) }",
                "not pure: it calls b, which prints",
            ),
            (
                "fn mk(g: fn() -> Nil) -> fn() -> Nil { fn() { await g() } }\nfn f(g: fn() -> Nil) -> Nil { await mk(g)() }",
                "pure if its arguments are",
            ),
            // One made by a function that is itself passed on.
            (
                "fn make() -> fn() -> Nil { fn() { print(1) } }\nfn run(m: fn() -> fn() -> Nil) -> Nil { let g = await m(); await g() }\nfn f() -> Nil { run(make) }",
                "not pure: it calls a function, which prints",
            ),
            // One kept in an object, and called by its method.
            (
                "class Button { var press: fn() -> Nil }\nfn Button.click(self) -> Nil { let g = self.press; g() }\nfn f() -> Nil { let b = Button { press: fn() { } }; b.press = fn() { print(1) }; b.click() }",
                "not pure: it prints",
            ),
            // Functions made elsewhere.
            (
                "fn make() -> fn() -> Int { fn() { 1 } }\nfn f() -> Int { make()() }",
                "pure",
            ),
            (
                "fn make() -> fn() -> Nil { fn() { print(1) } }\nfn f() -> Nil { make()() }",
                "not pure: it calls a function, which prints",
            ),
            (
                "fn wrap(g: fn() -> Int) -> fn() -> Int { fn() { await g() } }\nfn f(h: fn() -> Int) -> Int { await wrap(h)() }",
                "pure if its arguments are",
            ),
        ]);
    }

    #[test]
    fn traits_and_drops_count() {
        let shout = "trait Shout {
    fn shout(self) -> Int
    fn twice(self) -> Int { self.shout() + self.shout() } }
record A { x: Int }
record B { x: Int }
impl Shout for A { fn shout(self) -> Int { self.x } }
fn f<T: Shout>(x: T) -> Int { x.twice() }
";
        says(&[
            (shout, "pure"),
            // Any type can come.
            (
                format!("{shout}impl Shout for B {{ fn shout(self) -> Int {{ print(1); 1 }} }}").leak(),
                "not pure: it calls A.twice, which calls B.shout, which prints",
            ),
            // A resource's drop runs at the end of its owner.
            (
                "resource File { n: Int }\nfn File.drop(self) { print(self.n) }\nfn f() -> Int { let a = File { n: 1 }; a.n }",
                "not pure: it calls File.drop, which prints",
            ),
            (
                "resource File { n: Int }\nfn File.drop(self) { print(self.n) }\nfn f(own a: File) -> Int { a.n }",
                "not pure: it calls File.drop, which prints",
            ),
            (
                "resource File { n: Int }\nfn File.drop(self) { print(self.n) }\nfn f(a: File) -> Int { a.n }",
                "pure",
            ),
        ]);
    }

    #[test]
    fn defining_a_function_again_changes_its_callers() {
        let mut session = session("fn a() -> Int { 1 }\nfn f() -> Int { a() }");
        assert_eq!(pure(&mut session, "f"), "f is pure");
        session.eval("fn a() -> Int { print(1); 1 }");
        assert_eq!(pure(&mut session, "f"), "f is not pure: it calls a, which prints");
        // An input that fails defines nothing.
        session.eval("fn a() -> Int { 1 }\n1 / 0");
        assert_eq!(pure(&mut session, "f"), "f is not pure: it calls a, which prints");
    }

    /// Which functions of the prelude are not pure: a change to it, or to
    /// this pass, shows here.
    #[test]
    fn the_repl_shows_it_after_the_type() {
        let mut session = session("var n = 0");
        let mut says = |input: &str| match session.eval(input) {
            Outcome::Done(lines) => lines[0].clone(),
            Outcome::Incomplete => panic!("incomplete: {input}"),
        };
        assert_eq!(
            says("fn twice(x: Int) -> Int { x * 2 }"),
            "twice : fn(Int) -> Int, pure"
        );
        assert_eq!(says("fn count() -> Nil { n += 1 }"), "count : fn(), not pure");
        assert_eq!(
            says("fn run(g: fn(Int) -> Int) -> Int { await g(n) }"),
            "run : fn(fn(Int) -> Int) -> Int, pure if its arguments are"
        );
        assert_eq!(
            says("fn wait() -> Nil { await yield_now() }"),
            "wait : fn(), suspends, not pure"
        );
        assert_eq!(says("twice"), "fn twice(x) : fn(Int) -> Int, pure");
        assert_eq!(says(":type twice"), "fn(Int) -> Int, pure");
        assert_eq!(says(":type count"), "fn(), not pure: it changes n");
        assert_eq!(says(":defs"), "count : fn(), not pure");
        // Only a function defined with `fn` has it.
        assert_eq!(says("let f = fn(x: Int) { x }"), "f : fn(Int) -> Int");
    }

    #[test]
    fn the_prelude() {
        let mut session = session("1");
        let block = crate::parser::parse(crate::session::PRELUDE).unwrap();
        let mut found = Vec::new();
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                let line = pure(&mut session, def.name.as_ref().unwrap());
                if !line.ends_with("is pure") {
                    found.push(line);
                }
            }
        }
        let want = "\
List.sort_by is pure if its arguments are
Iter.map is pure if its arguments are
Iter.filter is pure if its arguments are
Iter.take is pure if its arguments are
Iter.skip is pure if its arguments are
Iter.chunks is pure if its arguments are
Iter.enumerate is pure if its arguments are
Iter.zip is pure if its arguments are
Iter.reduce is pure if its arguments are
Iter.sum is pure if its arguments are
Iter.count is pure if its arguments are
Iter.find is pure if its arguments are
Iter.any is pure if its arguments are
Iter.all is pure if its arguments are
Iter.to_list is pure if its arguments are
Map.from is pure if its arguments are
Map.insert is not pure: it changes self
Map.remove is not pure: it changes self
Map.clear is not pure: it changes self
Map.place is not pure: it changes self
Map.rebuild is not pure: it changes self
Set.from is pure if its arguments are
Set.insert is not pure: it calls Map.insert, which changes self
Set.remove is not pure: it calls Map.remove, which changes self
Set.clear is not pure: it calls Map.clear, which changes self
Stream.next is not pure: it runs what writes the Stream
Stream.drop is not pure: it ends what writes the Stream
Option.map is pure if its arguments are
Option.and_then is pure if its arguments are
Option.ok_or is pure if its arguments are
Option.expect is pure if its arguments are
Result.expect is pure if its arguments are
Result.ok is pure if its arguments are
Result.map is pure if its arguments are
Result.map_err is pure if its arguments are
Result.and_then is pure if its arguments are
StrBuilder.push is not pure: it changes self
StrBuilder.push_char is not pure: it changes self";
        assert_eq!(found.join("\n"), want);
    }

    /// Expressions with the names `c`, a Counter, and `g`, a function.
    #[test]
    fn expressions_on_their_own() {
        let program = "class Counter { var n: Int }
fn Counter.bump(self) -> Int { self.n += 1; self.n }
fn Counter.twice(self) -> Int { self.n * 2 }
fn made() -> Int { let c = Counter { n: 1 }; c.bump() }
fn f(c: Counter, g: fn() -> Int) -> Int {
    let _a = c.twice() > 0
    let _b = made() == 2
    let _c = c.bump() > 0
    let _d = await g() > 0
    let _e = [1, 2].iter().map(fn(x) { x * c.n }).sum() > 0
    1
}";
        let mut checker = Checker::default();
        checker
            .check_program(&crate::parser::parse(crate::session::PRELUDE).unwrap())
            .unwrap();
        let block = crate::parser::parse(program).unwrap();
        checker.check_program(&block).unwrap();
        let StmtKind::Fn(def) = &block.stmts.last().unwrap().kind else {
            panic!("f is a function");
        };
        let Some(Ty::Fn(params, ..)) = checker.recorded().fns.get(&(&**def as *const FnDef)) else {
            panic!("f has a type");
        };
        let names: Vec<(Rc<str>, Ty)> = def
            .params
            .iter()
            .map(|p| p.name.clone())
            .zip(params.iter().cloned())
            .collect();
        let mut pass = Pass::new(&checker);
        let found: Vec<Option<(u32, String)>> = def.body.stmts[..5]
            .iter()
            .map(|stmt| match &stmt.kind {
                StmtKind::Let(_, _, value, _) => pass.must_be_pure(&names, value),
                _ => panic!("a let"),
            })
            .map(|found| found.err().map(|why| (why.pos.line, why.to_string())))
            .collect();
        let because = |line, why: &str| Some((line, why.to_string()));
        assert_eq!(
            found,
            [
                None,
                None,
                because(8, "calls Counter.bump, which changes self"),
                because(9, "calls g, which could do anything"),
                None,
            ]
        );
    }
}
