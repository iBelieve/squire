//! Property tests: a function that says what is true of it is tried with
//! made-up arguments, in `squire test`, with no test written for it.
//!
//! ```text
//! fn middle(low: Int, high: Int) -> Int
//!     requires low <= high
//!     ensures low <= result && result <= high
//! { (low + high) / 2 + 1 }
//! ```
//!
//! fails, and the arguments it fails with are made as small as they get:
//!
//! ```text
//! FAIL  :1: middle(low: 0, high: 0)
//!       middle ensures low <= result && result <= high, but low is 0 and result is 1 and high is 0
//!       in middle, :1
//!       to keep it as a test: test "middle" { let _ = middle(low: 0, high: 0) }
//! ```
//!
//! What is tried is each function with a `requires`, `ensures` or
//! `symmetric`, or that takes or gives something of a type with rules (a
//! `where` or an `invariant`), if
//!
//! - it does nothing outside its arguments ([`Checker::stays_inside`]), so that
//!   calling it a few hundred times is harmless, and
//! - its arguments can be made up. A function, a Stream or a resource cannot;
//!   a class's object can if the class has an `invariant`, which says which
//!   there are, or a `new`.
//!
//! Arguments that break what it `requires` are left out. Those that are left
//! must not make it fail, in any way: not its own `ensures`, nor what
//! another function that it calls requires, nor an index out of range.
//! Numbers that overflow are the exception, as is running into a limit of
//! the interpreter's.
//!
//! The arguments are the same each time, so a test that passed goes on to
//! pass until the code changes. They are mostly small, and lean towards the
//! numbers and texts that the function's own code and contracts have.

use crate::ast::{Expr, FnDef, Holds, Node, StmtKind, walk};
use crate::check::{Body, Checker, STREAM, TypeInfo, replace_params};
use crate::front::values::{Tag, Writer};
use crate::front::wire::{Called, Failure};
use crate::package::own_name;
use crate::rules::{self, Fixed, KEEPER};
use crate::testing::{Suite, is_limit};
use crate::types::{Ty, Width};
use crate::value::{Value, float_text, quote, quote_char};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

/// How many calls to try, of how many made-up at most, and how much they
/// may do in all, in the interpreter's steps.
const CALLS: usize = 200;
const TRIES: usize = 2_000;
const STEPS: u64 = 2_000_000;
/// How much one call may do.
const CALL_STEPS: u64 = 100_000;
/// How many smaller versions of a call that fails to try.
const SMALLER: usize = 5_000;
const SMALLER_STEPS: u64 = 10_000_000;
/// How often to make up a value of a type with rules until one keeps them,
/// before taking one from the type's stock.
const RULED: usize = 5;
/// How many values of a type with rules to have in stock, after how many
/// tries and steps at most.
const STOCK: usize = 30;
const STOCK_TRIES: usize = 20_000;
const STOCK_STEPS: u64 = 4_000_000;
/// What a call costs, however little it does, and what a made-up value does.
const CALL_COSTS: u64 = 50;
const MADE_COSTS: u64 = 10;
/// How deep a made-up value can be.
const DEEPEST: usize = 5;

/// The errors of what is no fault of the function's.
const NO_FAULT: [&str; 6] = [
    "overflow",
    "does not fit in ",
    " has no value yet",
    "a test cannot call ",
    "todo: ",
    "can hold at most ",
];

/// Whether `error` is no fault of the function's that was tried. One that the
/// program words itself, or a text in one, says nothing of that.
fn no_fault(error: &Failure) -> bool {
    let own = error.message.split('"').next().unwrap_or_default();
    let known = NO_FAULT.iter().any(|text| own.contains(text)) || is_limit(own);
    // `List.repeat` asserts it.
    let asserted = own.starts_with("assert: ") && !own.starts_with("assert: lists can hold at most ");
    known && !error.contract && !asserted
}

/// A function to try.
pub struct Property {
    pub def: Rc<FnDef>,
    name: Rc<str>,
    /// Its parameters' types, with Int for its type parameters.
    params: Vec<Ty>,
    /// Whether its result can be compared with another.
    compares: bool,
}

/// What came of trying a function.
#[derive(Debug, Clone, PartialEq)]
pub enum Tried {
    /// It held for so many calls.
    Held(usize),
    /// No made-up arguments were what it requires.
    NoCall,
    Broken(Broken),
}

/// A call that breaks what a function says.
#[derive(Debug, Clone, PartialEq)]
pub struct Broken {
    /// The call, as code: `middle(low: 0, high: 0)`.
    pub call: String,
    pub message: String,
    pub within: Vec<(String, Option<u32>)>,
    /// A test that fails as the call does.
    pub test: String,
}

/// A made-up value: it can be made again, made smaller, and written as code.
#[derive(Debug, Clone, PartialEq)]
enum Made {
    Nil,
    Bool(bool),
    Int(Width, i128),
    Float(f64),
    Char(char),
    Str(String),
    Bytes(Vec<u8>),
    Range(i64, i64),
    List(Vec<Made>),
    Tuple(Vec<Made>),
    Secret(Box<Made>),
    /// A record, or a class's object, by its fields.
    Fields {
        name: Rc<str>,
        class: bool,
        fields: Vec<(Rc<str>, Made)>,
    },
    /// A class's object, by its `new`.
    New(Rc<str>, Vec<(Rc<str>, Made)>),
    /// An enum's case, and the value or the fields it holds.
    Case(Rc<str>, Rc<str>, Vec<Made>),
    CaseFields(Rc<str>, Rc<str>, Vec<(Rc<str>, Made)>),
    /// One of a type with a `where`, of its base type.
    Refined(Rc<str>, Box<Made>),
}

/// What a call did.
enum Did {
    Gave,
    /// It broke what the function requires, or failed in a way that is no
    /// fault of its.
    Nothing,
    Broke(Failure),
}

/// Numbers that look random, and are the same each time.
struct Random(u64);

impl Random {
    fn of(name: &str) -> Random {
        let hash = |seed: u64, byte: u8| (seed ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        Random(name.bytes().fold(0xcbf2_9ce4_8422_2325, hash) | 1)
    }

    /// One below `end`.
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % end.max(1) as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> Option<&'a T> {
        from.get(self.below(from.len()))
    }
}

/// Values that a function's code and contracts have, to try it with.
#[derive(Default)]
struct Hints {
    ints: Vec<i128>,
    chars: Vec<char>,
    texts: Vec<String>,
}

impl Hints {
    /// Add those in `def`, in the globals it names, and in the functions it
    /// calls, `deep` calls down.
    fn read(&mut self, def: &FnDef, runner: &Runner, deep: usize) {
        walk(&def.body, true, &mut |node, _| {
            let Node::Expr(expr) = node else { return };
            match expr {
                Expr::Int(n, _) => self.ints.push(*n),
                Expr::Char(c, _) => self.chars.push(*c),
                Expr::Str(s) if s.len() <= 64 => self.texts.push(s.to_string()),
                Expr::Var(name) => match runner.checker.part.value(name) {
                    Some(Value::Str(s)) if s.len() <= 64 => self.texts.push(s.to_string()),
                    Some(Value::Int(_, n)) => self.ints.push(n),
                    Some(_) => {}
                    None if deep > 0 => {
                        if let Some(def) = runner.checker.defs.get(name, None) {
                            self.read(def, runner, deep - 1);
                        }
                    }
                    None => {}
                },
                _ => {}
            }
        });
    }
}

/// Runs the code that is tried.
struct Runner<'a> {
    checker: &'a Checker,
    /// The steps it took so far.
    spent: Cell<u64>,
    /// Values of types with rules, by the type.
    stock: RefCell<HashMap<String, Rc<Vec<Made>>>>,
}

impl Runner<'_> {
    fn call(&self, name: &str, args: &[&Made]) -> Called {
        let mut writer = Writer::new(args.len());
        args.iter().for_each(|made| made.write(&mut writer));
        let called = self.checker.part.call(name, &writer.0);
        self.pay(called.steps as u64 + CALL_COSTS);
        called
    }

    fn pay(&self, steps: u64) {
        self.spent.set(self.spent.get() + steps);
    }

    /// Some values of the type `name` with `args`, which has rules. They are
    /// the same whichever function they are for.
    fn stock(&self, name: &Rc<str>, args: &[Ty]) -> Rc<Vec<Made>> {
        let ty = format!("{name} {args:?}");
        if let Some(stock) = self.stock.borrow().get(&ty) {
            return stock.clone();
        }
        // One that holds itself has none to put in it yet.
        self.stock.borrow_mut().insert(ty.clone(), Rc::default());
        let mut maker = Maker::new(self, name);
        let info = &self.checker.types()[name];
        if let Some(rules) = &info.rules {
            maker.hints.read(rules, self, 2);
        }
        let end = self.spent.get() + STOCK_STEPS;
        let mut stock = Vec::new();
        for _ in 0..STOCK_TRIES {
            maker.used.clear();
            let made = maker.ruled(name, info, args, 0);
            stock.extend(made.filter(|made| !stock.contains(made)));
            if stock.len() == STOCK || self.spent.get() > end {
                break;
            }
        }
        let stock = Rc::new(stock);
        self.stock.borrow_mut().insert(ty, stock.clone());
        stock
    }
}

/// What can be made up of the types a checker knows.
struct Kinds<'a>(&'a Checker);

impl Kinds<'_> {
    fn info(&self, name: &str) -> Option<&TypeInfo> {
        self.0.types().get(name)
    }

    /// The `new` of the class `name`, with the types it takes for `args`.
    fn new_of(&self, name: &str, args: &[Ty]) -> Option<(Rc<FnDef>, Vec<Ty>)> {
        let new: Rc<str> = format!("{name}.new").into();
        let scheme = &self.0.globals().get(&new)?.scheme;
        let Ty::Fn(params, ret, _) = &scheme.ty else {
            return None;
        };
        // Its type parameters are the class's, in the same order.
        let Ty::Named(made, held) = &**ret else {
            return None;
        };
        let same = held.iter().enumerate().all(|(i, ty)| *ty == Ty::Param(i as u32));
        let def = self.0.defs.get(&new, None)?;
        (**made == *name && same && scheme.params.len() == args.len()).then(|| {
            (
                def.clone(),
                params.iter().map(|ty| replace_params(ty, args)).collect(),
            )
        })
    }

    /// Whether values of `ty` can be made up. `inside` are the types it is
    /// in: one that holds itself can be if another of its cases does not.
    fn can_make(&self, ty: &Ty, inside: &mut Vec<Rc<str>>) -> bool {
        let (name, args) = match ty {
            Ty::Iter(..) | Ty::Writer | Ty::Started | Ty::Fn(..) | Ty::Var(_) | Ty::Param(_) => return false,
            Ty::List(item) => return self.can_make(item, inside),
            Ty::Tuple(parts) => return parts.iter().all(|ty| self.can_make(ty, inside)),
            Ty::Named(name, args) => (name, args),
            _ => return true,
        };
        if inside.contains(name) {
            return true;
        }
        let Some(info) = self.info(name) else {
            return false;
        };
        if info.resource || **name == *STREAM {
            return false;
        }
        inside.push(name.clone());
        let can = if info.class && info.rules.is_none() {
            let new: Rc<str> = format!("{name}.new").into();
            self.new_of(name, args).is_some_and(|(_, params)| {
                self.0.stays_inside(&new) && params.iter().all(|ty| self.can_make(ty, inside))
            })
        } else {
            info.body
                .types()
                .all(|ty| self.can_make(&replace_params(ty, args), inside))
        };
        inside.pop();
        can
    }

    /// Whether `is` is true of the type of `ty` or of one that it can hold.
    fn any(&self, ty: &Ty, is: &impl Fn(&TypeInfo) -> bool, seen: &mut BTreeSet<Rc<str>>) -> bool {
        match ty {
            Ty::List(item) | Ty::Iter(item, _) => self.any(item, is, seen),
            Ty::Tuple(parts) => parts.iter().any(|ty| self.any(ty, is, seen)),
            Ty::Named(name, args) => {
                args.iter().any(|ty| self.any(ty, is, seen))
                    || seen.insert(name.clone())
                        && self.info(name).is_some_and(|info| {
                            is(info) || info.body.types().any(|ty| self.any(ty, is, seen))
                        })
            }
            _ => false,
        }
    }
}

/// The functions of `suite` to try, in the order they are in.
pub fn properties(suite: &Suite) -> Vec<Property> {
    let checker = suite.checker();
    let mut found: Vec<Property> = Vec::new();
    for stmt in &suite.file().stmts {
        let defs: Vec<&Rc<FnDef>> = match &stmt.kind {
            StmtKind::Fn(def) => vec![def],
            StmtKind::Impl(def) => def.methods.iter().collect(),
            _ => continue,
        };
        let own = defs
            .into_iter()
            .filter(|def| suite.source().is_own(def.pos.line) && !def.is_check() && !def.is_comptime_copy());
        found.extend(own.filter_map(|def| property(checker, def)));
    }
    found.sort_by_key(|property| (property.def.pos.line, property.def.pos.col));
    found
}

/// `def`, if it says something of itself that can be tried.
fn property(checker: &Checker, def: &Rc<FnDef>) -> Option<Property> {
    let kinds = Kinds(checker);
    let name = def.name.as_ref()?;
    let scheme = &checker.globals().get(name)?.scheme;
    let Ty::Fn(params, ret, _) = &scheme.ty else {
        return None;
    };
    // An Int has these.
    let plain = |bound: &Rc<str>| matches!(&**bound, "Eq" | "Ord" | "Hash");
    if !def.requires.is_empty() || !scheme.bounds.iter().all(|b| b.iter().all(plain)) {
        return None;
    }
    let ints = vec![Ty::Int; scheme.params.len()];
    let params: Vec<Ty> = params.iter().map(|ty| replace_params(ty, &ints)).collect();
    let ruled = |ty: &Ty| kinds.any(ty, &|info| info.rules.is_some(), &mut BTreeSet::new());
    let says = rules::rules(def).next().is_some()
        || !def.symmetric.is_empty()
        || params.iter().any(ruled)
        || ruled(ret);
    if params.is_empty() || !says || !checker.stays_inside(name) {
        return None;
    }
    if !params.iter().all(|ty| kinds.can_make(ty, &mut Vec::new())) {
        return None;
    }
    // An object is only equal to itself.
    let compares = !kinds.any(ret, &|info| info.class, &mut BTreeSet::new());
    Some(Property {
        def: def.clone(),
        name: name.clone(),
        params,
        compares,
    })
}

impl Property {
    /// Its function's name, as its file calls it.
    pub fn name(&self) -> &str {
        own_name(&self.name)
    }
}

impl Made {
    /// Write the value, to call a function with it.
    fn write(&self, to: &mut Writer) {
        let fields = |to: &mut Writer, fields: &[(Rc<str>, Made)]| {
            to.number(fields.len());
            for (name, made) in fields {
                to.text(name);
                made.write(to);
            }
        };
        match self {
            Made::Nil => to.nil(),
            Made::Bool(b) => to.tag(Tag::Bool, usize::from(*b)),
            Made::Int(width, n) => {
                let place = Width::ALL.iter().position(|w| w == width);
                to.tag(Tag::Int, place.expect("it is one of them"));
                to.bits(*n as i64);
            }
            Made::Float(x) => to.float(*x),
            Made::Char(c) => to.tag(Tag::Char, *c as usize),
            Made::Str(s) => {
                to.holds(Tag::Str);
                to.text(s);
            }
            Made::Bytes(bytes) => to.bytes(bytes),
            Made::Range(start, end) => {
                to.holds(Tag::Range);
                to.bits(*start);
                to.bits(*end);
            }
            Made::List(items) | Made::Tuple(items) => {
                let is_list = matches!(self, Made::List(_));
                to.tag(if is_list { Tag::List } else { Tag::Tuple }, items.len());
                items.iter().for_each(|made| made.write(to));
            }
            Made::Secret(of) => {
                to.holds(Tag::Secret);
                of.write(to);
            }
            Made::Fields {
                name,
                class,
                fields: held,
            } => {
                to.holds(if *class { Tag::Object } else { Tag::Record });
                to.text(name);
                fields(to, held);
            }
            Made::New(name, args) => {
                to.holds(Tag::Made);
                to.text(name);
                to.number(args.len());
                args.iter().for_each(|(_, made)| made.write(to));
            }
            Made::Case(owner, case, held) => {
                to.holds(Tag::Case);
                to.text(&format!("{owner}.{case}"));
                to.number(held.len());
                held.iter().for_each(|made| made.write(to));
            }
            Made::CaseFields(owner, case, held) => {
                to.holds(Tag::Case);
                let name = format!("{owner}.{case}");
                to.text(&name);
                to.number(2);
                to.holds(Tag::Record);
                to.text(&name);
                fields(to, held);
            }
            Made::Refined(_, base) => base.write(to),
        }
    }

    /// Whether it, and all in it, keep the rules of their types.
    fn keeps(&self, runner: &Runner) -> bool {
        self.parts().iter().all(|part| part.keeps(runner)) && self.keeps_own(runner)
    }

    /// [`Made::keeps`], if all in it do.
    fn keeps_own(&self, runner: &Runner) -> bool {
        let ruled = |name: &str| {
            runner
                .checker
                .types()
                .get(name)
                .is_some_and(|info| info.rules.is_some())
        };
        let works = |called: Called| called.is_made && called.failure.is_none();
        match self {
            Made::Refined(name, _) => {
                let known = runner.call(&format!("{name}.from"), &[self]);
                !known.is_none && works(known)
            }
            Made::Fields { name, .. } if ruled(name) => {
                works(runner.call(&format!("{name}.{KEEPER}"), &[self]))
            }
            Made::New(name, args) => {
                let args: Vec<&Made> = args.iter().map(|(_, made)| made).collect();
                works(runner.call(&format!("{name}.new"), &args))
            }
            _ => true,
        }
    }

    fn parts(&self) -> Vec<&Made> {
        match self {
            Made::List(all) | Made::Tuple(all) | Made::Case(_, _, all) => all.iter().collect(),
            Made::Fields { fields, .. } | Made::New(_, fields) | Made::CaseFields(_, _, fields) => {
                fields.iter().map(|(_, m)| m).collect()
            }
            Made::Refined(_, base) | Made::Secret(base) => vec![base],
            _ => Vec::new(),
        }
    }

    fn part_mut(&mut self, i: usize) -> &mut Made {
        match self {
            Made::List(all) | Made::Tuple(all) | Made::Case(_, _, all) => &mut all[i],
            Made::Fields { fields, .. } | Made::New(_, fields) | Made::CaseFields(_, _, fields) => {
                &mut fields[i].1
            }
            Made::Refined(_, base) | Made::Secret(base) => base,
            _ => unreachable!("it has parts"),
        }
    }

    /// Simpler values of its type, the simplest first.
    fn smaller(&self) -> Vec<Made> {
        let mut out = match self {
            Made::Bool(true) => vec![Made::Bool(false)],
            Made::Int(width, n) => {
                let n = *n;
                let mut all = vec![0, n / 2, n - n.signum(), n - 2 * n.signum()];
                if n < 0 {
                    all.push(-n);
                }
                all.retain(|m| (m.abs(), *m < 0) < (n.abs(), n < 0) && width.fits(*m));
                all.dedup();
                all.into_iter().map(|m| Made::Int(*width, m)).collect()
            }
            Made::Float(x) => {
                let all = [0.0, x.trunc(), (x / 2.0).trunc(), -x];
                let less = |y: &f64| {
                    (y.abs(), *y < 0.0) < (x.abs(), *x < 0.0) || y.fract() == 0.0 && x.fract() != 0.0
                };
                all.into_iter().filter(less).map(Made::Float).collect()
            }
            Made::Char(c) if *c != 'a' => vec![Made::Char('a')],
            Made::Str(s) => {
                let chars: Vec<char> = s.chars().collect();
                let mut all: Vec<Vec<char>> = shorter(&chars);
                for i in (0..chars.len().min(12)).filter(|&i| chars[i] != 'a') {
                    let mut plain = chars.clone();
                    plain[i] = 'a';
                    all.push(plain);
                }
                all.into_iter()
                    .map(|c| Made::Str(c.into_iter().collect()))
                    .collect()
            }
            Made::Bytes(bytes) => {
                let mut all = shorter(bytes);
                if bytes.iter().any(|b| *b != 0) {
                    all.push(vec![0; bytes.len()]);
                }
                for i in (0..bytes.len().min(12)).filter(|&i| bytes[i] != 0) {
                    let mut plain = bytes.clone();
                    plain[i] = 0;
                    all.push(plain);
                }
                all.into_iter().map(Made::Bytes).collect()
            }
            Made::Range(start, end) if (*start, *end) != (0, 0) => {
                let all = [(0, 0), (0, *end), (*start, *start), (start / 2, end / 2)];
                let less = |r: &(i64, i64)| {
                    r.0.unsigned_abs().saturating_add(r.1.unsigned_abs())
                        < start.unsigned_abs().saturating_add(end.unsigned_abs())
                };
                all.into_iter()
                    .filter(less)
                    .map(|(a, b)| Made::Range(a, b))
                    .collect()
            }
            Made::List(items) => shorter(items).into_iter().map(Made::List).collect(),
            Made::Case(owner, case, held) if &**owner == "Option" && !held.is_empty() => {
                debug_assert_eq!(&**case, "Some");
                vec![Made::Case(owner.clone(), "None".into(), Vec::new())]
            }
            _ => Vec::new(),
        };
        // A long list is made shorter before its items are looked at.
        let parts = match self {
            Made::List(items) => items.len().min(8),
            _ => usize::MAX,
        };
        for (i, part) in self.parts().into_iter().enumerate().take(parts) {
            for less in part.smaller() {
                let mut whole = self.clone();
                *whole.part_mut(i) = less;
                out.push(whole);
            }
        }
        out
    }

    /// Values of its type that are simpler in two places at once: a list
    /// and an index into it, say, where neither can change alone.
    fn smaller_in_two(&self) -> Vec<Made> {
        let mut out = Vec::new();
        let parts = self.parts();
        let few = |part: &Made| part.smaller().into_iter().take(5).collect::<Vec<_>>();
        for i in 0..parts.len().min(16) {
            for less in few(parts[i]) {
                let mut whole = self.clone();
                *whole.part_mut(i) = less;
                for (j, other) in parts.iter().enumerate().skip(i + 1).take(16) {
                    for less in few(other) {
                        let mut whole = whole.clone();
                        *whole.part_mut(j) = less;
                        out.push(whole);
                    }
                }
            }
            for less in parts[i].smaller_in_two() {
                let mut whole = self.clone();
                *whole.part_mut(i) = less;
                out.push(whole);
            }
        }
        out
    }

    /// The value as code, where its type is known.
    fn code(&self, checker: &Checker) -> String {
        let all = |made: &[Made]| {
            made.iter()
                .map(|m| m.code(checker))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let named = |made: &[(Rc<str>, Made)]| {
            let fields = made
                .iter()
                .map(|(name, m)| format!("{name}: {}", m.code(checker)));
            fields.collect::<Vec<_>>().join(", ")
        };
        match self {
            Made::Nil => "nil".into(),
            Made::Bool(b) => b.to_string(),
            Made::Int(_, n) => n.to_string(),
            Made::Float(x) => float_text(*x),
            Made::Char(c) => quote_char(*c),
            Made::Str(s) => quote(s),
            Made::Bytes(bytes) if bytes.iter().all(|b| *b == 0) => format!("bytes({})", bytes.len()),
            Made::Bytes(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) if !text.contains(char::is_control) => format!("bytes({})", quote(text)),
                _ => {
                    let bytes: Vec<_> = bytes.iter().map(|byte| format!("0x{byte:02x}")).collect();
                    format!("bytes([{}])", bytes.join(", "))
                }
            },
            Made::Range(start, end) => format!("{start}..{end}"),
            Made::List(items) => format!("[{}]", all(items)),
            Made::Tuple(parts) => format!("({})", all(parts)),
            Made::Secret(of) => format!("secret({})", of.receiver(checker)),
            Made::Fields { name, fields, .. } => match fields.is_empty() {
                true => format!("{} {{}}", own_name(name)),
                false => format!("{} {{ {} }}", own_name(name), named(fields)),
            },
            Made::New(name, args) => format!("{}.new({})", own_name(name), named(args)),
            Made::Case(owner, case, held) => {
                let name = match &**owner {
                    "Option" | "Result" => case.to_string(),
                    owner => format!("{}.{case}", own_name(owner)),
                };
                match held.is_empty() {
                    true => name,
                    false => format!("{name}({})", all(held)),
                }
            }
            Made::CaseFields(owner, case, fields) => {
                format!("{}.{case} {{ {} }}", own_name(owner), named(fields))
            }
            // A literal is one of the type if that is known before it runs.
            Made::Refined(name, base) => {
                let maker = checker.types().get(name).and_then(|info| info.rules.clone());
                let fixed = base.fixed();
                let known = maker.zip(fixed).is_some_and(|(maker, fixed)| {
                    rules::rules(&maker).all(|rule| rules::holds(&rule.condition, &fixed) == Some(true))
                });
                match known {
                    true => base.code(checker),
                    false => format!("{}({})", own_name(name), base.code(checker)),
                }
            }
        }
    }

    /// The value as code that a method is called on.
    fn receiver(&self, checker: &Checker) -> String {
        match self {
            Made::Int(Width::S64, _) | Made::Float(_) | Made::Range(..) => {
                format!("({})", self.code(checker))
            }
            Made::Int(width, n) => format!("{}({n})", width.name().to_lowercase()),
            Made::Refined(name, base) => format!("{}({})", own_name(name), base.code(checker)),
            _ => self.code(checker),
        }
    }

    fn fixed(&self) -> Option<Fixed> {
        Some(match self {
            Made::Int(_, n) => Fixed::Int(*n),
            Made::Float(x) => Fixed::Float(*x),
            Made::Char(c) => Fixed::Char(*c),
            Made::Str(s) => Fixed::Str(s.clone()),
            _ => return None,
        })
    }
}

/// `items` with some of them left out, the most first.
fn shorter<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    let n = items.len();
    let mut out = Vec::new();
    if n > 0 {
        out.push(Vec::new());
    }
    if n > 1 {
        out.push(items[..n / 2].to_vec());
        out.push(items[n / 2..].to_vec());
    }
    if n > 2 {
        for i in 0..n.min(16) {
            out.push([&items[..i], &items[i + 1..]].concat());
        }
    }
    out
}

/// Makes up the arguments of a function, and calls it.
pub struct Trier<'a> {
    suite: &'a Suite,
    runner: Runner<'a>,
}

/// What makes up the values of a call.
struct Maker<'a> {
    runner: &'a Runner<'a>,
    random: Random,
    hints: Hints,
    /// The numbers and lengths in the call so far: often another is to be
    /// the same.
    used: Vec<i128>,
}

impl<'a> Maker<'a> {
    fn new(runner: &'a Runner<'a>, name: &str) -> Maker<'a> {
        Maker {
            runner,
            random: Random::of(name),
            hints: Hints::default(),
            used: Vec::new(),
        }
    }

    fn int(&mut self, width: Width) -> i128 {
        let random = &mut self.random;
        let n = match random.below(12) {
            0..5 => random.below(12) as i128,
            5 => -(random.below(6) as i128),
            6 => {
                let hint = random.pick(&self.hints.ints).copied().unwrap_or(1);
                hint.saturating_mul(random.below(8) as i128)
            }
            7 => {
                let hint = random.pick(&self.hints.ints).copied().unwrap_or(1);
                let by = [0, 0, 0, 1, -1][random.below(5)];
                hint.saturating_add(by)
            }
            8 | 9 => random.pick(&self.used).copied().unwrap_or(0),
            10 => random.below(2_000) as i128 - 500,
            _ => match width {
                // Sums of these do not overflow, nor most products.
                Width::S64 => random.below(1 << 20) as i128,
                width => [width.min(), width.max(), width.max() / 2][random.below(3)],
            },
        };
        let n = if width.fits(n) {
            n
        } else {
            n.rem_euclid(width.max())
        };
        self.used.push(n);
        n
    }

    fn char(&mut self) -> char {
        const SOME: [char; 16] = [
            'a', 'b', 'z', 'A', 'Z', '0', '9', ' ', '-', '_', '.', '/', '\n', '"', 'é', '😀',
        ];
        if self.random.one_in(3)
            && let Some(c) = self.random.pick(&self.hints.chars)
        {
            return *c;
        }
        SOME[self.random.below(SOME.len())]
    }

    fn len(&mut self) -> usize {
        let wanted = match self.random.below(6) {
            0 => self.random.pick(&self.hints.ints).copied(),
            2 => {
                let hint = self.random.pick(&self.hints.ints).copied();
                hint.map(|n| n.saturating_mul(self.random.below(16) as i128))
            }
            1 => self.random.pick(&self.used).copied(),
            _ => None,
        };
        let len = wanted
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n <= 1_024);
        len.unwrap_or_else(|| self.random.below(7))
    }

    fn text(&mut self) -> String {
        let mut text = String::new();
        for _ in 0..self.random.below(3) {
            if let Some(hint) = self.random.pick(&self.hints.texts) {
                text.push_str(hint);
            }
        }
        let len = self.len();
        self.runner.pay(len as u64);
        match self.random.one_in(3) {
            true => {
                let c = self.char();
                text.extend(std::iter::repeat_n(c, len));
            }
            false => text.extend((0..len).map(|_| self.char())),
        }
        text
    }

    /// A value of `ty`, if there is one that keeps its type's rules.
    fn make(&mut self, ty: &Ty, depth: usize) -> Option<Made> {
        self.runner.pay(MADE_COSTS);
        Some(match ty {
            Ty::Nil => Made::Nil,
            Ty::Bool => Made::Bool(self.random.one_in(2)),
            Ty::Int => Made::Int(Width::S64, self.int(Width::S64)),
            Ty::Sized(width) => Made::Int(*width, self.int(*width)),
            Ty::Float => {
                let whole = self.int(Width::S64) as f64;
                Made::Float(whole + [0.0, 0.0, 0.5, 0.25][self.random.below(4)])
            }
            Ty::Char => Made::Char(self.char()),
            Ty::Str => {
                let text = self.text();
                self.used.push(text.len() as i128);
                Made::Str(text)
            }
            Ty::Bytes => {
                let bytes = match self.random.below(3) {
                    0 => self.text().into_bytes(),
                    _ => (0..self.len()).map(|_| self.random.below(256) as u8).collect(),
                };
                self.used.push(bytes.len() as i128);
                Made::Bytes(bytes)
            }
            Ty::Range => {
                let start = self.random.below(12) as i64 - 2;
                Made::Range(start, start + self.random.below(8) as i64 - 1)
            }
            Ty::List(item) => {
                let len = if depth >= DEEPEST {
                    0
                } else {
                    self.len().min(if depth < 3 { 200 } else { 4 })
                };
                self.used.push(len as i128);
                // Some are of one item, many times.
                if len > 0 && self.random.one_in(4) {
                    return Some(Made::List(vec![self.make(item, depth + 1)?; len]));
                }
                let items = (0..len).map(|_| self.make(item, depth + 1));
                Made::List(items.collect::<Option<_>>()?)
            }
            Ty::Secret(of) => Made::Secret(self.make(of, depth)?.into()),
            Ty::Tuple(parts) => {
                let parts = parts.iter().map(|ty| self.make(ty, depth + 1));
                Made::Tuple(parts.collect::<Option<_>>()?)
            }
            Ty::Named(name, args) => return self.named(name, args, depth),
            _ => return None,
        })
    }

    fn named(&mut self, name: &Rc<str>, args: &[Ty], depth: usize) -> Option<Made> {
        let info = self.runner.checker.types().get(name)?;
        if info.rules.is_none() {
            return self.any_named(name, info, args, depth);
        }
        let stock = self.runner.stock(name, args);
        if stock.is_empty() {
            return None;
        }
        (0..RULED)
            .find_map(|_| self.ruled(name, info, args, depth))
            .or_else(|| self.random.pick(&stock).cloned())
    }

    /// Try once to make a value that keeps the rules of its type.
    fn ruled(&mut self, name: &Rc<str>, info: &TypeInfo, args: &[Ty], depth: usize) -> Option<Made> {
        let used = self.used.len();
        let made = self.any_named(name, info, args, depth)?;
        if made.keeps_own(self.runner) {
            return Some(made);
        }
        self.used.truncate(used);
        None
    }

    /// A value of a type, whether or not it keeps the type's rules.
    fn any_named(&mut self, name: &Rc<str>, info: &TypeInfo, args: &[Ty], depth: usize) -> Option<Made> {
        // A type that holds itself goes on for ever.
        if depth > 4 * DEEPEST {
            return None;
        }
        if info.class && info.rules.is_none() {
            let (def, params) = Kinds(self.runner.checker).new_of(name, args)?;
            let args = def.params.iter().zip(&params);
            let args = args.map(|(param, ty)| Some((param.name.clone(), self.make(ty, depth + 1)?)));
            let made = Made::New(name.clone(), args.collect::<Option<_>>()?);
            return made.keeps_own(self.runner).then_some(made);
        }
        match &info.body {
            Body::Refined(base) => Some(Made::Refined(name.clone(), Box::new(self.make(base, depth + 1)?))),
            Body::Record(fields) => Some(Made::Fields {
                name: name.clone(),
                class: info.class,
                fields: self.fields(fields, args, depth)?,
            }),
            Body::Enum(cases) => {
                // Deep down, one that holds little.
                let plain: Vec<_> = cases.iter().filter(|(_, h)| h.types().next().is_none()).collect();
                let (case, holds) = match depth >= DEEPEST && !plain.is_empty() {
                    true => plain[self.random.below(plain.len())],
                    false => self.random.pick(cases)?,
                };
                Some(match holds {
                    Holds::Nothing => Made::Case(name.clone(), case.clone(), Vec::new()),
                    Holds::One(ty) => {
                        let held = self.make(&replace_params(ty, args), depth + 1)?;
                        Made::Case(name.clone(), case.clone(), vec![held])
                    }
                    Holds::Fields(fields) => {
                        Made::CaseFields(name.clone(), case.clone(), self.fields(fields, args, depth)?)
                    }
                })
            }
        }
    }

    fn fields(
        &mut self,
        fields: &[(Rc<str>, Ty)],
        args: &[Ty],
        depth: usize,
    ) -> Option<Vec<(Rc<str>, Made)>> {
        let made = fields
            .iter()
            .map(|(field, ty)| Some((field.clone(), self.make(&replace_params(ty, args), depth + 1)?)));
        made.collect()
    }
}

impl<'a> Trier<'a> {
    /// One for the functions of `suite`; an error if its globals fail.
    pub fn new(suite: &'a Suite) -> Result<Trier<'a>, String> {
        suite.get_ready(CALL_STEPS as i64)?;
        let runner = Runner {
            checker: suite.checker(),
            spent: Cell::new(0),
            stock: RefCell::default(),
        };
        Ok(Trier { suite, runner })
    }

    /// Call `property`'s function with made-up arguments.
    pub fn run(&self, property: &Property) -> Tried {
        let mut maker = Maker::new(&self.runner, &property.name);
        maker.hints.read(&property.def, &self.runner, 1);
        // What is in stock is made once, and is not this function's to pay.
        let make = |maker: &mut Maker| {
            maker.used.clear();
            let args = property.params.iter().map(|ty| maker.make(ty, 0));
            args.collect::<Option<Vec<Made>>>()
        };
        make(&mut maker);
        let end = self.runner.spent.get() + STEPS;
        let mut held = 0;
        for _ in 0..TRIES {
            if let Some(args) = make(&mut maker) {
                match self.broken(property, &args) {
                    Some(Ok(())) => held += 1,
                    Some(Err(_)) => return Tried::Broken(self.shrink(property, args)),
                    None => {}
                }
            }
            if held == CALLS || self.runner.spent.get() > end {
                break;
            }
        }
        match held {
            0 => Tried::NoCall,
            held => Tried::Held(held),
        }
    }

    /// Whether the function does what it says with `args`: None if it does
    /// not say what it does with those.
    fn broken(&self, property: &Property, args: &[Made]) -> Option<Result<(), Broken>> {
        match self.call(property, args) {
            Did::Gave => {}
            Did::Nothing => return None,
            Did::Broke(error) => return Some(Err(self.shown(property, args, error))),
        }
        // `symmetric` says that any two of them can swap.
        let position = |name: &Rc<str>| property.def.params.iter().position(|p| p.name == *name);
        let alike: Vec<usize> = property.def.symmetric.iter().filter_map(position).collect();
        let given = &self.suite.checker().part;
        for pair in alike.windows(2) {
            // The first time, that call was the last.
            if pair[0] != alike[0] {
                self.call(property, args);
            }
            let mut swapped = args.to_vec();
            swapped.swap(pair[0], pair[1]);
            let (call, other) = (self.code(property, args), self.code(property, &swapped));
            let message = match self.call(property, &swapped) {
                Did::Gave => {
                    // Results that hold objects are not compared at all.
                    if !property.compares || given.are_equal() {
                        continue;
                    }
                    let (first, second) = (given.last(true), given.last(false));
                    format!("{call} is {first}, and {other} is {second}")
                }
                Did::Nothing => format!("{call} is {}, and {other} does not work", given.last(false)),
                Did::Broke(error) => {
                    format!(
                        "{call} is {}, and {other} fails: {}",
                        given.last(false),
                        error.message
                    )
                }
            };
            let names: Vec<&str> = property.def.symmetric.iter().map(|n| &**n).collect();
            let own = own_name(&property.name);
            return Some(Err(Broken {
                test: format!("test \"{own}\" {{ assert_eq({call}, {other}) }}"),
                call,
                message: format!("{own} says symmetric({}): {message}", names.join(", ")),
                within: Vec::new(),
            }));
        }
        Some(Ok(()))
    }

    fn call(&self, property: &Property, args: &[Made]) -> Did {
        let called = self.runner.call(&property.name, &args.iter().collect::<Vec<_>>());
        if !called.is_made {
            return Did::Nothing;
        }
        let Some(error) = called.failure else {
            return Did::Gave;
        };
        // What it requires itself is broken by the call, not by it.
        let requires = format!("{} requires ", own_name(&property.name));
        let ours = error.contract && error.within.len() == 1 && error.message.starts_with(&requires);
        match ours || no_fault(&error) {
            true => Did::Nothing,
            false => Did::Broke(error),
        }
    }

    fn shown(&self, property: &Property, args: &[Made], error: Failure) -> Broken {
        let call = self.code(property, args);
        let own = own_name(&property.name);
        let test = match property.def.ret.is_none() {
            true => format!("test \"{own}\" {{ {call} }}"),
            false => format!("test \"{own}\" {{ let _ = {call} }}"),
        };
        Broken {
            call,
            message: error.message,
            within: error.within,
            test,
        }
    }

    /// The call with `args` as code.
    fn code(&self, property: &Property, args: &[Made]) -> String {
        let checker = self.suite.checker();
        let def = &property.def;
        let mut params: Vec<_> = def.params.iter().zip(args).enumerate().collect();
        let own = own_name(&property.name);
        let method = &*def.params[0].name == "self" && def.receiver.is_some();
        let callee = match method {
            true => format!("{}.{}", params.remove(0).1.1.receiver(checker), def.method_name()),
            false => own.to_string(),
        };
        let args: Vec<String> = params
            .into_iter()
            .map(
                |(i, (param, made))| match def.twin(i).is_some() || param.default.is_some() {
                    true => format!("{}: {}", param.name, made.code(checker)),
                    false => made.code(checker),
                },
            )
            .collect();
        format!("{callee}({})", args.join(", "))
    }

    /// The smallest call found that fails, from one with `args` that does.
    fn shrink(&self, property: &Property, args: Vec<Made>) -> Broken {
        let mut call = Made::Tuple(args);
        let args_of = |call: &Made| match call {
            Made::Tuple(args) => args.clone(),
            _ => unreachable!("a smaller tuple is one"),
        };
        let mut left = SMALLER;
        let end = self.runner.spent.get() + SMALLER_STEPS;
        let mut fails = |call: &Made| {
            left = left.saturating_sub(1);
            left > 0
                && self.runner.spent.get() < end
                && call.keeps(&self.runner)
                && matches!(self.broken(property, &args_of(call)), Some(Err(_)))
        };
        while let Some(smaller) = {
            let one = call.smaller().into_iter().find(&mut fails);
            one.or_else(|| call.smaller_in_two().into_iter().find(&mut fails))
        } {
            call = smaller;
        }
        match self.broken(property, &args_of(&call)) {
            Some(Err(broken)) => broken,
            _ => unreachable!("it failed the last time"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::Source;

    /// What came of trying each function of `code`, by its name. The test
    /// that each call that fails gives fails with the same error.
    fn tried(code: &str) -> Vec<(String, Tried)> {
        let code = code.to_string();
        let run = move || {
            let suite = Suite::of_program(&Source::from(code.as_str())).unwrap();
            let trier = Trier::new(&suite).unwrap();
            let all = properties(&suite);
            let all = all.iter().map(|property| {
                let tried = trier.run(property);
                assert_eq!(trier.run(property), tried, "it differs from time to time");
                if let Tried::Broken(broken) = &tried {
                    let again = format!("{code}\n{}\n", broken.test);
                    let suite = Suite::of_program(&Source::from(again.as_str()));
                    let suite = suite.unwrap_or_else(|e| panic!("{}: {e}", broken.test));
                    let failure = suite.interpret(0).failure.expect(&broken.test);
                    if !broken.test.contains("assert_eq(") {
                        assert_eq!(failure.message, broken.message, "{}", broken.test);
                    }
                }
                (property.name().to_string(), tried)
            });
            all.collect()
        };
        let thread = std::thread::Builder::new().stack_size(8 * crate::STACK_SIZE);
        thread.spawn(run).unwrap().join().unwrap()
    }

    /// The call of the one function of `code` that breaks what it says.
    fn broken(code: &str) -> (String, String) {
        let all = tried(code);
        let mut all = all.into_iter().filter_map(|(_, tried)| match tried {
            Tried::Broken(broken) => Some((broken.call, broken.message)),
            _ => None,
        });
        let first = all.next().unwrap_or_else(|| panic!("nothing fails: {code}"));
        assert_eq!(all.next(), None, "{code}");
        first
    }

    #[test]
    fn a_call_that_breaks_a_contract_is_made_small() {
        for (code, call, message) in [
            (
                "fn middle(low: Int, high: Int) -> Int requires low <= high ensures low <= result && result <= high { (low + high) / 2 + 1 }",
                "middle(low: 0, high: 0)",
                "middle ensures low <= result && result <= high, but low is 0 and result is 1 and high is 0",
            ),
            (
                "fn at(xs: List<Int>, i: Int) -> Int requires i >= 0 && i <= xs.len() { xs[i] }",
                "at([], 0)",
                "index 0 is out of range (the length is 0)",
            ),
            // What it calls says more than it does itself.
            (
                "fn half(n: Int) -> Int requires n % 2 == 0 { n / 2 }\nfn part(n: Int) -> Int requires n > 6 { half(n) }",
                "part(7)",
                "half requires n % 2 == 0, but n is 7",
            ),
            (
                "fn less(a: Int, b: Int) -> Int symmetric(a, b) { if a > b { a - b } else { 0 } }",
                "less(0, 1)",
                "less says symmetric(a, b): less(0, 1) is 0, and less(1, 0) is 1",
            ),
            (
                "fn short(s: Str, c: Char) -> Str ensures result.char_len() < 4 { \"{s}{c}\" }",
                "short(\"aaa\", 'a')",
                "short ensures result.char_len() < 4, but result is \"aaaa\"",
            ),
            // Whatever the words in it.
            (
                "fn todo_overflow(n: Int) -> Int ensures result > n { n }",
                "todo_overflow(0)",
                "todo_overflow ensures result > n, but result is 0 and n is 0",
            ),
            (
                "fn at_most(n: Int) -> Int requires n >= 0 { assert(n < 9, \"overflow\"); n }",
                "at_most(9)",
                "assert: overflow",
            ),
            (
                "enum Shape { Dot, Box { wide: Int, high: Int }, Round(Float) }\nfn area(shape: Shape) -> Int ensures result > 0 || shape == Shape.Dot { match shape { .Dot => 0, .Box { wide, high } => max(wide, 1) * max(high, 0), .Round(_) => 1 } }",
                "area(Shape.Box { wide: 0, high: 0 })",
                "area ensures result > 0 || shape == Shape.Dot, but result is 0 and shape is Box { wide: 0, high: 0 }",
            ),
        ] {
            assert_eq!(broken(code), (call.to_string(), message.to_string()));
        }
    }

    #[test]
    fn types_with_rules_are_tried_with_what_keeps_them() {
        let port = "type Port = U16 where self > 0\n";
        let (call, message) = broken(&format!("{port}fn lower(p: Port) -> Port {{ Port(p - 1) }}"));
        assert_eq!(call, "lower(1)");
        assert_eq!(message, "Port needs self > 0, but self is 0");
        let span = "record Span { start: Int, end: Int } where start <= end\n";
        let (call, _) = broken(&format!(
            "{span}fn Span.moved(self, by: Int) -> Span {{ Span {{ start: self.start + by, ..self }} }}"
        ));
        assert_eq!(call, "Span { start: 0, end: 0 }.moved(1)");
        // The rule calls a function, whose texts and numbers are hints.
        let hash = "fn is_hash(s: Str) -> Bool { s.byte_len() == 64 && s.chars().all(fn(c) { c.is_ascii_hexdigit() }) }\ntype Sum = Str where is_hash(self)\n";
        let all = tried(&format!(
            "{hash}fn first(hash: Sum) -> Str {{ hash.byte_slice(start: 0, end: 2) }}"
        ));
        assert_eq!(all, [("first".to_string(), Tried::Held(CALLS))]);
        let stack = "class Stack { var items: List<Int>, limit: Int, invariant items.len() <= limit }\n";
        let (call, _) = broken(&format!(
            "{stack}fn Stack.push(self, n: Int) {{ self.items.push(n) }}"
        ));
        assert_eq!(call, "Stack { items: [], limit: 0 }.push(0)");
    }

    #[test]
    fn a_class_is_made_with_its_new() {
        let code = "class Count { var n: Int }\nfn Count.new(from: Int) -> Count { Count { n: from } }\nfn Count.up(self) -> Int ensures result != 4 { self.n += 1; self.n }";
        assert_eq!(broken(code).0, "Count.new(from: 3).up()");
    }

    #[test]
    fn what_a_call_says_nothing_of_is_no_failure() {
        for code in [
            "fn never(n: Int) -> Int requires n > 5 && n < 5 { n }",
            // A number may be too large, and an error may be given.
            "fn double(n: U8) -> U8 ensures result >= n { n * 2 }",
            "fn sure(n: Int) -> Result<Int, Str> ensures Ok(m) => m > 0 { if n > 0 { Ok(n) } else { Err(\"no\") } }",
            "fn same<T: Eq>(a: T, b: T) -> Bool symmetric(a, b) { a == b }",
        ] {
            for (name, tried) in tried(code) {
                assert!(!matches!(tried, Tried::Broken(_)), "{name}: {tried:?}");
            }
        }
        assert_eq!(
            tried("fn never(n: Int) -> Int requires n > 5 && n < 5 { n }")[0].1,
            Tried::NoCall
        );
    }

    #[test]
    fn only_what_stays_inside_is_tried() {
        for code in [
            "fn plain(n: Int) -> Int { n }",
            "fn says(n: Int) -> Int requires n > 0 { print(n); n }",
            "var total = 0\nfn adds(n: Int) -> Int requires n > 0 { total += n; total }",
            "fn calls(f: fn(Int) -> Int) -> Int ensures result > 0 { await f(1) }",
            "fn none() -> Int ensures result > 0 { 1 }",
        ] {
            assert_eq!(tried(code), [], "{code}");
        }
        // Changing what it was given is inside.
        let code = "class Bag { var n: Int, invariant n >= 0 }\nfn fill(bag: Bag, n: Int) requires n > 0 { bag.n = n }";
        assert_eq!(tried(code).len(), 1);
    }
}
