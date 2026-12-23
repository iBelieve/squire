//! The type checker: every input is checked before any of it runs.
//!
//! Parameters of named functions and the results of generic ones are
//! written out; everything else is inferred, by unification (each unknown
//! type is a variable, solved as the code uses it). Only top-level
//! functions can be generic. The checker keeps the types of globals from
//! one input to the next, and lets a global change its type only while no
//! other global uses it: redefining a function in place is how Squire is
//! changed live, and its callers stay checked. Records and enums are
//! nominal, defined at the top level, and follow the same rule: a type
//! changes only along with the code that uses it.
//!
//! Traits name methods a type can have: `impl Show for Point` gives
//! `Point` the trait `Show`'s methods (a method the impl leaves out is the
//! trait's default), and `fn f<T: Show>` lets `f` call them on a `T`. Which
//! type's method runs is found when the code runs, from the value; the
//! checker has made sure the type has one. A call of a generic function
//! notes the traits its type arguments need, checked once the input's types
//! are solved. An impl is for every instance of its type (`impl<T: Show>
//! Show for List<T>`), two traits cannot give one type the same method
//! name, and every trait method takes `self`. A trait changes only with
//! its impls and the code that uses it, like a type.
//!
//! `Eq`, `Hash` and `Ord` are built in, and no impl gives them: a type has
//! them by what it is made of ([`crate::auto_traits`]).
//!
//! Records and enums are shaped like WIT's types, so they can cross a
//! component boundary as they are: a record is a WIT record, and an enum
//! is a WIT `enum` if no case holds a value, or a WIT `variant` if some do
//! (each case holds at most one).

use crate::ast::{
    AVAILABLE, Args, Arm, At, BinOp, Block, Callee, CaseName, Constant, Contract, Expr, Fields,
    FieldsPattern, Filled, FnDef, Form, Holds, ImplDef, LOOP_STREAM, MAX_RESOURCE_PARAMS, Maker, Node, Owns,
    Pattern, Piece, Pos, RangePattern, Share, Stmt, StmtKind, Target, TraitDef, TypeArgs, TypeBody, TypeDef,
    TypeExpr, UnOp, Uses, asks_about, over_stream, same_constants, walk,
};
use crate::auto_traits::{Auto, EQ, Looked};
use crate::builtins;
use crate::effects::{self, Effects, Why};
use crate::interp::is_place;
use crate::package::own_name;
use crate::parser::case_shown;
use crate::purity::{Defs, Pass, Purity};
use crate::rules::{self, Fixed};
use crate::types::{Bounds, Eff, Scheme, Ty, Width};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::rc::Rc;

/// Why a program does not type-check.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeError {
    pub line: u32,
    /// The column, in characters, from 1.
    pub col: u32,
    pub message: String,
}

impl TypeError {
    pub fn new(pos: Pos, message: String) -> TypeError {
        TypeError {
            line: pos.line,
            col: pos.col,
            message,
        }
    }

    /// Where it is.
    pub fn at(&self) -> Pos {
        Pos::new(self.line, self.col)
    }
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

type Checked<T> = Result<T, String>;

/// The conversions a value fixed before the program runs may go through.
const FIXED_CALLS: &[&str] = &[
    "u8", "u16", "u32", "u64", "s8", "s16", "s32", "s64", "int", "float", "char", "bytes",
];

/// Whether `expr` is fixed before the program runs: literals, and lists,
/// tuples, records and cases of them, the operators on them, number
/// conversions, and the constants named in `consts`.
fn is_fixed(expr: &Expr, consts: &BTreeSet<Rc<str>>) -> bool {
    let all = |items: &[At<Expr>]| items.iter().all(|item| is_fixed(&item.node, consts));
    match expr {
        Expr::Nil
        | Expr::Bool(_)
        | Expr::Int(..)
        | Expr::Float(_)
        | Expr::Char(..)
        | Expr::Str(_)
        | Expr::Case(_) => true,
        Expr::List(items, _) | Expr::Tuple(items) => all(items),
        Expr::Unary(_, inner) => is_fixed(&inner.node, consts),
        Expr::Binary(_, a, b) | Expr::And(a, b) | Expr::Or(a, b) => {
            is_fixed(&a.node, consts) && is_fixed(&b.node, consts)
        }
        Expr::Var(name) => consts.contains(name),
        Expr::Call(callee, args, _) => {
            let callee_fixed = match &callee.node {
                Expr::Case(_) => true,
                Expr::Var(name) => FIXED_CALLS.contains(&&**name),
                _ => false,
            };
            callee_fixed && args.names.iter().all(Option::is_none) && all(&args.given)
        }
        Expr::Record(_, fields, None, filled) => fields
            .iter()
            .chain(Filled::defaults(filled))
            .all(|(_, value)| is_fixed(&value.node, consts)),
        _ => false,
    }
}

/// How a name was defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// By `let` (or a parameter, a loop's variable, a pattern): a name for
    /// a value, which cannot be assigned.
    Let,
    /// By `var`: a variable, which can be assigned.
    Var,
    /// By `fn`: redefined only by another `fn`.
    Fn,
}

/// A global: its type, and the globals its definition uses.
#[derive(Debug, Clone)]
pub struct Global {
    pub scheme: Scheme,
    pub kind: Kind,
    pub uses: BTreeSet<Rc<str>>,
    /// Whether it is a static function, `fn Counter.new(...)`, called on
    /// the type rather than on a value.
    pub static_fn: bool,
    /// For a function, which parameters are `own`: it takes those
    /// resources for good.
    pub owns: Rc<[bool]>,
    /// For a function, its parameters as a call sees them.
    pub slots: Slots,
    /// For a generic function, what its code does if each type parameter
    /// stands for a resource.
    pub moves: Rc<[Moves]>,
    /// For a function, the parameter whose Bytes it changes, if any.
    pub changes: Option<usize>,
    /// Whether its type's definition gives it: a byte layout or a `where`.
    pub given: bool,
    /// For a function, the interfaces that have to be there to call it:
    /// `requires available Clock`.
    pub requires: Rc<[Rc<str>]>,
    /// For a function, whether it `requires` something of its arguments.
    pub checks_caller: bool,
}

/// What a call can say about a function's arguments: a slot for each of its
/// parameters but `self`. None for a function value, whose parameters have
/// no names.
pub type Slots = Option<Rc<[Slot]>>;

/// A parameter, as a call sees it.
#[derive(Debug, Clone)]
pub struct Slot {
    pub name: Rc<str>,
    /// The one beside it that it could be swapped with ([`FnDef::twin`]):
    /// then a call has to name it.
    pub twin: Option<Rc<str>>,
    /// What it is if a call leaves it out, if one can: a constant.
    pub default: Option<Rc<At<Expr>>>,
}

impl Slot {
    /// Whether a call has to name it.
    pub fn named(&self) -> bool {
        self.twin.is_some() || self.default.is_some()
    }
}

/// Two slots are alike if the same calls are right for both and mean the
/// same.
impl PartialEq for Slot {
    fn eq(&self, other: &Slot) -> bool {
        self.named() == other.named()
            && (!self.named() || self.name == other.name)
            && match (&self.default, &other.default) {
                (Some(a), Some(b)) => a.same_constant(b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// What a top-level statement gave, for the REPL to show.
#[derive(Debug, Clone, PartialEq)]
pub enum Shown {
    /// Nothing to show.
    Nothing,
    /// An expression's value has this type.
    Value(String),
    /// A global was defined with this type.
    Defined(Rc<str>, String),
    /// Globals were defined with these types, by taking a value apart.
    DefinedAll(Vec<(Rc<str>, String)>),
    /// Something else to say: `record Point`.
    Note(String),
    /// A test, by its name: it runs at once.
    Test(Rc<str>),
}

/// What a record, class or enum holds, in [`Ty`]s: [`Ty::Param`] for its
/// type parameters.
#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    /// A record's fields, or a class's.
    Record(Vec<(Rc<str>, Ty)>),
    Enum(Vec<(Rc<str>, Holds<Ty>)>),
    /// `type Port = U16 where self != 0`: the type it is some of the values
    /// of. Code runs with that one ([`Checker::plain`]).
    Refined(Ty),
}

impl Body {
    /// What the case `name` holds, if this is an enum that has it.
    pub fn case(&self, name: &str) -> Option<&Holds<Ty>> {
        match self {
            Body::Enum(cases) => Some(&cases.iter().find(|(c, _)| **c == *name)?.1),
            Body::Record(_) | Body::Refined(_) => None,
        }
    }

    /// Whether a field or case holds the type `name`, anywhere in its type.
    fn mentions(&self, name: &str) -> bool {
        self.types().any(|ty| ty.mentions(name))
    }

    /// The types its fields or cases hold, in order.
    pub fn types(&self) -> impl Iterator<Item = &Ty> {
        let (fields, cases, refined) = match self {
            Body::Record(fields) => (&fields[..], &[][..], None),
            Body::Enum(cases) => (&[][..], &cases[..], None),
            Body::Refined(base) => (&[][..], &[][..], Some(base)),
        };
        let held = cases.iter().flat_map(|(_, holds)| holds.types());
        fields.iter().map(|(_, ty)| ty).chain(held).chain(refined)
    }
}

/// A record, class or enum.
#[derive(Debug, Clone)]
pub struct TypeInfo {
    /// How many type parameters it takes: `record Box<T>` one.
    pub params: usize,
    /// Their names, as its definition gives them (`T`, `E` for built-in
    /// types).
    pub generics: Rc<[Rc<str>]>,
    /// The traits each type argument must have.
    pub bounds: Bounds,
    pub body: Body,
    /// Whether it is a class (or a resource): an object that can change,
    /// not a value.
    pub class: bool,
    /// Whether it is a resource: one owner, and dropped when that owner is
    /// done with it.
    pub resource: bool,
    /// A class's `var` fields, which can be assigned.
    pub vars: Rc<[Rc<str>]>,
    /// Its fields that can be left out, and what they are then.
    pub defaults: Rc<Fields>,
    /// The function that checks what is true of every value of it, if
    /// something is said to be ([`crate::rules`]).
    pub rules: Option<Rc<FnDef>>,
    /// Its definition, for `:show`.
    pub source: Rc<str>,
}

/// A trait: the methods a type that has it has.
#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub methods: Vec<TraitMethodInfo>,
    /// Its definition, for `:show`.
    pub source: Rc<str>,
    /// The globals and types its default methods use.
    pub uses: BTreeSet<Rc<str>>,
}

/// A trait's method. Its scheme's first type parameter is `Self`, the
/// type that has the trait.
#[derive(Debug, Clone, PartialEq)]
pub struct TraitMethodInfo {
    pub name: Rc<str>,
    pub scheme: Scheme,
    /// Its parameters, as a call of any type's method sees them.
    pub slots: Slots,
    /// Whether it has a default body.
    pub default: bool,
}

/// `impl Trait for Type`.
#[derive(Debug, Clone, PartialEq)]
pub struct ImplInfo {
    /// The traits each of the type's arguments must have, by position:
    /// `[Show]` for `impl<T: Show> Show for List<T>`.
    pub arg_bounds: Vec<Rc<[Rc<str>]>>,
    /// `Show for List<T>`, for `:defs`.
    pub title: String,
}

/// That the type `ty` must implement `trait_name`: from a call of a
/// generic function whose type parameter has the trait. Checked once the
/// whole input is, when its unknowns are solved.
struct Obligation {
    ty: Ty,
    trait_name: Rc<str>,
    pos: Pos,
    /// The code it is for: which impls it relies on are noted there.
    user: User,
    /// The top-level `let` it is in, by its place in the program.
    let_at: Option<usize>,
    /// The type parameters of the function it is in, and their bounds.
    generics: Rc<[Rc<str>]>,
    bounds: Bounds,
}

impl Obligation {
    fn needs(&self) -> Needs<'_> {
        Needs {
            generics: &self.generics,
            bounds: &self.bounds,
        }
    }
}

/// The type parameters of the function that needs a trait, and their bounds.
pub struct Needs<'a> {
    pub generics: &'a [Rc<str>],
    pub bounds: &'a Bounds,
}

/// Whose code is being checked: what it relies on is noted there, so
/// that a change to it takes that code along.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
enum User {
    /// Code that runs now and is gone.
    #[default]
    Now,
    /// A global's: a function or a method.
    Global(Rc<str>),
    /// A trait's default methods.
    Trait(Rc<str>),
    /// Code a top-level statement stores somewhere (pinned).
    Stored,
}

/// How code that relies on an impl notes it in its uses.
pub fn impl_tag(trait_name: &str, key: &str) -> Rc<str> {
    format!("impl {trait_name} for {key}").into()
}

/// The names of the records the constant `expr` makes.
fn records_in(expr: &Expr, out: &mut Vec<Rc<str>>) {
    match expr {
        Expr::List(items, _) | Expr::Tuple(items) => items.iter().for_each(|e| records_in(e, out)),
        Expr::Call(_, args, _) => args.given.iter().for_each(|e| records_in(e, out)),
        Expr::Record(name, fields, ..) => {
            if let Maker::Record(name) = name {
                out.push(name.clone());
            }
            fields.iter().for_each(|(_, e)| records_in(e, out));
        }
        _ => {}
    }
}

/// Names of built-in types, which cannot be defined again.
pub(crate) const BUILT_IN_TYPES: &[&str] = &[
    "Nil", "Bool", "Int", "U8", "U16", "U32", "U64", "S8", "S16", "S32", "Float", "Char", "Str", "Bytes",
    "Range", "List", "Iter", "Option", "Result",
];

/// The prelude's classes that are values, like a list: one that can
/// change has one name at a time, and one held by `let` never changes
/// (see [`collection`]).
pub(crate) const COLLECTIONS: &[&str] = &["Map", "Set"];

/// The prelude's resource that a function which yields can make, and a
/// `for await` loop reads.
pub(crate) const STREAM: &str = "Stream";

/// Their methods that change them, so that need one that may change.
const COLLECTION_CHANGES: &[&str] = &[
    "Map.insert",
    "Map.remove",
    "Map.clear",
    "Set.insert",
    "Set.remove",
    "Set.clear",
];

/// Their methods that only their other methods call: they could break
/// what the class keeps true.
const COLLECTION_OWN: &[&str] = &["Map.at", "Map.entry_of", "Map.place", "Map.rebuild"];

/// Whether `name` is a method (or static function) of a Map or a Set.
fn of_collection(name: &str) -> bool {
    name.split_once('.')
        .is_some_and(|(key, _)| COLLECTIONS.contains(&key))
}

/// What kind of thing holding others `ty` is, if it is one that can
/// change in place and moves to a new name: a list, Bytes, a Map or a
/// Set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collection {
    List,
    Bytes,
    Map,
    Set,
}

impl Collection {
    /// What messages call it.
    fn noun(self) -> &'static str {
        match self {
            Collection::List => "list",
            Collection::Bytes => "Bytes",
            Collection::Map => "Map",
            Collection::Set => "Set",
        }
    }

    /// Code that copies the one `place` names.
    fn copy(self, place: &str) -> String {
        match self {
            Collection::List => format!("list({place})"),
            Collection::Bytes => format!("bytes({place})"),
            Collection::Map | Collection::Set => format!("{place}.copy()"),
        }
    }
}

/// The kind of [`Collection`] the (resolved) type `ty` is.
pub fn collection(ty: &Ty) -> Option<Collection> {
    match ty {
        Ty::List(_) => Some(Collection::List),
        Ty::Bytes => Some(Collection::Bytes),
        Ty::Named(name, _) if &**name == "Map" => Some(Collection::Map),
        Ty::Named(name, _) if &**name == "Set" => Some(Collection::Set),
        _ => None,
    }
}

/// The key and value types of the (resolved) type `ty`, if it is a Map.
pub fn map_types(ty: &Ty) -> Option<(Ty, Ty)> {
    match (collection(ty), ty) {
        (Some(Collection::Map), Ty::Named(_, args)) => Some((args[0].clone(), args[1].clone())),
        _ => None,
    }
}

struct Local {
    ty: Ty,
    kind: Kind,
    /// A parameter that borrows a resource for the call: it can be used
    /// and lent on, but not kept, returned or given away.
    lent: bool,
    /// The line it is defined on, for the errors about it.
    pos: Pos,
    /// Whether code reads it: a local nothing reads is an error.
    used: bool,
    /// Whether code changes it (assigns it, or changes the list or Bytes
    /// in it): a `var` that never changes is an error.
    changed: bool,
    /// An `own` parameter: the function owns what it holds, so a list in
    /// it may change.
    own: bool,
    /// A parameter whose Bytes the function changes for its caller.
    changes: bool,
    /// The list (or Bytes) in it is lent: a plain parameter's, or an item
    /// of a list that can change. It cannot change here, but it may
    /// change later through another name, so it cannot be kept.
    lends_list: Option<Lender>,
    /// The line of a function in it that uses it (captures it): a list in
    /// a `var` the function uses cannot move, as the function could
    /// still change it.
    captured: Option<u32>,
    /// A function that uses a list lent to the function around it: the
    /// name of that list. It cannot be kept.
    uses_lent: Option<Rc<str>>,
    /// What it has of the lists in it.
    has: Has,
    /// How often code names it, and how often only to change the list in
    /// it.
    named: u32,
    only_changed: u32,
    /// The parameters of a function defined by `fn`.
    slots: Slots,
}

/// What was moved: each variable, by its scope's depth and name.
type Moved = HashMap<(usize, Rc<str>), Move>;

/// A move of a variable (or of a field of it).
#[derive(Clone)]
struct Move {
    pos: Pos,
    /// The variable is done with until it is assigned again.
    gone: bool,
    /// What moved, if its type was not all known yet (like `None`'s): it is
    /// a move only if that turns out to be a resource.
    unsure: Option<Ty>,
    /// The list in the variable was handed on to something that only reads
    /// it (a record's field, a result): the variable can go on being read,
    /// but that would not follow its changes.
    kept: bool,
    /// Not a move: why the variable is out of date (see [`Snapshot`]).
    stale: Option<Rc<str>>,
}

impl Move {
    /// A sure move.
    fn at(pos: Pos) -> Move {
        Move {
            gone: true,
            ..Move::none(pos)
        }
    }

    fn none(pos: Pos) -> Move {
        Move {
            pos,
            gone: false,
            unsure: None,
            kept: false,
            stale: None,
        }
    }
}

/// Add to `names` those of `more` that it does not have.
fn add_names(names: &mut Vec<Snapshot>, more: Vec<Snapshot>) {
    for new in more {
        if !names.contains(&new) {
            names.push(new);
        }
    }
}

/// Add `more` to what was moved: a sure move stays one.
fn add_moves(moved: &mut Moved, more: impl IntoIterator<Item = ((usize, Rc<str>), Move)>) {
    for (key, new) in more {
        let Some(old) = moved.get_mut(&key) else {
            moved.insert(key, new);
            continue;
        };
        if new.gone {
            old.pos = new.pos;
        }
        old.gone |= new.gone;
        old.kept |= new.kept;
        old.unsure = old.unsure.take().or(new.unsure);
        old.stale = old.stale.take().or(new.stale);
    }
}

/// What a value that is handed on goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    /// On to whatever takes the value of a block or an arm.
    Through,
    /// Something that keeps it and cannot change a list in it: a record's
    /// field, a case, a result.
    Keep,
    /// A `let` name.
    Let,
    /// Something that can change it: a `var`, an own parameter, a class's
    /// var field, an item of a list.
    Change,
}

/// What a variable has of the lists in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Has {
    /// All: nothing else has them.
    All,
    /// They came out of a value like `Some(xs)`, which something else may
    /// hold too: the list knows, when the code runs.
    Out,
    /// They are in another place too: a parameter's are the caller's.
    Some,
}

/// A `let` name for a list in a place that can change: it does not follow
/// the place's changes, so it is out of date after one.
#[derive(Clone, PartialEq)]
struct Snapshot {
    /// The scope's depth, and the name in it.
    name: (usize, Rc<str>),
    place: Path,
    pos: Pos,
}

/// What a loop being checked moves.
struct LoopMoves {
    /// The scope depth outside it.
    outside: usize,
    /// What was moved as it started.
    before: Moved,
    /// What was moved where it can end.
    at_breaks: Moved,
    /// Whether it can end.
    ends: bool,
    /// The variables whose lists (or themselves) it changes.
    changed: HashSet<(usize, Rc<str>)>,
}

/// Who lent a local its list: see [`Local::lends_list`].
#[derive(Clone, Copy)]
enum Lender {
    /// The function's caller, through a plain parameter.
    Caller,
    /// The list a loop walks: the local is one of its items.
    Loop,
}

impl Local {
    fn new(ty: Ty, kind: Kind, lent: bool, pos: Pos) -> Local {
        Local {
            ty,
            kind,
            lent,
            pos,
            used: false,
            changed: false,
            own: false,
            changes: false,
            lends_list: None,
            captured: None,
            uses_lent: None,
            has: Has::All,
            named: 0,
            only_changed: 0,
            slots: None,
        }
    }
}

/// What an unsolved type variable can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CanBe {
    Anything,
    /// An integer type: an integer literal's. Left unsolved, it is `Int`.
    Integer,
    /// A `Char` or a `U8`: a character literal's. Left unsolved, it is
    /// `Char`.
    Character,
}

impl CanBe {
    /// What a variable is if nothing says.
    fn default(self) -> Option<Ty> {
        match self {
            CanBe::Anything => None,
            CanBe::Integer => Some(Ty::Int),
            CanBe::Character => Some(Ty::Char),
        }
    }

    /// Whether it can be `ty`, which is no variable.
    fn takes(self, ty: &Ty) -> bool {
        match self {
            CanBe::Anything => true,
            CanBe::Integer => ty.width().is_some(),
            CanBe::Character => matches!(ty, Ty::Char | Ty::Sized(Width::U8)),
        }
    }
}

/// An integer or character literal (or pattern), whose type is known only once the
/// whole input is checked: then it must fit that type, and the
/// interpreter is told which it is.
struct Literal {
    ty: Ty,
    value: LiteralValue,
    pos: Pos,
}

/// A literal, and where the interpreter learns its type (none for a
/// pattern).
enum LiteralValue {
    Int(i128, Option<Rc<Cell<Width>>>),
    /// A character, and whether it is a `U8`.
    Char(char, Option<Rc<Cell<bool>>>),
}

/// The function being checked.
struct FnCtx {
    /// What messages call it.
    name: Rc<str>,
    ret: Ty,
    /// The node of its effect: what it calls that suspends reaches it.
    own: u32,
    loops: u32,
    /// How many scopes were open around it: variables in those are
    /// captured, not its own.
    base: usize,
    /// For a function whose result is an `Iter` and that yields, the type
    /// of what it yields.
    yields: Option<Ty>,
    /// Whether what it yields goes in the Stream it makes. Then `ret` is
    /// what its code ends with: a Result, whose Err ends the Stream.
    writes: bool,
    /// A list lent to a function around it that it uses (captures): the
    /// function cannot be kept, as it would keep the list.
    uses_lent: Option<Rc<str>>,
    /// Whether a `return` in it gives a value.
    returns: bool,
    /// What was moved where a `return` or `?` leaves it: its `ensures` come
    /// after those too.
    left: Moved,
}

/// The types the compiler and [`crate::purity`] need, which the checker
/// notes as it checks: each expression's, the type
/// each named function or method call instantiated, and each function's.
/// Keyed by the address of the syntax node, which the compiler holds too.
/// Types inside a generic function hold its [`Ty::Param`]s.
#[derive(Debug, Default)]
pub struct Recorded {
    pub exprs: HashMap<*const Expr, Ty>,
    /// For `f(x)` and `x.f()` calling a function by name: the type of `f`
    /// at this call, keyed by the call.
    pub callees: HashMap<*const Expr, Ty>,
    pub fns: HashMap<*const FnDef, Ty>,
    /// For `x op= value`: the type of `x`, keyed by the value (a shift's
    /// may differ).
    pub targets: HashMap<*const Expr, Ty>,
    /// Each `while true` with no `break`: nothing after it runs.
    pub endless: HashSet<*const Expr>,
    /// The names that each condition and `old(...)` of a contract can use
    /// besides the globals, with their types.
    pub looks: HashMap<*const Expr, Vec<(Rc<str>, Ty)>>,
}

impl Recorded {
    /// The type of `expr`.
    pub fn expr(&self, expr: &Expr) -> &Ty {
        &self.exprs[&(expr as *const Expr)]
    }
}

/// Add the conditions and the `old(...)`s of the contracts in `block`, with
/// what to call each in an error.
fn looks_in<'a>(block: &'a Block, looks: &mut Vec<(String, &'a At<Expr>)>) {
    walk(block, true, &mut |node, _| match node {
        Node::Stmt(StmtKind::Contract(contract)) => {
            let of = contract.title.split(' ').next().unwrap_or_default();
            looks.push((format!("that of {of}"), &contract.condition));
        }
        // No name in the source is like it.
        Node::Stmt(StmtKind::Let(name, _, value, _)) if name.contains('(') => {
            looks.push((name.to_string(), value));
        }
        _ => {}
    });
}

/// What [`Checker::generalize`] works with: the function, its
/// provisional nodes, its own effect, and for each effect parameter the
/// first one of its class.
struct Generalizing {
    name: Rc<str>,
    prov: effects::Provisional,
    own: Eff,
    canon: Vec<u32>,
}

impl Generalizing {
    /// `eff` with each effect parameter replaced by the first of its class.
    fn canonical(&self, eff: &Eff) -> Eff {
        match eff {
            Eff::Params(ps) => {
                let mut ps: Vec<u32> = ps.iter().map(|p| self.canon[*p as usize]).collect();
                ps.sort_unstable();
                ps.dedup();
                Eff::Params(ps.into())
            }
            eff => eff.clone(),
        }
    }
}

/// What a loop over an Iter runs, as messages name it.
const LOOP_ITER: &str = "a loop's Iter";

/// A type argument chosen for a generic function.
struct Instance {
    /// The function, and which of its type parameters.
    f: Rc<str>,
    param: usize,
    ty: Ty,
    pos: Pos,
    how: Use,
    /// Whose code it is in.
    user: User,
}

/// How code uses a generic function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    /// It calls it, or makes a resource whose `drop` it is.
    Call,
    /// It passes it on, or stores it.
    Value,
    /// It calls it as a trait's method: which function runs depends on a
    /// type parameter.
    Trait,
}

/// A type parameter of a function, by its place.
type TypeParam = (Rc<str>, usize);

/// What a function whose type parameter stands for a resource asks of the
/// others; or why its own code cannot take one: it would copy it, say.
/// Whether it can take one follows ([`Checker::refusal`]), so that is
/// right whichever of them is redefined.
type Moves = Result<Rc<[Ask]>, Rc<str>>;

/// Code gives a function a resource for a type parameter, so that has to
/// be able to stand for one.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    given: TypeParam,
    /// Why the code cannot take a resource if that cannot.
    why: Rc<str>,
}

/// A call, for [`Checker::check_awaits`].
#[derive(Clone)]
struct Site {
    /// The effect of what it calls.
    eff: Eff,
    pos: Pos,
    /// What it calls, for messages.
    what: Rc<str>,
    /// The `await` it is under, if any.
    under: Option<usize>,
}

#[derive(Default)]
pub struct Checker {
    /// The lines whose code may call [`crate::module::HOST`]: only the code
    /// a module generates for its imports (see [`crate::module`]).
    pub host_lines: Range<u32>,
    /// The types noted in this input, solved and added to `recorded` when
    /// the input checks.
    recording: Recorded,
    recorded: Recorded,
    /// The code of the functions defined so far, for [`crate::purity`].
    pub(crate) defs: Defs,
    /// What each type variable was solved as.
    subst: Vec<Option<Ty>>,
    /// What each type variable can be.
    can_be: Vec<CanBe>,
    /// The list literals checked, and where the interpreter learns
    /// whether each one's items are resources.
    lists: Vec<(Ty, Rc<Cell<Owns>>)>,
    /// The type arguments of the calls checked, and where the interpreter
    /// learns whether each is a resource.
    type_args: Vec<(Ty, TypeArgs, usize)>,
    /// The integer literals checked so far, to settle once all is checked.
    literals: Vec<Literal>,
    /// Integers negated before their type was known, and the line: each
    /// must turn out signed.
    negated: Vec<(Ty, Pos)>,
    /// Local scopes, innermost last; none at the top level.
    scopes: Vec<HashMap<Rc<str>, Local>>,
    /// Errors found as scopes close (a local never used, a `var` never
    /// changed), with their lines: reported once the statement is
    /// otherwise checked, the earliest first.
    strict: Vec<(Pos, String)>,
    /// Which functions can suspend (see [`crate::effects`]), for this
    /// input.
    effects: Effects,
    /// The node of the effect of the input's top-level code.
    top_own: u32,
    /// What a function type written now gets as its effect.
    fn_effs: FnEffs,
    /// For a module's generated code: whether each import is async (its
    /// call suspends).
    pub host_async: Vec<bool>,
    /// Why the top-level code being checked must not suspend, if it must
    /// not: a module's.
    pub top_never: Option<String>,
    /// What each top-level `let` of the program reads or calls as it is
    /// set, and the impls it relies on, by its place in the program.
    set_from: BTreeMap<usize, BTreeSet<Rc<str>>>,
    /// The globals the code outside functions reads or calls, in the
    /// top-level statement being checked.
    reads: BTreeSet<Rc<str>>,
    /// The methods only their own file can call, in a package.
    pub private: crate::package::Private,
    /// The functions of interfaces that may be missing (`use optional`),
    /// each with its interface, and whether that has to be there to call it,
    /// or to be missing.
    pub optional: BTreeMap<Rc<str>, (Rc<str>, bool)>,
    /// The functions of the file's fakes, by their full names.
    pub faked: BTreeSet<Rc<str>>,
    /// The lines of the file's fakes, whose lets cannot be consts.
    pub fake_lines: Vec<std::ops::RangeInclusive<u32>>,
    /// Which of those interfaces are there, and which are missing, wherever
    /// the code being checked runs: an `if available Clock` or a `requires
    /// Clock` around it says so.
    /// It never changes while a component runs, so it is as true in a
    /// closure, which may run later.
    available: Known,
    /// Those that were there as the block being checked started: its
    /// functions can be called before the line they are on.
    available_at_start: Known,
    /// Those that some code checked so far needed.
    relied_on: BTreeSet<Rc<str>>,
    /// Whether `?` on a `Result<_, Str>` works in the top-level code: a
    /// module's, whose `Err` fails its start with the message.
    pub top_fails: bool,
    /// Whether the code being checked is a test's: `?` works there too, an
    /// `Err` failing the test.
    in_test: bool,
    /// Whether the top-level statement being checked runs as the program
    /// is built: a `const` or a `comptime assert` ([`crate::comptime`]).
    in_const: bool,
    /// The globals that are `const`s.
    consts: BTreeSet<Rc<str>>,
    /// Their values, once [`crate::comptime::build`] worked them out.
    pub built: Rc<crate::comptime::Constants>,
    /// Whether a top-level `let` of data may stay a `let`: in a REPL
    /// session, where nothing is built, and in `lang/parser`, which the
    /// seed parses, until a seed knows `const`.
    pub data_lets: bool,
    /// While checking for every error (`check_program_all`): the errors
    /// found so far, each with its line. A top-level statement with an
    /// error is skipped, and checking goes on with the next.
    collected: Option<Vec<(Pos, String)>>,
    /// Why the last unification failed, if an effect made it.
    eff_error: Option<String>,
    /// The calls of this input, to check once effects are solved that
    /// each one that can suspend is under an `await`, and only those.
    sites: Vec<Site>,
    /// The `await`s of this input: their lines.
    awaits: Vec<Pos>,
    /// The places of this input's `todo()` calls: code not written yet,
    /// which runs (and fails there), and which `squire check` lists and
    /// CI refuses (see [`crate::diag::in_ci`]).
    todos: Vec<Pos>,
    /// The types `todo()` calls gave: any the code does not pin down are
    /// `Nil` (a function whose body is only `todo()`, say).
    todo_types: Vec<Ty>,
    /// Results of functions of this input called before their bodies
    /// were checked, unknown then, with the callee and the line.
    unknown_results: Vec<(Ty, Rc<str>, Pos)>,
    /// The `await`s the code being checked is under, innermost last
    /// (none in a function's body until it has its own).
    under: Vec<usize>,
    /// Trait methods (impls' and defaults') of this input, by their names
    /// as effect parameters' owners: none may suspend by itself.
    trait_methods: Vec<Rc<str>>,
    globals: BTreeMap<Rc<str>, Global>,
    /// Records and enums defined so far (not the built-in ones).
    types: BTreeMap<Rc<str>, TypeInfo>,
    traits: BTreeMap<Rc<str>, TraitInfo>,
    /// Each impl, by its trait and its type's name.
    impls: BTreeMap<(Rc<str>, Rc<str>), Rc<ImplInfo>>,
    /// The trait each impl's method comes from, by the method's global
    /// name: `Point.show` is `Show`'s.
    owners: BTreeMap<Rc<str>, Rc<str>>,
    fns: Vec<FnCtx>,
    /// Loops at the top level, outside any function.
    top_loops: u32,
    /// The type parameters of the generic function being checked.
    generics: Rc<[Rc<str>]>,
    /// Local resources moved away, by scope depth and name, with the line
    /// they moved on: they cannot be used again.
    moved: Moved,
    /// The lists handed on by a variable that may go on using them, with
    /// its scope's depth: if it does, they share the items there.
    handed_on: Vec<(usize, Rc<str>, Uses)>,
    /// The `let` names for lists in places that can change.
    snapshots: Vec<Snapshot>,
    /// The `x?`s whose lists may be in a value that holds others of its
    /// type: see [`Checker::nests`].
    nested_tries: HashSet<*const Expr>,
    /// The fields of objects that are not in a place, like
    /// `find(id).lines`, and whether each is a var.
    object_fields: HashMap<*const Expr, bool>,
    /// Whether the code being checked is that of `Map.at`, whose result is
    /// the item where it is: `m[key]` shares it, if anything has to.
    in_map_at: bool,
    /// For each loop being checked, innermost last.
    loops_moved: Vec<LoopMoves>,
    /// What the function just checked uses that was lent to a function
    /// around it, if anything: see [`FnCtx::uses_lent`].
    last_fn_lent: Option<Rc<str>>,
    /// Closures that use a list lent to the function around them.
    lent_fns: HashMap<*const FnDef, Rc<str>>,
    /// Whether the code checked last never goes on to the next statement
    /// (it returned, broke out or continued), so what it moved does not
    /// count after it.
    diverges: bool,
    /// The type with a `where` whose own functions this is the code of: what
    /// they give as a Port has been checked.
    making: Option<Rc<str>>,
    /// Whether the input is the prelude, which defines the first types.
    in_prelude: bool,
    /// The type arguments chosen for generic functions in the current
    /// statement.
    instances: Vec<Instance>,
    /// Those that are resources, in the whole input: checked once it is
    /// known which functions can take one.
    given: Vec<Instance>,
    /// What the code of the inputs so far that can run again gives a
    /// resource, by whose it is: a function redefined has to take it still.
    gives: BTreeMap<User, BTreeSet<TypeParam>>,
    /// While finding out whether a type parameter of a function can stand
    /// for a resource: which.
    resource_param: Option<u32>,
    /// Generic classes made in the current statement: none may hold a
    /// resource through a type argument, as no class may.
    class_args: Vec<Ty>,
    /// Generic records made with `..base` in the current statement, with
    /// the line: none may turn out to hold a resource, which `..` would
    /// copy.
    copies: Vec<(Ty, Rc<str>, Pos)>,
    /// Lent variables moved while their type was still unknown, with the
    /// line: once the statement is checked, none may be a resource.
    lent_moves: Vec<(Ty, Rc<str>, Pos, Option<Lender>)>,
    /// Uses of what may have moved ([`Move::unsure`]), with the error each
    /// is if that type turns out to be a resource, once the statement is
    /// checked.
    unsure_uses: Vec<(Ty, Pos, String)>,
    /// The places lent to the match arms being checked, as a variable and
    /// its fields: `self.file`.
    lent_places: Vec<(Path, &'static str)>,
    /// The lists the loops being checked walk (a variable, or a field in
    /// one), with the depth of the variable's scope (`None`: a global).
    /// The list cannot change while a loop walks it; the run time checks
    /// what this cannot see, like a closure the loop calls.
    walked: Vec<(Path, Option<usize>)>,
    /// The traits each of them must have.
    bounds: Bounds,
    /// What `Self` is, in an impl.
    self_ty: Option<Ty>,
    /// The traits types must implement, to check at the end of the input.
    obligations: Vec<Obligation>,
    /// Whose code is being checked.
    user: User,
    /// Methods an impl lost, its trait having dropped them, this input.
    removed: BTreeSet<Rc<str>>,
    /// Globals that code stored by a top-level expression or assignment
    /// uses (`fs.push(fn() { y })`): nothing says where that code went, so
    /// their types are pinned.
    pinned: BTreeSet<Rc<str>>,
    /// The globals and types the code of the current top-level statement
    /// uses inside functions: code that reads them again later.
    uses: BTreeSet<Rc<str>>,
    /// The type wanted of the expression to be checked next, as far as it
    /// is known: which enum `.Red` in it is a case of.
    wanted: Option<Ty>,
    /// Where the code being checked is: the innermost expression (or
    /// else statement), where an error found now points.
    pos: Pos,
}

/// How a function's own effect and the function types in its signature
/// get their effects (see [`crate::effects`]).
enum Sig {
    /// A top-level function, by name: its parameters' function types are
    /// its effect parameters.
    Top(Rc<str>),
    /// A closure or local function: all fresh.
    Local,
    /// A trait's method: it suspends if a function it is passed does
    /// (each one an effect parameter); not otherwise, as no impl's method
    /// can suspend (not yet). A function type in its result can hold any
    /// function.
    Trait,
}

/// What a function type gets as its effect where it is written.
#[derive(Clone, Default)]
enum FnEffs {
    /// A fresh node: inside a function, or a closure's parameters.
    #[default]
    Fresh,
    /// It can suspend: in a trait method's result.
    Suspends,
    /// It never suspends: in a type definition, which outlives this input.
    /// A record or enum holds only functions that cannot suspend (not yet),
    /// so code can call what it holds anywhere.
    Never,
    /// Each one an effect parameter of the top-level function `name`: in
    /// its parameters' types. The nodes made so far.
    Params(Rc<str>, Vec<u32>),
    /// Each one an effect parameter of a trait's method, by number: in
    /// its parameters' types. How many so far.
    Count(u32),
}

/// The largest type the checker builds, in nodes: generic calls can double
/// a type's size each time.
pub const MAX_TYPE_SIZE: usize = 200;

/// The most types that the checker looks for in what a value holds.
const MAX_HELD: usize = 500;

/// The checker's lasting state, to put back when an input is undone.
#[derive(Clone)]
pub struct Saved {
    globals: BTreeMap<Rc<str>, Global>,
    types: BTreeMap<Rc<str>, TypeInfo>,
    traits: BTreeMap<Rc<str>, TraitInfo>,
    impls: BTreeMap<(Rc<str>, Rc<str>), Rc<ImplInfo>>,
    owners: BTreeMap<Rc<str>, Rc<str>>,
    pinned: BTreeSet<Rc<str>>,
    gives: BTreeMap<User, BTreeSet<TypeParam>>,
    defs: Defs,
}

impl Checker {
    /// The types noted so far.
    pub fn recorded(&self) -> &Recorded {
        &self.recorded
    }

    /// The trait that gives the global `name`, a method, if one does.
    pub fn owner(&self, name: &str) -> Option<&Rc<str>> {
        self.owners.get(name)
    }

    /// Every type's method `method` that a trait gives it, by global name.
    pub fn trait_methods_named(&self, method: &str) -> Vec<Rc<str>> {
        let named = |name: &&Rc<str>| name.split_once('.').is_some_and(|(_, m)| m == method);
        self.owners.keys().filter(named).cloned().collect()
    }

    fn note_expr(&mut self, expr: &Expr, ty: &Ty) {
        self.recording.exprs.insert(expr, ty.clone());
    }

    fn note_callee(&mut self, call: &Expr, ty: &Ty) {
        self.recording.callees.insert(call, ty.clone());
    }

    fn note_target(&mut self, value: &Expr, ty: &Ty) {
        self.recording.targets.insert(value, ty.clone());
    }

    fn note_fn(&mut self, def: &FnDef, ty: &Ty) {
        self.recording.fns.insert(def, ty.clone());
    }

    fn note_endless(&mut self, expr: &Expr) {
        self.recording.endless.insert(expr);
    }

    /// `ty` as the code this input recorded it for runs with it.
    fn runs(&self, ty: &Ty) -> Ty {
        self.plain(&self.zonk(ty))
    }

    /// Solve what this input recorded, and keep it.
    fn keep_recorded(&mut self) {
        let now = std::mem::take(&mut self.recording);
        let mut done = std::mem::take(&mut self.recorded);
        done.exprs
            .extend(now.exprs.into_iter().map(|(k, ty)| (k, self.runs(&ty))));
        done.callees
            .extend(now.callees.into_iter().map(|(k, ty)| (k, self.runs(&ty))));
        done.fns
            .extend(now.fns.into_iter().map(|(k, ty)| (k, self.runs(&ty))));
        done.targets
            .extend(now.targets.into_iter().map(|(k, ty)| (k, self.runs(&ty))));
        done.endless.extend(now.endless);
        done.looks.extend(now.looks.into_iter().map(|(k, names)| {
            let names = names.into_iter().map(|(name, ty)| (name, self.runs(&ty)));
            (k, names.collect())
        }));
        self.recorded = done;
    }

    pub fn globals(&self) -> &BTreeMap<Rc<str>, Global> {
        &self.globals
    }

    /// The lasting state, to [`restore`](Self::restore) if the program
    /// that was checked then fails to run.
    pub fn save(&self) -> Saved {
        Saved {
            globals: self.globals.clone(),
            types: self.types.clone(),
            traits: self.traits.clone(),
            impls: self.impls.clone(),
            owners: self.owners.clone(),
            pinned: self.pinned.clone(),
            gives: self.gives.clone(),
            defs: self.defs.clone(),
        }
    }

    pub fn restore(&mut self, saved: Saved) {
        self.globals = saved.globals;
        self.types = saved.types;
        self.traits = saved.traits;
        self.impls = saved.impls;
        self.owners = saved.owners;
        self.pinned = saved.pinned;
        self.gives = saved.gives;
        self.defs = saved.defs;
    }

    /// The traits defined so far.
    pub fn traits(&self) -> &BTreeMap<Rc<str>, TraitInfo> {
        &self.traits
    }

    /// The impls defined so far.
    pub fn impls(&self) -> impl Iterator<Item = &ImplInfo> {
        self.impls.values().map(|i| &**i)
    }

    /// The records and enums defined so far.
    pub fn types(&self) -> &BTreeMap<Rc<str>, TypeInfo> {
        &self.types
    }

    /// The record or enum `name`, built in or defined.
    pub fn type_info(&self, name: &str) -> Option<TypeInfo> {
        self.types.get(name).cloned()
    }

    /// `ty`, or the type it is some of the values of, if it is made with a
    /// `where`: what can be done with a Port is what can be with a U16.
    pub fn base(&self, ty: &Ty) -> Ty {
        let ty = self.resolve(ty);
        match self.refined(&ty) {
            Some(base) => base.clone(),
            None => ty,
        }
    }

    /// The type that `ty` (solved) is some of the values of.
    fn refined(&self, ty: &Ty) -> Option<&Ty> {
        match ty {
            Ty::Named(name, _) => match &self.types.get(name)?.body {
                Body::Refined(base) => Some(base),
                _ => None,
            },
            _ => None,
        }
    }

    /// `ty` as code runs with it: a Port, anywhere in it, is a U16.
    pub fn plain(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::List(item) => Ty::list(self.plain(item)),
            Ty::Iter(item, eff) => Ty::iter_eff(self.plain(item), eff.clone()),
            Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| self.plain(p)).collect()),
            Ty::Fn(params, ret, eff) => Ty::func_eff(
                params.iter().map(|p| self.plain(p)).collect(),
                self.plain(ret),
                eff.clone(),
            ),
            Ty::Named(name, args) => match self.refined(ty) {
                Some(base) => base.clone(),
                None => Ty::Named(name.clone(), args.iter().map(|a| self.plain(a)).collect()),
            },
            ty => ty.clone(),
        }
    }

    /// The class of `ty`, if it has `invariant`s.
    fn ruled(&self, ty: &Ty) -> Option<Rc<str>> {
        let Ty::Named(name, _) = self.resolve(ty) else {
            return None;
        };
        let info = self.types.get(&name)?;
        (info.class && info.rules.is_some()).then_some(name)
    }

    /// Whether what is done to the object `base` is checked when the method
    /// it is in returns: it is the method's own, which still has it then.
    fn checked_at_end(&self, base: &Expr) -> bool {
        // A function in the method can run after it.
        let inside = self.fns.last().map_or(0, |f| f.base);
        is_self(base)
            && self
                .local_at("self")
                .is_some_and(|(depth, local)| depth >= inside && !(local.own && self.affine(&local.ty)))
    }

    /// Why the field `field` of `base`, an object of the `class` that has an
    /// invariant, cannot change here, where nothing would check it.
    fn unchecked_change(&self, class: &str, base: &Expr, field: &str) -> String {
        if !is_self(base) {
            return format!(
                "{class} has an invariant, so only its own methods change its {field} like this: assign to it, or add a method that does this"
            );
        }
        let why = match self.local_at("self") {
            Some((depth, _)) if depth >= self.fns.last().map_or(0, |f| f.base) => {
                "this one takes its object for good: take self without own"
            }
            _ => {
                "the function in this one can run after that: change it in the method itself, in a for loop, say"
            }
        };
        format!("{class} has an invariant, which its methods check as they return, but {why}")
    }

    /// Check a top-level `program`. On success its globals are defined;
    /// on failure nothing changes, and the error is the first found.
    pub fn check_program(&mut self, program: &Block) -> Result<Vec<Shown>, TypeError> {
        self.collected = None;
        self.check_top(program).map_err(|mut errors| errors.remove(0))
    }

    /// Check a top-level `program` for every error, not only the first:
    /// a top-level statement (a function, say) with an error is skipped,
    /// and the next is checked. The errors come in line order. On success
    /// its globals are defined; on failure nothing changes.
    ///
    /// The checks over the whole input (which calls need `await`, integer
    /// literals that fit no type, trait obligations, Iters that recurse)
    /// run only once no statement has an error: a skipped statement
    /// leaves them too little to go on, and they would report errors that
    /// only follow from it.
    pub fn check_program_all(&mut self, program: &Block) -> Result<Vec<Shown>, Vec<TypeError>> {
        self.collected = Some(Vec::new());
        let result = self.check_top(program);
        self.collected = None;
        result
    }

    fn check_top(&mut self, program: &Block) -> Result<Vec<Shown>, Vec<TypeError>> {
        let saved = self.save();
        self.in_prelude = self.types.is_empty();
        self.recording = Recorded::default();
        self.clear_vars();
        self.scopes.clear();
        self.strict.clear();
        self.fns.clear();
        self.sites.clear();
        self.awaits.clear();
        self.todos.clear();
        self.set_from.clear();
        self.todo_types.clear();
        self.unknown_results.clear();
        self.under.clear();
        self.top_loops = 0;
        self.clear_generics();
        self.obligations.clear();
        self.removed.clear();
        self.moved.clear();
        self.handed_on.clear();
        self.snapshots.clear();
        self.nested_tries.clear();
        self.object_fields.clear();
        self.available.clear();
        self.relied_on.clear();
        self.diverges = false;
        self.instances.clear();
        self.given.clear();
        self.class_args.clear();
        self.copies.clear();
        self.lent_moves.clear();
        self.unsure_uses.clear();
        self.lent_fns.clear();
        self.last_fn_lent = None;
        self.loops_moved.clear();
        self.lent_places.clear();
        self.walked.clear();
        self.user = User::Now;
        self.pos = program.stmts.first().map_or(Pos::line(1), |s| s.pos);
        let result = match self.top(program) {
            // Errors found and skipped: the passes over the whole input
            // would only find more of the same.
            Ok(_) if self.collected.as_ref().is_some_and(|c| !c.is_empty()) => Err(String::new()),
            Ok((shown, used_at)) => self
                .settle_literals()
                .and_then(|()| self.solve_effects())
                .and_then(|()| self.iters_do_not_recurse(program))
                .and_then(|()| self.check_awaits())
                .and_then(|()| self.check_given(program))
                .and_then(|()| self.lets_are_set(program))
                .and_then(|()| self.commit(program, &saved, &used_at))
                .and_then(|()| {
                    self.keep_recorded();
                    self.contracts_are_pure(program)?;
                    self.consts_are_built(program)?;
                    self.data_is_const(program)?;
                    self.note_keepers(program).map_err(|(pos, message)| {
                        self.pos = pos;
                        message
                    })
                })
                .and_then(|()| self.eqs_are_pure(program))
                .map(|()| shown),
            Err(e) => Err(e),
        };
        self.in_prelude = false;
        match result {
            Ok(shown) => Ok(shown.iter().map(|s| self.shown(s)).collect()),
            Err(message) => {
                self.recording = Recorded::default();
                let mut errors: Vec<TypeError> = match self.collected.take() {
                    Some(found) if !found.is_empty() => found
                        .into_iter()
                        .map(|(pos, message)| TypeError::new(pos, message))
                        .collect(),
                    _ => vec![TypeError::new(self.pos, message)],
                };
                errors.sort_by_key(|e| e.at());
                // A type's `where` is the code of two functions.
                errors.dedup_by_key(|e| e.at());
                self.restore(saved);
                Err(errors)
            }
        }
    }

    /// Check the top-level statements, for what each shows (with types
    /// that may still have unknowns in them), and where each global is
    /// first used by code that keeps it: the statement and its name.
    #[allow(clippy::type_complexity)]
    fn top(
        &mut self,
        program: &Block,
    ) -> Checked<(Vec<(Shown, Option<Ty>)>, BTreeMap<Rc<str>, (usize, String)>)> {
        self.hoist(program)?;
        let mut shown = Vec::new();
        let mut used_at = BTreeMap::new();
        for (i, stmt) in program.stmts.iter().enumerate() {
            match self.top_stmt(i, stmt, &mut used_at) {
                Ok(show) => shown.push(show),
                Err(error) if self.collected.is_some() => self.skip(stmt, error),
                Err(error) => return Err(error),
            }
        }
        self.user = User::Now;
        if self.collected.as_ref().is_some_and(|c| !c.is_empty()) {
            return Ok((shown, used_at));
        }
        self.check_obligations()?;
        self.types_keep_their_keys()?;
        Ok((shown, used_at))
    }

    /// Fail if a module's `let` calls a function, itself or through
    /// others, that reads a `let` or `var` which is set after it.
    fn lets_are_set(&mut self, program: &Block) -> Checked<()> {
        let mut places: BTreeMap<&Rc<str>, usize> = BTreeMap::new();
        for (i, stmt) in program.stmts.iter().enumerate() {
            if matches!(stmt.kind, StmtKind::Let(..) | StmtKind::Unpack(..)) {
                places.extend(defined_names(&stmt.kind).into_iter().map(|name| (name, i)));
            }
        }
        // What a call through a trait, or `==`, may run: the impl's methods.
        let mut run: BTreeMap<Rc<str>, Vec<Rc<str>>> = BTreeMap::new();
        for (of, key) in self.impls.keys() {
            let methods = self.traits.get(of).into_iter().flat_map(|t| &t.methods);
            run.insert(
                impl_tag(of, key),
                methods.map(|m| format!("{key}.{}", m.name).into()).collect(),
            );
        }
        for (&i, from) in &self.set_from {
            // A module's: only their functions can use a let further down.
            if !defined_names(&program.stmts[i].kind)
                .iter()
                .any(|n| n.contains('/'))
            {
                continue;
            }
            let mut seen: BTreeSet<Rc<str>> = BTreeSet::new();
            // Each with the function the `let` calls to reach it.
            let mut next: Vec<(Rc<str>, Rc<str>)> = from.iter().map(|f| (f.clone(), f.clone())).collect();
            while let Some((name, through)) = next.pop() {
                match places.get(&name) {
                    Some(&at) if at > i => {
                        let stmt = &program.stmts[i];
                        self.pos = stmt.pos;
                        return Err(format!(
                            "{} is set before {name} (line {}), which {through} reads: define {name} first",
                            defined_names(&stmt.kind)[0],
                            program.stmts[at].pos.line
                        ));
                    }
                    Some(_) => {}
                    None if seen.insert(name.clone()) => {
                        let uses = self.globals.get(&name).into_iter().flat_map(|g| &g.uses);
                        next.extend(uses.map(|u| (u.clone(), through.clone())));
                        for method in run.get(&name).into_iter().flatten() {
                            let called = if through == name { method } else { &through };
                            next.push((method.clone(), called.clone()));
                        }
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    /// Fail if a type defined earlier holds a `Map` (or another type that
    /// asks `Eq`, `Hash` or `Ord` of its arguments) whose key this input
    /// changed so that it lacks it.
    fn types_keep_their_keys(&self) -> Checked<()> {
        for (name, info) in &self.types {
            for ty in info.body.types() {
                self.args_have_traits(ty, info)
                    .map_err(|e| format!("{e} ({name} needs it)"))?;
            }
        }
        Ok(())
    }

    /// Fail if a type written in `ty`, which `holder` holds, lacks a
    /// built-in trait it is asked for.
    fn args_have_traits(&self, ty: &Ty, holder: &TypeInfo) -> Checked<()> {
        match ty {
            Ty::List(item) | Ty::Iter(item, _) => self.args_have_traits(item, holder),
            Ty::Tuple(parts) => parts.iter().try_for_each(|p| self.args_have_traits(p, holder)),
            Ty::Fn(params, ret, _) => {
                params.iter().try_for_each(|p| self.args_have_traits(p, holder))?;
                self.args_have_traits(ret, holder)
            }
            Ty::Named(name, args) => {
                if let Some(info) = self.type_info(name) {
                    for (arg, bounds) in args.iter().zip(info.bounds.iter()) {
                        for which in bounds.iter().filter_map(|b| Auto::named(b)) {
                            let needs = Needs {
                                generics: &holder.generics,
                                bounds: &holder.bounds,
                            };
                            which.check(self, arg, &needs, &mut Looked::default())?;
                        }
                    }
                }
                args.iter().try_for_each(|a| self.args_have_traits(a, holder))
            }
            _ => Ok(()),
        }
    }

    /// Check the top-level statement `stmt`, the `i`th, for what it shows.
    #[allow(clippy::type_complexity)]
    fn top_stmt(
        &mut self,
        i: usize,
        stmt: &Stmt,
        used_at: &mut BTreeMap<Rc<str>, (usize, String)>,
    ) -> Checked<(Shown, Option<Ty>)> {
        self.pos = stmt.pos;
        self.uses.clear();
        self.reads.clear();
        self.in_const = stmt.comptime;
        if let (true, StmtKind::Let(name, ..)) = (stmt.comptime, &stmt.kind) {
            self.consts.insert(name.clone());
        }
        let obliged = self.obligations.len();
        // The globals this statement defines whose code reads what
        // it uses again later; none if code it stores could be
        // anywhere (an expression or an assignment).
        let mut users: Option<Vec<Rc<str>>> = Some(Vec::new());
        self.user = match &stmt.kind {
            StmtKind::Let(..) | StmtKind::Fn(_) | StmtKind::Unpack(..) => {
                User::Global(defined_names(&stmt.kind)[0].clone())
            }
            StmtKind::Trait(def) => User::Trait(def.name.clone()),
            _ => User::Stored,
        };
        let show = match &stmt.kind {
            StmtKind::Expr(expr) => {
                let ty = self.expr(expr)?;
                users = None;
                (Shown::Nothing, Some(ty))
            }
            StmtKind::Let(..) | StmtKind::Fn(_) => {
                let name = defined_names(&stmt.kind)[0];
                self.stmt(&stmt.kind)?;
                let uses = std::mem::take(&mut self.uses);
                self.globals.get_mut(name).expect("defined").uses = uses;
                users = Some(vec![name.clone()]);
                match &stmt.kind {
                    StmtKind::Fn(def) if def.is_check() => (Shown::Nothing, None),
                    _ => (Shown::Defined(name.clone(), String::new()), None),
                }
            }
            // Each global it defines uses what the statement does.
            StmtKind::Unpack(..) => {
                let names = defined_names(&stmt.kind);
                self.stmt(&stmt.kind)?;
                let uses = std::mem::take(&mut self.uses);
                for name in &names {
                    self.globals.get_mut(*name).expect("defined").uses = uses.clone();
                }
                users = Some(names.iter().map(|n| (*n).clone()).collect());
                let shown = names.iter().map(|n| ((*n).clone(), String::new())).collect();
                (Shown::DefinedAll(shown), None)
            }
            StmtKind::Type(def) => {
                let kind = match def.body {
                    TypeBody::Record(_) => "record",
                    TypeBody::Class(_) => "class",
                    TypeBody::Resource(_) => "resource",
                    TypeBody::Enum(_) => "enum",
                    TypeBody::Refined(_) => "type",
                };
                let params = if def.generics.is_empty() {
                    String::new()
                } else {
                    format!("<{}>", def.generics.join(", "))
                };
                (Shown::Note(format!("{kind} {}{params}", def.name)), None)
            }
            StmtKind::Trait(def) => {
                self.trait_defaults(def)?;
                let uses = std::mem::take(&mut self.uses);
                for name in &uses {
                    used_at
                        .entry(name.clone())
                        .or_insert((i, format!("trait {}", def.name)));
                }
                self.traits.get_mut(&def.name).expect("defined").uses = uses;
                (Shown::Note(format!("trait {}", def.name)), None)
            }
            StmtKind::Impl(def) => {
                users = Some(self.impl_bodies(def)?);
                (Shown::Note(format!("impl {}", def.title())), None)
            }
            // It keeps nothing, so what it uses may change after it.
            StmtKind::Test(name, body) => {
                self.test(body)?;
                (Shown::Test(name.clone()), None)
            }
            kind => {
                self.stmt(kind)?;
                users = None;
                (Shown::Nothing, None)
            }
        };
        self.in_const = false;
        if stmt.comptime || matches!(stmt.kind, StmtKind::Let(..) | StmtKind::Unpack(..)) {
            let mut from = std::mem::take(&mut self.reads);
            for name in defined_names(&stmt.kind) {
                from.extend(self.globals.get(name).into_iter().flat_map(|g| g.uses.clone()));
            }
            self.set_from.insert(i, from);
            for o in &mut self.obligations[obliged..] {
                o.let_at = Some(i);
            }
        }
        match users {
            Some(users) => {
                for user in users {
                    for name in &self.globals[&user].uses {
                        used_at.entry(name.clone()).or_insert((i, user.to_string()));
                    }
                }
            }
            // Expression and assignment statements can store
            // functions anywhere: what those use is pinned.
            None => {
                let uses = std::mem::take(&mut self.uses);
                self.pinned.extend(uses.iter().cloned());
                for name in uses {
                    used_at
                        .entry(name)
                        .or_insert((i, format!("code stored on line {}", stmt.pos.line)));
                }
            }
        }
        self.check_instances()?;
        match &mut self.collected {
            Some(found) => found.append(&mut self.strict),
            None => {
                if let Some((line, error)) = self.strict.drain(..).min() {
                    self.pos = line;
                    return Err(error);
                }
            }
        }
        Ok(show)
    }

    /// Check a test's body. Like top-level code, but it can suspend even
    /// where a module's top-level code cannot, and its `?` on an `Err`
    /// fails it.
    fn test(&mut self, body: &At<Expr>) -> Checked<()> {
        let own = self.effects.fresh();
        let top = std::mem::replace(&mut self.top_own, own);
        self.in_test = true;
        // A test calls the file's functions as code that has asked does, so
        // it has to have fakes of what they call.
        let interfaces = self.optional.values().map(|(interface, _)| interface);
        self.available = interfaces.map(|i| (i.clone(), true)).collect();
        let ty = self.expr(body);
        self.available.clear();
        self.in_test = false;
        self.top_own = top;
        let Expr::Block(block) = &body.node else {
            return ty.map(|_| ());
        };
        self.block_value_unused(block, &ty?)
    }

    /// Note `error` in the top-level statement `stmt` and go on as if it
    /// were not there: what it was checking is dropped, and the globals
    /// it defines get a type that fits anything, so their users are
    /// checked without errors that only follow from this one.
    fn skip(&mut self, stmt: &Stmt, error: String) {
        let line = self.pos;
        if let Some(found) = &mut self.collected {
            found.push((line, error));
            // Errors found in it before this one (a nested function's
            // unused local, say) stand too.
            found.append(&mut self.strict);
        }
        self.reset_statement();
        // A type of any type, `<T> T`: each use gets a fresh one, so no
        // two uses can disagree about it.
        if matches!(stmt.kind, StmtKind::Let(..) | StmtKind::Unpack(..)) {
            for name in defined_names(&stmt.kind) {
                if !self.globals.contains_key(name) {
                    self.globals.insert(
                        name.clone(),
                        Global {
                            scheme: Scheme {
                                params: Rc::new([Rc::from("T")]),
                                bounds: Rc::new([Rc::new([]) as Rc<[Rc<str>]>]),
                                ty: Ty::Param(0),
                                effects: 0,
                            },
                            kind: Kind::Let,
                            uses: BTreeSet::new(),
                            static_fn: false,
                            owns: Rc::new([]),
                            slots: None,
                            moves: Rc::new([]),
                            changes: None,
                            given: false,
                            requires: Rc::new([]),
                            checks_caller: false,
                        },
                    );
                }
            }
        }
    }

    /// Forget what checking a top-level statement left behind.
    fn reset_statement(&mut self) {
        self.in_const = false;
        self.scopes.clear();
        self.strict.clear();
        self.fns.clear();
        self.under.clear();
        self.top_loops = 0;
        self.moved.clear();
        self.handed_on.clear();
        self.snapshots.clear();
        self.nested_tries.clear();
        self.object_fields.clear();
        self.available.clear();
        self.relied_on.clear();
        self.diverges = false;
        self.lent_moves.clear();
        self.unsure_uses.clear();
        self.lent_fns.clear();
        self.last_fn_lent = None;
        self.loops_moved.clear();
        self.lent_places.clear();
        self.walked.clear();
        self.clear_generics();
    }

    /// Note the generic resources that code giving a resource to `given` can
    /// make to hold it. Such a value may be anywhere, so from now on its
    /// `drop` has to take one.
    fn keep_drops(&mut self, given: TypeParam) {
        let mut seen = BTreeSet::new();
        self.refusal_from(&given, &mut seen);
        let drops = seen.into_iter().filter(|(f, _)| f.ends_with(".drop"));
        self.gives.entry(User::Stored).or_default().extend(drops);
    }

    /// Solve what is left, check that every new global has a known type and
    /// that no global changed its type under a user. `saved` are the globals
    /// from before.
    fn commit(
        &mut self,
        program: &Block,
        saved: &Saved,
        used_at: &BTreeMap<Rc<str>, (usize, String)>,
    ) -> Checked<()> {
        let mut defined: BTreeSet<Rc<str>> = BTreeSet::new();
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Impl(def) => defined.extend(self.impl_globals(def)),
                kind => defined.extend(defined_names(kind).into_iter().cloned()),
            }
        }
        // Traits and impls this input defines.
        let traits_now: BTreeSet<&Rc<str>> = program
            .stmts
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Trait(def) => Some(&def.name),
                _ => None,
            })
            .collect();
        let impls_now: BTreeSet<(Rc<str>, Rc<str>)> = program
            .stmts
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Impl(def) => Some((def.trait_name.clone(), def.target.clone())),
                _ => None,
            })
            .collect();
        // A user, as the person wrote it: an impl's method is its impl.
        let user_name = |user: &Rc<str>| -> String {
            match saved.owners.get(user) {
                Some(owner) => {
                    let key = user.split_once('.').map_or(&**user, |(k, _)| k);
                    saved
                        .impls
                        .get(&(owner.clone(), Rc::from(key)))
                        .map_or_else(|| user.to_string(), |info| format!("impl {}", info.title))
                }
                None => user.to_string(),
            }
        };
        let dedup = |users: Vec<String>| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for user in users {
                if !out.contains(&user) {
                    out.push(user);
                }
            }
            out
        };
        // Earlier traits whose default methods use `name`, or whose
        // methods' types mention it.
        let trait_users = |name: &str| -> Vec<String> {
            saved
                .traits
                .iter()
                .filter(|(t, info)| {
                    !traits_now.contains(t)
                        && (info.uses.contains(name) || info.methods.iter().any(|m| m.scheme.mentions(name)))
                })
                .map(|(t, _)| format!("trait {t}"))
                .collect()
        };
        for name in &defined {
            let global = &self.globals[name];
            let ty = self.zonk(&global.scheme.ty);
            if ty.has_vars() {
                let line = program
                    .stmts
                    .iter()
                    .find(|s| self.defines(&s.kind, name))
                    .map_or(Pos::line(1), |s| s.pos);
                self.pos = line;
                return Err(format!(
                    "cannot tell the type of {name} ({}): add a type, like let xs: List<Int> = []",
                    ty.show(&global.scheme.params)
                ));
            }
            // A global variable's functions are no function's effect
            // parameters.
            let ty = match global.kind {
                Kind::Fn => ty,
                _ => effects::zonk_effects(&self.effects, &ty, false),
            };
            let scheme = Scheme {
                params: global.scheme.params.clone(),
                bounds: global.scheme.bounds.clone(),
                ty,
                effects: global.scheme.effects,
            };
            if let Some(old) = saved.globals.get(name)
                && (old.scheme != scheme
                    || old.owns != global.owns
                    || old.slots != global.slots
                    || (global.changes.is_some() && old.changes.is_none()))
            {
                let def = program
                    .stmts
                    .iter()
                    .position(|s| self.defines(&s.kind, name))
                    .unwrap_or(0);
                // Earlier inputs' globals that use it, unless redefined now.
                let mut users: Vec<String> = saved
                    .globals
                    .iter()
                    .filter(|(user, g)| g.uses.contains(name) && !defined.contains(*user) && *user != name)
                    .map(|(user, _)| user_name(user))
                    .collect();
                users.extend(trait_users(name));
                let mut users = dedup(users);
                // This input's code that used it before a `let` changed it
                // (a `fn`'s new type holds from the input's start).
                let by_let = matches!(program.stmts[def].kind, StmtKind::Let(..) | StmtKind::Unpack(..));
                if let Some((at, user)) = used_at.get(name)
                    && by_let
                    && *at < def
                    && **user != **name
                {
                    users.push(user.clone());
                }
                if saved.pinned.contains(name) {
                    users.push("code stored by an earlier input".into());
                }
                if !users.is_empty() {
                    self.pos = program.stmts[def].pos;
                    let change = if old.scheme != scheme {
                        format!("would change type from {} to {scheme}", old.scheme)
                    } else if old.owns != global.owns {
                        "would take its own parameters differently".to_string()
                    } else if old.slots != global.slots {
                        "would change the names or defaults its calls rely on".to_string()
                    } else {
                        "would change the Bytes it is given".to_string()
                    };
                    return Err(format!(
                        "{name} {change}, but {} {} it: redefine {} too, in the same input{}",
                        users.join(", "),
                        if users.len() == 1 { "uses" } else { "use" },
                        if users.len() == 1 { "it" } else { "them" },
                        if by_let { ", after it" } else { "" },
                    ));
                }
            }
            self.globals.get_mut(name).expect("defined").scheme = scheme;
        }
        // Code of earlier inputs that gives a function a resource, unless
        // redefined now: the function has to take one still.
        self.gives.retain(|user, _| match user {
            User::Global(name) => !defined.contains(name) && !self.removed.contains(name),
            User::Trait(name) => !traits_now.contains(name),
            User::Now | User::Stored => true,
        });
        for (user, given) in &self.gives {
            for given in given {
                let (f, param) = given;
                // One its type no longer has is no value's.
                let known = self.globals.get(f);
                if known.is_some_and(|g| *param >= g.scheme.params.len()) || self.refusal(given).is_none() {
                    continue;
                }
                let stmt = program.stmts.iter().find(|s| self.defines(&s.kind, f));
                self.pos = stmt.or(program.stmts.first()).map_or(self.pos, |s| s.pos);
                let (user, instead) = match user {
                    User::Global(name) => {
                        let user = user_name(name);
                        let instead = format!(": redefine {user} too, in the same input");
                        (user, instead)
                    }
                    User::Trait(name) => (
                        format!("trait {name}"),
                        format!(": redefine trait {name} too, in the same input"),
                    ),
                    User::Now | User::Stored => ("code of an earlier input".into(), String::new()),
                };
                return Err(format!(
                    "{f} would not take a resource, but {user} gives it one{instead}"
                ));
            }
        }
        for given in std::mem::take(&mut self.given) {
            // A drop's is kept below, whoever gives it.
            if given.user != User::Now && !given.f.ends_with(".drop") {
                let gives = self.gives.entry(given.user.clone()).or_default();
                gives.insert((given.f.clone(), given.param));
            }
            self.keep_drops((given.f, given.param));
        }
        // A function defined again may make resources its old code did not.
        for given in self.gives.values().flatten().cloned().collect::<Vec<_>>() {
            self.keep_drops(given);
        }
        // A type that changes takes the code that uses it along: its values
        // and the functions that make or look into them.
        for stmt in &program.stmts {
            let StmtKind::Type(def) = &stmt.kind else {
                continue;
            };
            let name = &def.name;
            let Some(old) = saved.types.get(name) else {
                continue;
            };
            let new = &self.types[name];
            if old.body == new.body
                && old.params == new.params
                && old.bounds == new.bounds
                && old.class == new.class
                && old.resource == new.resource
                && old.vars == new.vars
                && same_constants(&old.defaults, &new.defaults)
                && rules::same(old.rules.as_deref(), new.rules.as_deref())
            {
                continue;
            }
            // The types that hold it, as they were, change with it: a
            // value of one may hold a value of the old shape.
            let mut changed = vec![name.clone()];
            let mut i = 0;
            while i < changed.len() {
                let inner = changed[i].clone();
                for (outer, info) in &saved.types {
                    if !changed.contains(outer) && info.body.mentions(&inner) {
                        changed.push(outer.clone());
                    }
                }
                i += 1;
            }
            let users: Vec<String> = saved
                .globals
                .iter()
                .filter(|(user, g)| {
                    !defined.contains(*user)
                        && !self.removed.contains(*user)
                        && changed
                            .iter()
                            .any(|name| g.uses.contains(name) || g.scheme.mentions(name))
                })
                .map(|(user, _)| user_name(user))
                .collect();
            let mut users = dedup(users);
            for name in &changed {
                for user in trait_users(name) {
                    if !users.contains(&user) {
                        users.push(user);
                    }
                }
            }
            if changed.iter().any(|name| saved.pinned.contains(name)) {
                users.push("code stored by an earlier input".into());
            }
            if !users.is_empty() {
                self.pos = stmt.pos;
                return Err(format!(
                    "{name} would change, but {} {} it: redefine {} too, in the same input",
                    users.join(", "),
                    if users.len() == 1 { "uses" } else { "use" },
                    if users.len() == 1 { "it" } else { "them" },
                ));
            }
        }
        // A method that an impl or a type's definition gave goes only if nothing uses it.
        for name in self.removed.clone() {
            if defined.contains(&name) {
                continue;
            }
            let mut users: Vec<String> = saved
                .globals
                .iter()
                .filter(|(user, g)| {
                    g.uses.contains(&name) && !defined.contains(*user) && !self.removed.contains(*user)
                })
                .map(|(user, _)| user_name(user))
                .collect();
            users.extend(trait_users(&name));
            if saved.pinned.contains(&name) {
                users.push("code stored by an earlier input".into());
            }
            let users = dedup(users);
            if !users.is_empty() {
                let line = program
                    .stmts
                    .iter()
                    .find(|s| {
                        let ty = match &s.kind {
                            StmtKind::Impl(def) => &def.target,
                            StmtKind::Type(def) => &def.name,
                            _ => return false,
                        };
                        name.starts_with(&format!("{ty}."))
                    })
                    .map_or(self.pos, |s| s.pos);
                self.pos = line;
                let why = match saved.globals.get(&name) {
                    Some(global) if global.given => "its type no longer giving it",
                    _ => "its trait no longer having it",
                };
                return Err(format!(
                    "{name} would go, {why}, but {} {} it: redefine {} too, in the same input",
                    users.join(", "),
                    if users.len() == 1 { "uses" } else { "use" },
                    if users.len() == 1 { "it" } else { "them" },
                ));
            }
        }
        // A trait that changes takes along its impls and the code that
        // uses it. So does an impl whose type's arguments need more
        // traits now: code that relied on it, noted in its uses.
        for stmt in &program.stmts {
            let (name, what, impls) = match &stmt.kind {
                StmtKind::Trait(def) => {
                    let Some(old) = saved.traits.get(&def.name) else {
                        continue;
                    };
                    if old.methods == self.traits[&def.name].methods {
                        continue;
                    }
                    (&def.name, def.name.to_string(), true)
                }
                StmtKind::Impl(def) => {
                    let key = (def.trait_name.clone(), def.target.clone());
                    let Some(old) = saved.impls.get(&key) else {
                        continue;
                    };
                    let new = &self.impls[&key].arg_bounds;
                    let tighter = new
                        .iter()
                        .zip(&old.arg_bounds)
                        .any(|(new, old)| new.iter().any(|b| !old.contains(b)));
                    if !tighter {
                        continue;
                    }
                    (&def.trait_name, format!("impl {}", def.title()), false)
                }
                _ => continue,
            };
            let mut users: Vec<String> = Vec::new();
            if impls {
                users.extend(
                    saved
                        .impls
                        .iter()
                        .filter(|(key, _)| key.0 == *name && !impls_now.contains(*key))
                        .map(|(_, info)| format!("impl {}", info.title)),
                );
            }
            // What code notes in its uses: the trait, or this impl.
            let used: Rc<str> = match &stmt.kind {
                StmtKind::Impl(def) => impl_tag(&def.trait_name, &def.target),
                _ => name.clone(),
            };
            users.extend(
                saved
                    .globals
                    .iter()
                    .filter(|(user, g)| {
                        !defined.contains(*user)
                            && (saved.owners.get(*user) != Some(name) || !impls)
                            && (g.uses.contains(&used) || (impls && g.scheme.mentions(name)))
                    })
                    .map(|(user, _)| user_name(user)),
            );
            users.extend(trait_users(&used));
            let mut users = dedup(users);
            if saved.pinned.contains(&used) {
                users.push("code stored by an earlier input".into());
            }
            if !users.is_empty() {
                self.pos = stmt.pos;
                return Err(format!(
                    "{what} would change, but {} {} it: redefine {} too, in the same input",
                    users.join(", "),
                    if users.len() == 1 { "uses" } else { "use" },
                    if users.len() == 1 { "it" } else { "them" },
                ));
            }
        }
        Ok(())
    }

    /// What a statement shows, once checked.
    fn shown(&self, shown: &(Shown, Option<Ty>)) -> Shown {
        match shown {
            (Shown::Defined(name, _), _) => {
                Shown::Defined(name.clone(), self.globals[name].scheme.to_string())
            }
            (Shown::DefinedAll(defined), _) => Shown::DefinedAll(
                defined
                    .iter()
                    .map(|(name, _)| (name.clone(), self.globals[name].scheme.to_string()))
                    .collect(),
            ),
            (_, Some(ty)) => {
                let ty = self.zonk(ty);
                match ty {
                    Ty::Nil => Shown::Nothing,
                    ty => Shown::Value(ty.show(&self.generics).to_string()),
                }
            }
            (shown, None) => shown.clone(),
        }
    }

    /// Whether `name` is a trait, built in ([`Auto`]) or defined.
    fn is_trait(&self, name: &str) -> bool {
        Auto::named(name).is_some() || self.traits.contains_key(name)
    }

    /// Note that the code being checked uses the type `name`, if it is in a
    /// function: if the type changes, that code must change with it.
    fn use_type(&mut self, name: &Rc<str>) {
        if !self.fns.is_empty() && !BUILT_IN_TYPES.contains(&&**name) {
            self.uses.insert(name.clone());
        }
    }

    /// The type of an expression, without running it (`:type`).
    pub fn type_of(&mut self, expr: &At<Expr>) -> Result<String, TypeError> {
        let saved = self.save();
        self.clear_vars();
        self.scopes.clear();
        self.fns.clear();
        let result = self
            .expr(expr)
            .and_then(|ty| self.settle_literals().map(|()| self.zonk(&ty).to_string()));
        self.restore(saved);
        result.map_err(|message| TypeError::new(self.pos, message))
    }

    // Unification.

    fn clear_vars(&mut self) {
        self.subst.clear();
        self.can_be.clear();
        self.todo_types.clear();
        self.lists.clear();
        self.type_args.clear();
        self.literals.clear();
        self.negated.clear();
        self.effects.clear();
        self.top_own = self.effects.fresh();
        if let Some(why) = &self.top_never {
            let _ = self.effects.pin_never(self.top_own, why.as_str().into());
        }
        self.eff_error = None;
        self.trait_methods.clear();
    }

    // Effects: which functions can suspend.

    /// Note a call whose effect is `eff`, for [`Checker::check_awaits`].
    fn site(&mut self, eff: Eff, what: &str) {
        self.sites.push(Site {
            eff,
            pos: self.pos,
            what: what.into(),
            under: self.under.last().copied(),
        });
    }

    /// Once effects are solved: a call that can suspend needs `await`,
    /// and an `await` needs a call that can suspend. The error is the
    /// first by line.
    fn check_awaits(&mut self) -> Checked<()> {
        let mut used = vec![false; self.awaits.len()];
        let mut errors: Vec<(Pos, String)> = Vec::new();
        for site in &self.sites {
            let suspends = match &site.eff {
                Eff::Node(n) => self.effects.may_suspend(*n),
                eff => !eff.is_never(),
            };
            match (suspends, site.under) {
                (true, Some(at)) => used[at] = true,
                (true, None) if &*site.what == LOOP_ITER => errors.push((
                    site.pos,
                    "this loop's Iter can suspend as it makes its items, so the loop needs `await`: for await x in ..."
                        .into(),
                )),
                (true, None) => errors.push((
                    site.pos,
                    format!(
                        "{} can suspend, so its call needs `await` before it: other tasks may run while it waits",
                        site.what
                    ),
                )),
                (false, _) => {}
            }
        }
        for (line, used) in self.awaits.iter().zip(used) {
            if !used {
                errors.push((
                    *line,
                    "nothing after this `await` can suspend: remove the `await`".into(),
                ));
            }
        }
        for (ty, callee, line) in &self.unknown_results {
            if self.holds_fn(ty) {
                errors.push((
                    *line,
                    format!("{callee} gives back a function, and this call comes before its body: write its result type (-> fn(...)) so the call knows whether that function suspends"),
                ));
            }
        }
        match errors.into_iter().min_by_key(|(pos, _)| *pos) {
            Some((pos, message)) => {
                self.pos = pos;
                Err(message)
            }
            None => Ok(()),
        }
    }

    /// The node of the effect of the code being checked: the innermost
    /// function's, or the input's top-level code's.
    fn own(&self) -> u32 {
        self.fns.last().map_or(self.top_own, |f| f.own)
    }

    /// Whether it is checking the prelude.
    pub fn in_prelude(&self) -> bool {
        self.in_prelude
    }

    /// Note that the code being checked calls something that suspends:
    /// the built-in `what`.
    pub fn suspends_here(&mut self, what: &str) -> Checked<()> {
        self.site(Eff::Suspends, what);
        let own = self.own();
        let why = Why {
            pos: self.pos,
            what: what.into(),
        };
        self.effects.flag(own, why)
    }

    /// Note that the code being checked calls a function of type `ty`,
    /// named `what`: if it suspends, so does this code.
    pub fn calls(&mut self, ty: &Ty, what: &str) -> Checked<()> {
        let Ty::Fn(_, ret, eff) = self.resolve(ty) else {
            return Ok(());
        };
        // A call making an Iter runs nothing yet: the loop using it does.
        if let Ty::Iter(..) = self.resolve(&ret) {
            return Ok(());
        }
        self.reaches(eff, what)
    }

    /// Note that the code being checked runs something whose effect is
    /// `eff` (a call, or a loop asking an Iter for items), described as
    /// `what`: if it suspends, so does this code.
    fn reaches(&mut self, eff: Eff, what: &str) -> Checked<()> {
        self.site(eff.clone(), what);
        let own = self.own();
        let why = Why {
            pos: self.pos,
            what: what.into(),
        };
        match eff {
            Eff::Node(n) => {
                self.effects.edge(n, own, why);
                Ok(())
            }
            Eff::Suspends => self.effects.flag(own, why),
            // A global's type, or a type definition's: never, or (as it
            // is not instantiated) whatever it may be passed.
            Eff::Params(ps) if ps.is_empty() => Ok(()),
            Eff::Params(_) => self.effects.flag(own, why),
        }
    }

    /// A node for `eff`: itself if it is one.
    fn eff_node(&mut self, eff: &Eff, why: &str) -> Checked<u32> {
        Ok(match eff {
            Eff::Node(n) => *n,
            Eff::Suspends => {
                let n = self.effects.fresh();
                let why = Why {
                    pos: self.pos,
                    what: why.into(),
                };
                self.effects.flag(n, why)?;
                n
            }
            Eff::Params(ps) if ps.is_empty() => {
                let n = self.effects.fresh();
                self.effects.pin_never(n, why.into())?;
                n
            }
            Eff::Params(_) => self.effects.fresh(),
        })
    }

    /// Make the effect node `n` one that must never suspend, because
    /// `why`.
    pub fn must_not_suspend(&mut self, n: u32, why: &str) -> Checked<()> {
        self.effects.pin_never(n, why.into())
    }

    /// Make effects `a` and `b` one.
    fn unify_eff(&mut self, a: &Eff, b: &Eff) -> bool {
        let result = match (a, b) {
            (Eff::Node(x), Eff::Node(y)) => self.effects.union(*x, *y),
            (Eff::Node(n), Eff::Suspends) | (Eff::Suspends, Eff::Node(n)) => {
                let why = Why {
                    pos: self.pos,
                    what: "a function that can suspend".into(),
                };
                self.effects.flag(*n, why)
            }
            (Eff::Node(n), Eff::Params(ps)) | (Eff::Params(ps), Eff::Node(n)) if ps.is_empty() => self
                .effects
                .pin_never(*n, "it goes where a function that cannot suspend goes".into()),
            (Eff::Suspends, Eff::Params(ps)) | (Eff::Params(ps), Eff::Suspends) if ps.is_empty() => {
                Err("a function that can suspend cannot go where one that cannot goes".into())
            }
            _ => Ok(()),
        };
        match result {
            Ok(()) => true,
            Err(e) => {
                self.eff_error = Some(e);
                false
            }
        }
    }

    /// At the end of an input, work out which functions suspend, and give
    /// each top-level function of the input its effect: its type's
    /// function types are in terms of its effect parameters.
    fn solve_effects(&mut self) -> Checked<()> {
        if let Err((message, line)) = self.effects.solve() {
            self.pos = line;
            return Err(message);
        }
        for name in std::mem::take(&mut self.trait_methods) {
            let Some(solved) = self.effects.solved_fn(&name) else {
                continue;
            };
            if let Some(why) = solved.always {
                self.pos = why.pos;
                return Err(format!(
                    "{name} is a trait's method, and a trait's methods cannot suspend (not yet), but it calls {} (line {}), which can suspend",
                    why.what, why.pos.line
                ));
            }
        }
        let provisional = self.effects.provisional.clone();
        for (name, prov) in provisional {
            let Some(global) = self.globals.get(&name) else {
                continue;
            };
            let solved = self.effects.solved_fn(&name).expect("solved");
            let own = match solved.always {
                Some(_) => Eff::Suspends,
                None => Eff::Params(solved.deps.into()),
            };
            let ty = global.scheme.ty.clone();
            // Effect parameters in one class (one is passed to the other)
            // become one: each call's are then one too.
            let canon = prov
                .params
                .iter()
                .map(|p| {
                    let root = self.effects.find(*p);
                    prov.params
                        .iter()
                        .position(|q| self.effects.find(*q) == root)
                        .expect("itself") as u32
                })
                .collect();
            let g = Generalizing {
                name: name.clone(),
                prov: prov.clone(),
                own,
                canon,
            };
            let ty = self.generalize(&ty, &g);
            let global = self.globals.get_mut(&name).expect("defined");
            global.scheme.ty = ty;
            global.scheme.effects = prov.params.len() as u32;
        }
        Ok(())
    }

    /// A `todo()` call, where the code being checked is. The names defined
    /// around it count as used: the code that will use them is what is
    /// not written yet, and the todo is reported already.
    pub fn note_todo(&mut self) -> Ty {
        let ty = self.fresh();
        self.todo_types.push(ty.clone());
        if self.todos.last() != Some(&self.pos) {
            self.todos.push(self.pos);
        }
        for scope in &mut self.scopes {
            for local in scope.values_mut() {
                local.used = true;
            }
        }
        ty
    }

    /// Where the last input's `todo()` calls are, in the order they
    /// were checked.
    pub fn todos(&self) -> &[Pos] {
        &self.todos
    }

    pub fn fresh(&mut self) -> Ty {
        self.fresh_of(CanBe::Anything)
    }

    fn fresh_of(&mut self, can_be: CanBe) -> Ty {
        self.subst.push(None);
        self.can_be.push(can_be);
        Ty::Var(self.subst.len() as u32 - 1)
    }

    /// What `ty` can be, if it is an unknown.
    fn can_be(&self, ty: &Ty) -> Option<CanBe> {
        match self.resolve(ty) {
            Ty::Var(v) => Some(self.can_be[v as usize]),
            _ => None,
        }
    }

    /// A function type of unknown effect.
    pub fn fresh_fn(&mut self, params: Vec<Ty>, ret: Ty) -> Ty {
        Ty::func_eff(params, ret, Eff::Node(self.effects.fresh()))
    }

    /// An unknown that must be an integer type.
    pub fn fresh_int(&mut self) -> Ty {
        self.fresh_of(CanBe::Integer)
    }

    /// Whether `ty` is an integer type, or an unknown that must be one.
    pub fn is_integer(&self, ty: &Ty) -> bool {
        self.is_int_var(ty) || self.resolve(ty).width().is_some()
    }

    /// Whether `ty` is `Char`, or a character literal's type.
    pub fn is_char(&self, ty: &Ty) -> bool {
        self.can_be(ty) == Some(CanBe::Character) || self.resolve(ty) == Ty::Char
    }

    /// `ty` with its outermost variable solved, where a literal's type
    /// must be decided now (for its methods, say): it is `Int` or `Char`.
    pub fn concrete(&mut self, ty: &Ty) -> Ty {
        if let Ty::Var(v) = self.resolve(ty)
            && let Some(ty) = self.can_be[v as usize].default()
        {
            self.subst[v as usize] = Some(ty);
        }
        self.resolve(ty)
    }

    /// Whether `ty` is an unknown that must be an integer type.
    pub fn is_int_var(&self, ty: &Ty) -> bool {
        self.can_be(ty) == Some(CanBe::Integer)
    }

    /// An integer literal `value`, of a type to be inferred.
    fn literal(&mut self, value: i128, slot: Option<&Rc<Cell<Width>>>) -> Ty {
        let ty = self.fresh_int();
        self.literals.push(Literal {
            ty: ty.clone(),
            value: LiteralValue::Int(value, slot.cloned()),
            pos: self.pos,
        });
        ty
    }

    /// The character literal `c`, of a type to be inferred: `slot` learns
    /// whether it is a `U8`.
    fn char_literal(&mut self, c: char, slot: Option<&Rc<Cell<bool>>>) -> Ty {
        let ty = self.fresh_of(CanBe::Character);
        self.literals.push(Literal {
            ty: ty.clone(),
            value: LiteralValue::Char(c, slot.cloned()),
            pos: self.pos,
        });
        ty
    }

    /// Once everything is checked: literals' types left unsolved are `Int`
    /// or `Char`, `todo()`'s are `Nil`, and each literal must fit its type.
    fn settle_literals(&mut self) -> Checked<()> {
        for v in 0..self.subst.len() {
            if self.subst[v].is_none() {
                self.subst[v] = self.can_be[v].default();
            }
        }
        for ty in std::mem::take(&mut self.todo_types) {
            if let Ty::Var(v) = self.resolve(&ty) {
                self.subst[v as usize] = Some(Ty::Nil);
            }
        }
        for literal in &self.literals {
            let Some(width) = self.resolve(&literal.ty).width() else {
                continue;
            };
            let (value, slot) = match &literal.value {
                LiteralValue::Int(value, slot) => (*value, slot),
                LiteralValue::Char(c, slot) => {
                    if !c.is_ascii() {
                        self.pos = literal.pos;
                        return Err(format!(
                            "{c:?} is more than one byte, so it is not a U8: only an ASCII character can be one"
                        ));
                    }
                    if let Some(slot) = slot {
                        slot.set(true);
                    }
                    continue;
                }
            };
            if !width.fits(value) {
                self.pos = literal.pos;
                let hint = match Width::ALL.into_iter().find(|w| w.fits(value)) {
                    Some(w) if width == Width::S64 => format!(": a {} holds it", w.name()),
                    _ => String::new(),
                };
                return Err(format!(
                    "{} does not fit in {} ({} to {}){hint}",
                    value,
                    width.a_name(),
                    width.min(),
                    width.max()
                ));
            }
            if let Some(slot) = slot {
                slot.set(width);
            }
        }
        for (ty, owns) in std::mem::take(&mut self.lists) {
            owns.set(self.owns(&ty));
        }
        for (ty, owns, i) in std::mem::take(&mut self.type_args) {
            owns[i].set(self.owns(&ty));
        }
        for (ty, line) in &self.negated {
            if let Some(width) = self.resolve(ty).width()
                && !width.signed()
            {
                self.pos = *line;
                return Err(format!("cannot negate a {}: it has no sign", width.name()));
            }
        }
        Ok(())
    }

    /// `ty` with its outermost variable solved, if it is.
    pub fn resolve(&self, ty: &Ty) -> Ty {
        let mut ty = ty.clone();
        while let Ty::Var(v) = ty {
            match &self.subst[v as usize] {
                Some(solved) => ty = solved.clone(),
                None => break,
            }
        }
        ty
    }

    /// Whether `ty`, as solved now, holds a function type.
    fn holds_fn(&self, ty: &Ty) -> bool {
        match self.resolve(ty) {
            Ty::Fn(..) => true,
            Ty::List(item) => self.holds_fn(&item),
            Ty::Iter(item, _) => self.holds_fn(&item),
            Ty::Tuple(parts) => parts.iter().any(|p| self.holds_fn(p)),
            Ty::Named(_, args) => args.iter().any(|a| self.holds_fn(a)),
            _ => false,
        }
    }

    /// `ty` with every solved variable replaced, its effects as they are.
    fn resolve_deep(&self, ty: &Ty) -> Ty {
        match self.resolve(ty) {
            Ty::List(item) => Ty::list(self.resolve_deep(&item)),
            Ty::Iter(item, eff) => Ty::iter_eff(self.resolve_deep(&item), eff),
            Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| self.resolve_deep(p)).collect()),
            Ty::Fn(params, ret, eff) => Ty::func_eff(
                params.iter().map(|p| self.resolve_deep(p)).collect(),
                self.resolve_deep(&ret),
                eff,
            ),
            Ty::Named(name, args) => Ty::Named(name, args.iter().map(|a| self.resolve_deep(a)).collect()),
            ty => ty,
        }
    }

    /// `ty` with every solved variable replaced, and integer unknowns
    /// shown as the `Int` they will be if nothing says otherwise.
    pub fn zonk(&self, ty: &Ty) -> Ty {
        match self.resolve(ty) {
            Ty::Var(v) => self.can_be[v as usize].default().unwrap_or(Ty::Var(v)),
            Ty::List(item) => Ty::list(self.zonk(&item)),
            Ty::Iter(item, eff) => Ty::iter_eff(
                self.zonk(&item),
                match eff {
                    Eff::Node(n) => self.effects.zonk(n, true),
                    eff => eff,
                },
            ),
            Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| self.zonk(p)).collect()),
            Ty::Fn(params, ret, eff) => Ty::func_eff(
                params.iter().map(|p| self.zonk(p)).collect(),
                self.zonk(&ret),
                match eff {
                    Eff::Node(n) => self.effects.zonk(n, true),
                    eff => eff,
                },
            ),
            Ty::Named(name, args) => Ty::Named(name, args.iter().map(|a| self.zonk(a)).collect()),
            ty => ty,
        }
    }

    /// A top-level function's type `ty`, zonked, with its effect
    /// parameters' nodes as those parameters and its own effect's as `own`.
    fn generalize(&self, ty: &Ty, g: &Generalizing) -> Ty {
        match self.resolve(ty) {
            Ty::Var(v) => self.can_be[v as usize].default().unwrap_or(Ty::Var(v)),
            Ty::List(item) => Ty::list(self.generalize(&item, g)),
            Ty::Iter(item, eff) => Ty::iter_eff(self.generalize(&item, g), self.generalize_eff(eff, g)),
            Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| self.generalize(p, g)).collect()),
            Ty::Fn(params, ret, eff) => Ty::func_eff(
                params.iter().map(|p| self.generalize(p, g)).collect(),
                self.generalize(&ret, g),
                self.generalize_eff(eff, g),
            ),
            Ty::Named(name, args) => Ty::Named(name, args.iter().map(|a| self.generalize(a, g)).collect()),
            ty => ty,
        }
    }

    /// A function type's or an Iter's effect, as [`Self::generalize`] gives it.
    fn generalize_eff(&self, eff: Eff, g: &Generalizing) -> Eff {
        match eff {
            Eff::Node(n) if n == g.prov.own => g.canonical(&g.own),
            // A parameter's: itself, unless the function makes it
            // suspend (passing it one that does), or it is one
            // with another parameter (one is passed to the other).
            Eff::Node(n) => match g.prov.params.iter().position(|p| *p == n) {
                Some(_) if self.effects.why(n).is_some() => Eff::Suspends,
                Some(i) => Eff::Params(Rc::new([g.canon[i]])),
                None => g.canonical(&self.effects.zonk_for(n, &g.name)),
            },
            eff => eff,
        }
    }

    fn occurs(&self, v: u32, ty: &Ty) -> bool {
        match self.resolve(ty) {
            Ty::Var(w) => v == w,
            Ty::List(item) => self.occurs(v, &item),
            Ty::Iter(item, _) => self.occurs(v, &item),
            Ty::Tuple(parts) => parts.iter().any(|p| self.occurs(v, p)),
            Ty::Fn(params, ret, _) => self.occurs(v, &ret) || params.iter().any(|p| self.occurs(v, p)),
            Ty::Named(_, args) => args.iter().any(|a| self.occurs(v, a)),
            _ => false,
        }
    }

    /// Make `a` and `b` the same type, if they can be.
    pub fn unify(&mut self, a: &Ty, b: &Ty) -> bool {
        let (a, b) = (self.resolve(a), self.resolve(b));
        match (&a, &b) {
            (Ty::Var(v), Ty::Var(w)) if v == w => true,
            (Ty::Var(v), ty) | (ty, Ty::Var(v)) => {
                if self.occurs(*v, ty) {
                    return false;
                }
                let can_be = self.can_be[*v as usize];
                match ty {
                    // The other unknown can be only what both can.
                    Ty::Var(w) => match (can_be, self.can_be[*w as usize]) {
                        (CanBe::Anything, _) => {}
                        (_, CanBe::Anything) => self.can_be[*w as usize] = can_be,
                        (a, b) if a == b => {}
                        _ => return false,
                    },
                    ty if !can_be.takes(ty) => return false,
                    _ => {}
                }
                self.subst[*v as usize] = Some(ty.clone());
                true
            }
            (Ty::List(a), Ty::List(b)) => self.unify(a, b),
            (Ty::Iter(a, ae), Ty::Iter(b, be)) => self.unify(a, b) && self.unify_eff(ae, be),
            (Ty::Tuple(a), Ty::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| self.unify(a, b))
            }
            (Ty::Fn(ap, ar, ae), Ty::Fn(bp, br, be)) => {
                ap.len() == bp.len()
                    && ap.iter().zip(bp.iter()).all(|(a, b)| self.unify(a, b))
                    && self.unify(ar, br)
                    && self.unify_eff(ae, be)
            }
            (Ty::Named(a, aa), Ty::Named(b, ba)) => {
                a == b && aa.len() == ba.len() && aa.iter().zip(ba.iter()).all(|(a, b)| self.unify(a, b))
            }
            (a, b) => a == b,
        }
    }

    /// Whether a value of type `found` can go where an `expected` is wanted:
    /// it is one, or it is a Port and a U16 is wanted.
    fn fits(&mut self, found: &Ty, expected: &Ty) -> bool {
        let (found, expected) = (self.resolve(found), self.resolve(expected));
        if self.unify(&found, &expected) {
            return true;
        }
        if let Some(base) = self.refined(&found).cloned()
            && self.unify(&base, &expected)
        {
            return true;
        }
        // What makes a Port has checked that this is one.
        match self.refined(&expected).cloned() {
            Some(base) => self.making.as_deref() == type_key(&expected) && self.unify(&found, &base),
            None => false,
        }
    }

    /// The types of what the branches of an `if` or `match` give, which are to
    /// be one type: a Port in one and a U16 in another are both a U16.
    fn alike<T: AsRef<[Ty]> + AsMut<[Ty]>>(&self, mut tys: T) -> T {
        // An unknown may be of a branch that gives nothing: it leaves.
        let known = |ty: &Ty| !matches!(self.resolve(ty), Ty::Var(_)) || self.is_int_var(ty);
        let mut all = tys
            .as_ref()
            .iter()
            .filter(|ty| known(ty))
            .map(|ty| self.resolve(ty));
        let first = all.next();
        if all.any(|ty| Some(ty) != first) {
            tys.as_mut().iter_mut().for_each(|ty| *ty = self.base(ty));
        }
        tys
    }

    /// Unify, or say what was expected.
    pub fn want(&mut self, found: &Ty, expected: &Ty, what: &str) -> Checked<()> {
        self.eff_error = None;
        if self.fits(found, expected) {
            return Ok(());
        }
        if let Some(e) = self.eff_error.take() {
            return Err(format!("{what}: {e}"));
        }
        Err(format!(
            "{what} should be {}, not {}",
            self.zonk(expected).show(&self.generics),
            self.zonk(found).show(&self.generics)
        ))
    }

    /// Show a type, for messages.
    pub fn display(&self, ty: &Ty) -> String {
        self.zonk(ty).show(&self.generics).to_string()
    }

    // Names.

    fn scheme_of(&mut self, name: &str) -> Option<Scheme> {
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.get(name) {
                return Some(Scheme::mono(local.ty.clone()));
            }
        }
        let global = self.globals.get(name)?;
        let scheme = global.scheme.clone();
        // Code outside functions runs once, now: only functions read the
        // global again later.
        match self.fns.is_empty() {
            true => self.reads.insert(name.into()),
            false => self.uses.insert(name.into()),
        };
        Some(scheme)
    }

    /// Note that the code being checked calls the global `name`, which its
    /// syntax does not name.
    fn use_global(&mut self, name: &str) {
        if !self.fns.is_empty() {
            self.uses.insert(name.into());
        }
    }

    /// The static functions of the type `name` (`new` for `Counter.new`).
    fn statics_of(&self, name: &str) -> Vec<&str> {
        self.globals
            .iter()
            .filter(|(_, g)| g.static_fn)
            .filter_map(|(n, _)| n.strip_prefix(name)?.strip_prefix('.'))
            .collect()
    }

    /// A fresh copy of the global `name`'s type, `scheme`, for one use:
    /// fresh unknowns for its type parameters, and fresh effect nodes for
    /// its effect parameters (see [`crate::effects`]).
    fn instantiate(&mut self, scheme: &Scheme, name: &str) -> Ty {
        let (ty, vars) = self.instantiate_types(scheme);
        self.note_instances(name, &vars, Use::Call);
        self.instantiate_effects(&ty, scheme, name, true)
    }

    /// [`Checker::instantiate`] for a trait's method, whichever impl's
    /// runs: its scheme, not a default method of the same name. The value
    /// it is called on, whose type is the first type parameter, is lent, so
    /// that can be a resource.
    fn instantiate_trait_method(&mut self, scheme: &Scheme, name: &str) -> Ty {
        let (ty, vars) = self.instantiate_types(scheme);
        self.note_instances(name, &vars, Use::Trait);
        self.instantiate_effects(&ty, scheme, name, false)
    }

    /// Note that the generic function `name` is used, as `how`, with the
    /// type arguments `args`.
    fn note_instances(&mut self, name: &str, args: &[Ty], how: Use) {
        // A trait's method is lent what its first is the type of.
        let first = usize::from(how == Use::Trait);
        if args.len() <= first {
            return;
        }
        let f: Rc<str> = name.into();
        let user = self.user_now();
        let noted = args.iter().enumerate().skip(first).map(|(param, ty)| Instance {
            f: f.clone(),
            param,
            ty: ty.clone(),
            pos: self.pos,
            how,
            user: user.clone(),
        });
        self.instances.extend(noted);
    }

    /// Whose the code being checked is. Only code in functions runs again
    /// later.
    fn user_now(&self) -> User {
        match self.fns.is_empty() {
            true => User::Now,
            false => self.user.clone(),
        }
    }

    fn instantiate_effects(&mut self, ty: &Ty, scheme: &Scheme, name: &str, provisional: bool) -> Ty {
        let why = |pos| Why {
            pos,
            what: name.into(),
        };
        // A function of this input: its effect is known at the end.
        if let Some(prov) = self
            .effects
            .provisional
            .get(name)
            .filter(|_| provisional)
            .cloned()
        {
            // Its parameters' nodes are the call's; every other node of
            // its type (its own effect, and those of functions it gives
            // back) gets a copy, which the call's arguments reach as the
            // function's own parameters reach it.
            let params: Vec<u32> = prov.params.iter().map(|_| self.effects.fresh()).collect();
            let mut outs: Vec<(u32, u32)> = Vec::new();
            // What its body has worked out of its type so far: a result
            // not known yet must not turn out to hold a function, whose
            // effect this call could not copy.
            let ty = self.resolve_deep(ty);
            if let Ty::Fn(_, ret, _) = self.resolve_deep(&scheme.ty)
                && ret.has_vars()
            {
                self.unknown_results.push(((*ret).clone(), name.into(), self.pos));
            }
            let ty = map_effects_with(&ty, &mut |eff| match eff {
                Eff::Node(n) => match prov.params.iter().position(|p| p == n) {
                    Some(i) => Eff::Node(params[i]),
                    None => match outs.iter().find(|(orig, _)| orig == n) {
                        Some(&(_, copy)) => Eff::Node(copy),
                        None => {
                            let copy = self.effects.fresh();
                            outs.push((*n, copy));
                            Eff::Node(copy)
                        }
                    },
                },
                eff => eff.clone(),
            });
            if !outs.iter().any(|(orig, _)| *orig == prov.own) {
                let copy = self.effects.fresh();
                outs.push((prov.own, copy));
            }
            self.effects.pend(name.into(), params, outs, self.pos);
            return ty;
        }
        let params: Vec<u32> = (0..scheme.effects).map(|_| self.effects.fresh()).collect();
        let line = self.pos;
        // The function's own effect: a fresh node that its effect
        // parameters reach.
        let Ty::Fn(ps, ret, own) = ty else {
            return ty.clone();
        };
        let inner = |eff: &Eff, effects: &mut Effects| -> Eff {
            match eff {
                Eff::Params(ps) if ps.len() == 1 => Eff::Node(params[ps[0] as usize]),
                Eff::Params(ps) if !ps.is_empty() => {
                    let n = effects.fresh();
                    for p in ps.iter() {
                        effects.edge(params[*p as usize], n, why(line));
                    }
                    Eff::Node(n)
                }
                eff => eff.clone(),
            }
        };
        let ps: Vec<Ty> = ps
            .iter()
            .map(|p| map_effects_with(p, &mut |e| inner(e, &mut self.effects)))
            .collect();
        let ret = map_effects_with(ret, &mut |e| inner(e, &mut self.effects));
        let node = self.effects.fresh();
        match own {
            Eff::Suspends => {
                // Cannot fail: the node is new.
                let _ = self.effects.flag(node, why(line));
            }
            Eff::Params(deps) => {
                for d in deps.iter() {
                    self.effects.edge(params[*d as usize], node, why(line));
                }
            }
            Eff::Node(n) => return Ty::func_eff(ps, ret, Eff::Node(*n)),
        }
        Ty::func_eff(ps, ret, Eff::Node(node))
    }

    /// A fresh copy of `scheme`'s type, and the type arguments in it.
    fn instantiate_types(&mut self, scheme: &Scheme) -> (Ty, Vec<Ty>) {
        if scheme.params.is_empty() {
            return (scheme.ty.clone(), Vec::new());
        }
        let vars: Vec<Ty> = scheme.params.iter().map(|_| self.fresh()).collect();
        for (var, bounds) in vars.iter().zip(scheme.bounds.iter()) {
            for bound in bounds.iter() {
                self.oblige(var, bound);
            }
        }
        (replace_params(&scheme.ty, &vars), vars)
    }

    /// Note that `ty` must have the trait `trait_name`: checked once the
    /// input is.
    fn oblige(&mut self, ty: &Ty, trait_name: &Rc<str>) {
        self.obligations.push(Obligation {
            ty: ty.clone(),
            trait_name: trait_name.clone(),
            pos: self.pos,
            user: self.user_now(),
            let_at: None,
            generics: self.generics.clone(),
            bounds: self.bounds.clone(),
        });
    }

    /// Fail unless `ty` has the built-in trait `which`: now if its type is
    /// known, or else once the input is checked.
    pub fn require(&mut self, ty: &Ty, which: Auto) -> Checked<()> {
        let known = self.zonk(ty);
        if !known.has_vars() {
            let needs = Needs {
                generics: &self.generics,
                bounds: &self.bounds,
            };
            which.check(self, &known, &needs, &mut Looked::default())?;
        }
        self.oblige(ty, &which.name().into());
        Ok(())
    }

    /// Check that `<` orders values of `ty`. `what` has that type.
    pub fn require_order(&mut self, ty: &Ty, what: &str) -> Checked<()> {
        if matches!(self.zonk(ty), Ty::Var(_)) && !self.is_integer(ty) {
            return Err(format!("cannot tell {what}: add a type"));
        }
        self.require(ty, Auto::Ord)
    }

    /// Check that the types the input's generic calls chose have the
    /// traits those functions need.
    /// The code each was for notes the impls it relies on.
    fn check_obligations(&mut self) -> Checked<()> {
        for o in std::mem::take(&mut self.obligations) {
            self.pos = o.pos;
            let mut looked = Looked::default();
            self.satisfies(&o.ty, &o.trait_name, &o.needs(), &mut looked)?;
            if let Some(from) = o.let_at.and_then(|i| self.set_from.get_mut(&i)) {
                from.extend(looked.uses.iter().cloned());
            }
            let uses = match &o.user {
                User::Now => continue,
                User::Global(name) => match self.globals.get_mut(name) {
                    Some(global) => &mut global.uses,
                    None => continue,
                },
                User::Trait(name) => match self.traits.get_mut(name) {
                    Some(info) => &mut info.uses,
                    None => continue,
                },
                User::Stored => &mut self.pinned,
            };
            uses.extend(looked.uses);
        }
        Ok(())
    }

    /// Fail if a class's `eq` is not pure, or one from before is not any
    /// more, now that `program` is defined: `==` looks at its values, however
    /// often it calls `eq` for that.
    fn eqs_are_pure(&mut self, program: &Block) -> Checked<()> {
        let eq = Auto::Eq.name();
        let classes: Vec<Rc<str>> = self
            .impls
            .keys()
            .filter(|(of, _)| **of == *eq)
            .map(|(_, class)| class.clone())
            .collect();
        for class in classes {
            let why = match Pass::new(self).function(&format!("{class}.{EQ}").into()) {
                Purity::Pure => continue,
                Purity::IfPassed => "calls a function that a value holds".into(),
                Purity::Not(why) => why.to_string(),
            };
            let here = program.stmts.iter().find_map(|stmt| match &stmt.kind {
                StmtKind::Impl(def) if *def.trait_name == *eq && def.target == class => {
                    def.methods.first().map(|method| method.pos)
                }
                _ => None,
            });
            self.pos = here.unwrap_or(self.pos);
            return Err(format!(
                "{class}.{EQ} says whether two values are equal, so it can only look at them, but it {why}"
            ));
        }
        Ok(())
    }

    /// The impl of `trait_name` for the type `key`.
    pub fn impl_of(&self, trait_name: &Rc<str>, key: &Rc<str>) -> Option<&Rc<ImplInfo>> {
        self.impls.get(&(trait_name.clone(), key.clone()))
    }

    /// Whether `ty` implements `trait_name`, inside the function `o` is of,
    /// adding the impls that say so to `looked`.
    pub fn satisfies(&self, ty: &Ty, trait_name: &Rc<str>, o: &Needs, looked: &mut Looked) -> Checked<()> {
        let ty = self.zonk(ty);
        let ty = self.refined(&ty).cloned().unwrap_or(ty);
        if let Some(which) = Auto::named(trait_name) {
            return which.check(self, &ty, o, looked);
        }
        match &ty {
            Ty::Var(_) => Err(format!(
                "cannot tell which type should implement {trait_name} here: add a type"
            )),
            Ty::Param(i) => {
                if o.bounds.get(*i as usize).is_some_and(|b| b.contains(trait_name)) {
                    return Ok(());
                }
                let name = ty.show(o.generics);
                Err(format!(
                    "{name} does not implement {trait_name}: require it, like <{name}: {trait_name}>"
                ))
            }
            _ => {
                let shown = ty.show(o.generics);
                let Some(key) = type_key(&ty) else {
                    return Err(format!("a {shown} cannot implement {trait_name}"));
                };
                let Some(info) = self.impls.get(&(trait_name.clone(), Rc::from(key))) else {
                    return Err(format!(
                        "{shown} does not implement {trait_name}: impl {trait_name} for {key} {{ ... }} adds it"
                    ));
                };
                looked.uses.insert(impl_tag(trait_name, key));
                self.impl_takes_no_resource(&ty, trait_name)?;
                let args: Vec<Ty> = match &ty {
                    Ty::List(item) => vec![(**item).clone()],
                    Ty::Named(_, args) => args.to_vec(),
                    _ => Vec::new(),
                };
                for (arg, needs) in args.iter().zip(&info.arg_bounds) {
                    for need in needs.iter() {
                        self.satisfies(arg, need, o, looked)
                            .map_err(|e| format!("{e} (impl {} needs it, for {shown})", info.title))?;
                    }
                }
                Ok(())
            }
        }
    }

    fn var(&mut self, name: &str) -> Checked<Ty> {
        if name == "_" {
            return Err(UNNAMED.into());
        }
        if let Some((depth, _)) = self.local_at(name) {
            let key = (depth, Rc::from(name));
            if let Some(Move {
                pos, unsure, stale, ..
            }) = self.moved.get(&key).cloned()
            {
                if let Some(ty) = unsure {
                    self.unsure_uses.push((ty, self.pos, moved_error(name, pos)));
                }
                if let Some(why) = stale {
                    return Err(why.to_string());
                }
            }
            // Used after its list was handed on: both go on with it.
            for (at, local, uses) in &self.handed_on {
                if *at == depth && **local == *name {
                    uses.share.set(Share::Yes);
                }
            }
            if let Some(local) = self.scopes[depth].get_mut(name) {
                local.named += 1;
            }
        }
        if let Some((depth, local)) = self.local_at(name) {
            if let Some(Move { pos, gone: true, .. }) = self.moved.get(&(depth, Rc::from(name))) {
                let line = pos.line;
                if matches!(self.resolve(&local.ty), Ty::Iter(..)) {
                    return Err(format!(
                        "{name} is an Iter, and line {line} used it: an Iter is used once, so make another"
                    ));
                }
                // A list that can change has one name at a time.
                let copy = collection(&self.resolve(&local.ty)).filter(|_| !self.affine(&local.ty));
                return Err(match copy {
                    Some(copy) => format!(
                        "{name} was moved on line {line}, so it cannot be used after that: to keep using it, move a copy there: {}",
                        copy.copy(name)
                    ),
                    None => moved_error(name, *pos),
                });
            }
            if self.fns.last().is_some_and(|f| depth < f.base) && self.affine(&local.ty) {
                return Err(format!(
                    "a function cannot capture the resource {name}: pass it in as a parameter"
                ));
            }
            // An Iter is used once: using it moves it.
            if matches!(self.resolve(&local.ty), Ty::Iter(..)) {
                if self.fns.last().is_some_and(|f| depth < f.base) {
                    return Err(format!(
                        "a function cannot capture the Iter {name}: use it where it is made"
                    ));
                }
                self.moved.insert((depth, Rc::from(name)), Move::at(self.pos));
            }
            // A function using a variable from around it: its list
            // cannot move out of it any more.
            if self.fns.last().is_some_and(|f| depth < f.base) {
                let line = self.pos.line;
                // A list lent to a function around, or a function that
                // uses one: each function in between now uses it.
                let (lends, ty, uses) = {
                    let local = &self.scopes[depth][name];
                    (local.lends_list, local.ty.clone(), local.uses_lent.clone())
                };
                let lent = match lends {
                    Some(Lender::Caller) if self.list_like(&Expr::Var(name.into()), &ty).is_some() => {
                        Some(Rc::from(name))
                    }
                    _ => uses,
                };
                if let Some(lent) = lent {
                    for f in self.fns.iter_mut().filter(|f| depth < f.base) {
                        f.uses_lent.get_or_insert_with(|| lent.clone());
                    }
                }
                if let Some(local) = self.scopes[depth].get_mut(name) {
                    local.captured.get_or_insert(line);
                }
            }
        }
        if self.local_at(name).is_none()
            && let Some(scheme) = self.scheme_of(name)
        {
            self.can_be_called(name)?;
            return Ok(self.instantiate(&scheme, name));
        }
        if let Some(scheme) = self.scheme_of(name) {
            return Ok(scheme.ty);
        }
        if let Some(builtin) = builtins::find(name) {
            return Err(match builtin.method {
                true => {
                    format!("{name} is a built-in method: call it, or pass fn(x) {{ x.{name}() }} instead")
                }
                false => format!("{name} is built in: call it, or pass fn(x) {{ {name}(x) }} instead"),
            });
        }
        if let Some(info) = self.type_info(name) {
            if let Some(f) = self.statics_of(name).first()
                && !matches!(info.body, Body::Refined(_))
            {
                return Err(format!(
                    "{name} is a type: call {name}.{f}(...), or make one with {name} {{ ... }}"
                ));
            }
            return Err(match info.body {
                Body::Record(_) => format!("{name} is a type: make one with {name} {{ ... }}"),
                Body::Refined(_) => format!("{name} is a type: make one with {name}(x), or {name}.from(x)"),
                Body::Enum(_) => format!(
                    "{name} is a type: make one with one of its cases, like {}",
                    case_of(name, &info.body)
                ),
            });
        }
        // Only a module's name has a path, and what it names is there.
        if name.contains('/') {
            return Err(format!(
                "{name} is not set yet when this reads it: define that first, or if two modules' lets need each other's, move one to a third module"
            ));
        }
        Err(format!("{name} is not defined{}", self.as_a_case(name)))
    }

    /// If an enum has a case named `name`, which is not defined, how to
    /// write that.
    fn as_a_case(&self, name: &str) -> String {
        let has = |info: &TypeInfo| matches!(&info.body, Body::Enum(cases) if cases.iter().any(|(c, _)| **c == *name));
        match self.types.iter().find(|(_, info)| has(info)) {
            Some((owner, _)) => {
                let owner = own_name(owner);
                format!(": the case of {owner} is .{name}, or {owner}.{name} where nothing says its type")
            }
            None => String::new(),
        }
    }

    /// The case `case`, where a `wanted` goes: the type it makes (with
    /// fresh unknowns for its enum's type parameters) and what it holds,
    /// each part with what is wanted of it.
    fn case(&mut self, case: &CaseName, wanted: Option<&Ty>) -> Checked<(Ty, Holds<Part>)> {
        let wanted = wanted.map(|ty| self.resolve(ty));
        let owner = match (&case.owner, &wanted) {
            (Some(owner), _) => owner.clone(),
            (None, Some(Ty::Named(name, _))) => name.clone(),
            (None, None | Some(Ty::Var(_))) => {
                let has = |body: &Body| matches!(body, Body::Enum(cases) if cases.iter().any(|(c, _)| *c == case.name));
                let owners = self.types.iter().filter(|(_, info)| has(&info.body));
                let named: Vec<String> = owners
                    .map(|(name, _)| format!("{}.{}", own_name(name), case.name))
                    .collect();
                return Err(match named.is_empty() {
                    true => format!("{case} is not defined: no enum has a case {}", case.name),
                    false => format!(
                        "nothing here says which enum {case} is a case of: write {}",
                        named.join(" or ")
                    ),
                });
            }
            (None, Some(ty)) => {
                return Err(format!(
                    "{case} is an enum's case, but this should be a {}",
                    self.display(ty)
                ));
            }
        };
        let Some(info) = self.type_info(&owner) else {
            return Err(format!("unknown type {owner}"));
        };
        let Some(holds) = info.body.case(&case.name) else {
            return Err(no_case(&owner, &case.name, &info));
        };
        case.note(&owner);
        let vars: Vec<Ty> = (0..info.params).map(|_| self.fresh()).collect();
        let hints = match wanted {
            Some(Ty::Named(name, args)) if name == owner => args.to_vec(),
            _ => vars.clone(),
        };
        let holds = holds.map(|ty| Part {
            ty: replace_params(ty, &vars),
            wanted: replace_params(ty, &hints),
        });
        self.use_type(&owner);
        self.well_formed(&owner, &vars);
        Ok((Ty::Named(owner, vars.into()), holds))
    }

    /// `case` or `case(args)`, where a `wanted` goes.
    fn case_made(&mut self, case: &CaseName, args: Option<&Args>, wanted: Option<&Ty>) -> Checked<Ty> {
        let (ty, holds) = self.case(case, wanted)?;
        let holds = match (holds, args) {
            (Holds::Nothing, None) => return Ok(ty),
            (Holds::Nothing, Some(_)) => {
                return Err(format!("{case} holds no value: write just {case}"));
            }
            (Holds::One(_), None) => {
                return Err(format!(
                    "{case} holds a value: write {case}(x), or pass fn(x) {{ {case}(x) }}"
                ));
            }
            (Holds::Fields(fields), _) => {
                let fields: Vec<String> = fields.iter().map(|(f, _)| format!("{f}: ...")).collect();
                return Err(format!(
                    "{case} holds a value for each of its fields: make one with {case} {{ {} }}",
                    fields.join(", ")
                ));
            }
            (Holds::One(holds), Some(_)) => holds,
        };
        let args = args.expect("matched above");
        self.arrange(&case.shown, &None, args)?;
        let [arg] = &args.given[..] else {
            return Err(format!("{case} holds one value, not {}", args.given.len()));
        };
        self.expect_part(arg, &holds, &format!("the value in {case}"))?;
        self.consume(arg, &holds.ty)?;
        Ok(ty)
    }

    fn define(&mut self, name: &Rc<str>, ty: Ty, kind: Kind) -> Checked<()> {
        if builtins::find(own_name(name)).is_some() {
            return Err(format!("{name} is built in: pick another name"));
        }
        if let Some((key, method)) = name.split_once('.') {
            hides_built_in(key, method)?;
        }
        if !self.scopes.is_empty() {
            self.not_shadowing(name, false)?;
        }
        match self.scopes.last_mut() {
            Some(scope) => {
                if scope.contains_key(name) && &**name != "_" {
                    return Err(format!(
                        "{name} is already defined here: assign it with {name} = ..., or pick another name"
                    ));
                }
                let line = self.pos;
                scope.insert(name.clone(), Local::new(ty, kind, false, line));
            }
            None => {
                let (params, bounds) = if self.generics.is_empty() {
                    (Rc::new([]) as Rc<[Rc<str>]>, Rc::new([]) as Bounds)
                } else {
                    (self.generics.clone(), self.bounds.clone())
                };
                self.globals.insert(
                    name.clone(),
                    Global {
                        scheme: Scheme {
                            params,
                            bounds,
                            ty,
                            effects: 0,
                        },
                        kind,
                        uses: BTreeSet::new(),
                        static_fn: false,
                        owns: Rc::new([]),
                        slots: None,
                        moves: Rc::new([]),
                        changes: None,
                        given: false,
                        requires: Rc::new([]),
                        checks_caller: false,
                    },
                );
            }
        }
        Ok(())
    }

    fn kind_of(&self, name: &str) -> Option<Kind> {
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.get(name) {
                return Some(local.kind);
            }
        }
        self.globals.get(name).map(|g| g.kind)
    }

    // Types as written.

    /// The effect of a function type or an Iter written here, as
    /// [`Self::fn_effs`] says.
    fn written_eff(&mut self) -> Eff {
        match &mut self.fn_effs {
            FnEffs::Fresh => Eff::Node(self.effects.fresh()),
            FnEffs::Suspends => Eff::Suspends,
            FnEffs::Never => Eff::never(),
            FnEffs::Params(f, nodes) => {
                let f = f.clone();
                let i = nodes.len() as u32;
                let n = self.effects.labelled(&f, i);
                if let FnEffs::Params(_, nodes) = &mut self.fn_effs {
                    nodes.push(n);
                }
                Eff::Node(n)
            }
            FnEffs::Count(n) => {
                *n += 1;
                Eff::Params(Rc::new([*n - 1]))
            }
        }
    }

    fn type_expr(&mut self, te: &TypeExpr) -> Checked<Ty> {
        Ok(match te {
            TypeExpr::Tuple(parts) => {
                Ty::Tuple(parts.iter().map(|p| self.type_expr(p)).collect::<Checked<_>>()?)
            }
            TypeExpr::Fn(params, ret) => {
                let eff = self.written_eff();
                Ty::func_eff(
                    params.iter().map(|p| self.type_expr(p)).collect::<Checked<_>>()?,
                    match ret {
                        Some(ret) => self.type_expr(ret)?,
                        None => Ty::Nil,
                    },
                    eff,
                )
            }
            TypeExpr::Named(name, args) => {
                let arity = |n: usize| -> Checked<()> {
                    if args.len() == n {
                        Ok(())
                    } else {
                        Err(format!(
                            "{name} takes {n} type argument{}",
                            if n == 1 { "" } else { "s" }
                        ))
                    }
                };
                if let Some(i) = self.generics.iter().position(|g| g == name) {
                    arity(0)?;
                    return Ok(Ty::Param(i as u32));
                }
                if &**name == "Self" {
                    arity(0)?;
                    return self
                        .self_ty
                        .clone()
                        .ok_or_else(|| "Self is the type a trait or impl is for: use it only in one".into());
                }
                if self.is_trait(name) {
                    return Err(format!(
                        "{name} is a trait, not a type: take a type parameter that has it, like fn f<T: {name}>(x: T)"
                    ));
                }
                let ty = match &**name {
                    "Nil" => Ty::Nil,
                    "Bool" => Ty::Bool,
                    "Float" => Ty::Float,
                    "Char" => Ty::Char,
                    "Str" => Ty::Str,
                    "Bytes" => Ty::Bytes,
                    "Range" => Ty::Range,
                    "Writer" if self.in_prelude => Ty::Writer,
                    name if Width::named(name).is_some() => Width::named(name).expect("named").ty(),
                    "List" => {
                        arity(1)?;
                        let item = self.type_expr(&args[0])?;
                        return Ok(Ty::list(item));
                    }
                    "Iter" => {
                        arity(1)?;
                        let eff = self.written_eff();
                        let item = self.type_expr(&args[0])?;
                        return Ok(Ty::iter_eff(item, eff));
                    }
                    _ => {
                        let Some(info) = self.type_info(name) else {
                            return Err(format!(
                                "unknown type {name} (the types: Nil, Bool, Int, U8, U16, U32, U64, S8, S16, S32, Float, Char, Str, Bytes, Range, List<T>, Option<T>, Result<T, E>, (T, U), fn(T) -> U, and records and enums)"
                            ));
                        };
                        arity(info.params)?;
                        let args = args
                            .iter()
                            .map(|a| self.type_expr(a))
                            .collect::<Checked<Vec<_>>>()?;
                        self.use_type(name);
                        self.well_formed(name, &args);
                        return Ok(Ty::Named(name.clone(), args.into()));
                    }
                };
                arity(0)?;
                ty
            }
        })
    }

    // Statements and blocks.

    /// Define the block's named functions before its statements run, so
    /// they can call each other in any order.
    fn hoist(&mut self, block: &Block) -> Checked<()> {
        self.define_types(block)?;
        self.define_traits(block)?;
        self.type_bounds_known(block)?;
        let mut names = BTreeSet::new();
        let mut impls = BTreeSet::new();
        for stmt in &block.stmts {
            let defined: Vec<&Rc<str>> = match &stmt.kind {
                StmtKind::Let(name, ..) => vec![name],
                StmtKind::Unpack(pattern, _) | StmtKind::LetElse(At { node: pattern, .. }, ..) => {
                    pattern.names()
                }
                StmtKind::Fn(def) => vec![def.name.as_ref().expect("named")],
                StmtKind::Type(def) => vec![&def.name],
                StmtKind::Trait(def) => vec![&def.name],
                StmtKind::Impl(def) => {
                    self.pos = stmt.pos;
                    if !impls.insert((&def.trait_name, &def.target)) {
                        return Err(format!("impl {} is here twice", def.title()));
                    }
                    def.methods
                        .iter()
                        .map(|m| m.name.as_ref().expect("named"))
                        .collect()
                }
                _ => continue,
            };
            // `let _ = ...` drops a value on purpose, as often as needed.
            for name in defined.into_iter().filter(|name| &***name != "_") {
                if !names.insert(name.clone()) {
                    self.pos = stmt.pos;
                    if let StmtKind::Impl(def) = &stmt.kind {
                        return Err(format!(
                            "{name} is defined twice here: impl {} defines it too",
                            def.title()
                        ));
                    }
                    return Err(format!(
                        "{name} is defined twice here: assign it with {name} = ..., or pick another name"
                    ));
                }
            }
        }
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind
                && !def.is_check()
                && let Some((of, "new" | "from")) = def.name.as_deref().and_then(|n| n.split_once('.'))
                && self
                    .types
                    .get(of)
                    .is_some_and(|info| matches!(info.body, Body::Refined(_)))
            {
                self.pos = stmt.pos;
                return Err(format!(
                    "{} comes with the type {of}, whose where it checks: pick another name",
                    def.name.as_deref().expect("named")
                ));
            }
            if let StmtKind::Impl(def) = &stmt.kind {
                self.pos = stmt.pos;
                if !self.scopes.is_empty() {
                    return Err("impls are defined at the top level, not inside a block".into());
                }
                let result = self.define_impl(def, &names);
                self.clear_generics();
                result?;
            }
        }
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                self.pos = stmt.pos;
                let top = self.scopes.is_empty();
                if !def.generics.is_empty() && !top {
                    return Err("only top-level functions can be generic".into());
                }
                let name = def.name.as_ref().expect("named");
                if def.receiver.is_some() && !top {
                    return Err("methods are defined at the top level, not inside a block".into());
                }
                // `m[key]`, `==` and the interpreter count on them.
                let built_in =
                    of_collection(name) || name.split_once('.').is_some_and(|(key, _)| key == STREAM);
                if !self.in_prelude && built_in && self.globals.contains_key(name) {
                    return Err(format!("{name} is built in: pick another name"));
                }
                if let Some(owner) = self.owners.get(name).filter(|_| top) {
                    let (key, _) = name.split_once('.').expect("a method");
                    return Err(format!(
                        "{name} is {owner}'s method for {key}: change it in impl {owner} for {key} {{ ... }}"
                    ));
                }
                let ty = if top {
                    self.set_generics(def)
                        .and_then(|()| self.signature_as(def, Sig::Top(name.clone())))
                } else {
                    self.signature(def)
                };
                let slots = ty.and_then(|ty| {
                    let slots = self.slots(def, &ty)?;
                    self.define(name, ty, Kind::Fn)?;
                    Ok(slots)
                });
                if top {
                    self.clear_generics();
                }
                let slots = slots?;
                self.requires_fit(name, def, top)?;
                if top {
                    self.drop_method(name, def)?;
                    if let Some((key, "drop")) = name.split_once('.')
                        && self.types.get(key).is_some_and(|info| info.resource)
                        && let Some(own) = self.effects.provisional.get(name).map(|p| p.own)
                    {
                        self.must_not_suspend(
                            own,
                            &format!(
                                "{name} runs by itself once its {key} is done with, so it cannot suspend"
                            ),
                        )?;
                    }
                    let global = self.globals.get_mut(name).expect("defined");
                    global.static_fn = def.is_static();
                    global.owns = def.params.iter().map(|p| p.own).collect();
                    global.slots = slots;
                    global.changes = def.params.iter().position(|p| p.changes);
                    // Its source is the type's definition.
                    let by_type = name.split_once('.').and_then(|(key, _)| self.types.get(key));
                    let by_type = by_type.is_some_and(|info| info.source == def.source);
                    let global = self.globals.get_mut(name).expect("defined");
                    global.given = def.layout || by_type;
                    global.requires = def.requires.iter().map(|r| r.node.clone()).collect();
                    global.checks_caller = def.checks_caller();
                } else if def.params.iter().any(|p| p.own) {
                    return Err("only top-level functions take own parameters".into());
                } else if let Some(local) = self.scopes.last_mut().and_then(|scope| scope.get_mut(name)) {
                    local.slots = slots;
                }
            }
        }
        Ok(())
    }

    /// Fail if the function `name` cannot have the `requires` that `def` does.
    fn requires_fit(&mut self, name: &str, def: &FnDef, top: bool) -> Checked<()> {
        for one in &def.requires {
            let interface = &one.node;
            self.pos = one.pos;
            if !top {
                return Err(format!(
                    "only top-level functions have requires: {name} can call {interface} if the block it is in is one where that is there"
                ));
            }
            if name.ends_with(".drop") {
                return Err(format!(
                    "{name} runs by itself, so it cannot have requires: ask inside it, with if available {interface} {{ ... }}"
                ));
            }
            if !self.may_be_missing(interface) {
                return Err(format!(
                    "requires available is for an interface that a use optional line names, and {interface} is not one"
                ));
            }
        }
        if top && name.ends_with(".drop") && def.checks_caller() {
            return Err(format!(
                "{name} runs by itself, so it cannot have requires: no call is wrong"
            ));
        }
        Ok(())
    }

    /// The types of `base` and `base.field`, a field that can change: a
    /// class's (or resource's) `var` field.
    fn changeable_field(&mut self, base: &At<Expr>, field: &Rc<str>) -> Checked<(Ty, Ty)> {
        let base_ty = self.expr(base)?;
        let field_ty = self.field_of(&base_ty, field)?;
        // A resource made just for this would never be dropped.
        if !is_place(base) && self.affine(&base_ty) {
            return Err(format!(
                "the resource whose .{field} changes is made just for this: put it in a variable first"
            ));
        }
        let Ty::Named(name, _) = self.resolve(&base_ty) else {
            return Err(format!("only a class's var fields can change, not .{field}"));
        };
        let info = self.type_info(&name).expect("a known type");
        if !info.class {
            let from = match &base.node {
                Expr::Var(v) => &**v,
                _ => "x",
            };
            return Err(format!(
                "a record's fields do not change: make a new one, like {name} {{ {field}: ..., ..{from} }}"
            ));
        }
        if !info.vars.contains(field) {
            return Err(format!(
                "the field {field} of {name} does not change: declare it var {field} to make it change"
            ));
        }
        Ok((base_ty, field_ty))
    }

    /// The type of the place `expr` that `take` or `replace` changes: a
    /// `var` or a changeable field.
    fn changeable_place(&mut self, f: &str, expr: &Expr) -> Checked<Ty> {
        if let Some(root) = self.global_resource(expr) {
            return Err(format!(
                "{root} is a global, which the session keeps: define it again to change what it holds"
            ));
        }
        let ty = match expr {
            Expr::Var(name) => match self.kind_of(name) {
                // take and replace give back what was there: a read too.
                Some(Kind::Var) => {
                    self.note_read(name);
                    self.note_change(name);
                    self.var(name)?
                }
                Some(_) => return Err(format!("{f} changes {name}, so define it with var {name} = ...")),
                None => return Err(format!("{name} is not defined")),
            },
            Expr::Field(base, field) => {
                let (base_ty, field_ty) = self.changeable_field(base, field)?;
                if let Some(class) = self.ruled(&base_ty)
                    && !self.checked_at_end(base)
                {
                    return Err(self.unchecked_change(&class, base, field));
                }
                field_ty
            }
            _ => return Err(format!("{f} changes a variable or a field, like {f}(x.file)")),
        };
        self.not_lent_place(place_path(expr), "changed")?;
        Ok(ty)
    }

    /// The global resource that the place `expr` is, or is in.
    fn global_resource(&self, expr: &Expr) -> Option<Rc<str>> {
        let (root, _) = place_path(expr)?;
        let global = self.globals.get(&*root)?;
        (self.local_at(&root).is_none() && self.affine(&global.scheme.ty)).then_some(root)
    }

    /// Fail if the place `expr` (or one inside it, or around it) is lent
    /// to the match arm being checked: what the arm names would change
    /// under it.
    fn not_lent_place(&self, path: Option<Path>, how: &str) -> Checked<()> {
        let Some(path) = path else {
            return Ok(());
        };
        match self.lent_places.iter().find(|(lent, _)| overlaps(lent, &path)) {
            Some((lent, to)) => Err(format!(
                "{} is lent to {to}, so it cannot be {how} in it",
                show_path(lent)
            )),
            None => Ok(()),
        }
    }

    /// The list a loop walks, `expr`, as a place the checker can follow (a
    /// variable or a field in one), and the depth of the variable's scope.
    fn walked_place(&self, expr: &Expr) -> Option<(Path, Option<usize>)> {
        let path = place_path(expr)?;
        if path.1.iter().any(|field| &**field == "[]") {
            return None;
        }
        let depth = self.local_at(&path.0).map(|(depth, _)| depth);
        Some((path, depth))
    }

    /// The list, Map or Set that the chain `iter` walks: `m` in
    /// `m.keys().filter(f)`.
    fn iter_source<'a>(&self, iter: &'a Expr) -> Option<&'a Expr> {
        let Expr::Method(receiver, _, _, chosen) = iter else {
            return None;
        };
        let Callee::Method(method) = &*chosen.borrow() else {
            return None;
        };
        match &**method {
            "List.iter" | "List.rev" | "Map.iter" | "Map.keys" | "Map.values" | "Set.iter" => Some(receiver),
            method if method.starts_with("Iter.") => self.iter_source(receiver),
            _ => None,
        }
    }

    /// Fail if the list `list` that code changes in place (a push, a pop,
    /// or an item assigned) is one a loop around it walks.
    fn not_walked(&self, list: &Expr) -> Checked<()> {
        let Some(place) = self.walked_place(list) else {
            return Ok(());
        };
        match self.walked.contains(&place) {
            true => Err(format!(
                "{} cannot change inside a loop that walks it",
                show_path(&place.0)
            )),
            false => Ok(()),
        }
    }

    /// A resource's drop method runs by itself as its owner finishes, so
    /// it takes self alone, lent, and gives back nothing.
    fn drop_method(&mut self, name: &str, def: &FnDef) -> Checked<()> {
        let Some((ty, "drop")) = name.split_once('.') else {
            return Ok(());
        };
        if !self.types.get(ty).is_some_and(|info| info.resource) {
            return Ok(());
        }
        let only_self = def.params.len() == 1 && &*def.params[0].name == "self";
        let ret_nil = match &def.ret {
            None => true,
            Some(TypeExpr::Named(n, args)) => &**n == "Nil" && args.is_empty(),
            Some(_) => false,
        };
        if !only_self || def.params[0].own || !ret_nil {
            return Err(format!(
                "{ty}.drop runs by itself when a {ty} is done with, so it is fn {ty}.drop(self), taking nothing else and giving back nothing"
            ));
        }
        Ok(())
    }

    /// Define the block's traits, after its types and before its impls
    /// and functions, which can name them.
    fn define_traits(&mut self, block: &Block) -> Checked<()> {
        let defs: Vec<(&Stmt, &Rc<TraitDef>)> = block
            .stmts
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Trait(def) => Some((s, def)),
                _ => None,
            })
            .collect();
        for (stmt, def) in &defs {
            self.pos = stmt.pos;
            if !self.scopes.is_empty() {
                return Err("traits are defined at the top level, not inside a block".into());
            }
            let name = &def.name;
            if BUILT_IN_TYPES.contains(&own_name(name))
                || (Auto::named(own_name(name)).is_some() && !self.in_prelude)
                || own_name(name) == "Self"
            {
                return Err(format!("{name} is built in: pick another name"));
            }
            if !own_name(name).starts_with(|c: char| c.is_ascii_uppercase()) {
                return Err(format!(
                    "trait names start with a capital letter, like {}",
                    capitalize(name)
                ));
            }
            if self.types.contains_key(name) {
                return Err(format!("{name} is a type: pick another name for the trait"));
            }
            // Every name first, so methods can name any of them.
            self.traits.insert(
                name.clone(),
                TraitInfo {
                    methods: Vec::new(),
                    source: def.source.clone(),
                    uses: BTreeSet::new(),
                },
            );
        }
        for (stmt, def) in &defs {
            self.pos = stmt.pos;
            let mut methods = Vec::new();
            for method in &def.methods {
                self.pos = method.def.pos;
                let scheme = self.set_generics(&method.def).and_then(|()| {
                    let ty = self.signature_as(&method.def, Sig::Trait)?;
                    let slots = self.slots(&method.def, &ty)?;
                    let effects = match ty.eff() {
                        Some(Eff::Params(ps)) => ps.len() as u32,
                        _ => 0,
                    };
                    let scheme = Scheme {
                        params: self.generics.clone(),
                        bounds: self.bounds.clone(),
                        ty,
                        effects,
                    };
                    Ok((scheme, slots))
                });
                self.clear_generics();
                let (scheme, slots) = scheme?;
                methods.push(TraitMethodInfo {
                    name: method.def.method_name().into(),
                    scheme,
                    slots,
                    default: method.default,
                });
            }
            self.traits.get_mut(&def.name).expect("defined").methods = methods;
        }
        Ok(())
    }

    /// Check a trait's default methods: as generic functions of `Self`,
    /// a type that has the trait.
    fn trait_defaults(&mut self, def: &TraitDef) -> Checked<()> {
        let info = self.traits[&def.name].clone();
        for (method, m) in def.methods.iter().zip(&info.methods) {
            if !method.default {
                continue;
            }
            self.pos = method.def.pos;
            // Its effect parameters as nodes, to see what reaches its own.
            let name: Rc<str> = format!("{}.{}", def.name, m.name).into();
            let n = m.scheme.effects;
            let params: Vec<u32> = (0..n).map(|i| self.effects.labelled(&name, i)).collect();
            let own = self.effects.fresh();
            let ty = map_effects_with(&m.scheme.ty, &mut |eff| match eff {
                Eff::Params(ps) if ps.len() == 1 => Eff::Node(params[ps[0] as usize]),
                eff => eff.clone(),
            });
            let ty = match ty {
                Ty::Fn(ps, ret, _) => Ty::Fn(ps, ret, Eff::Node(own)),
                ty => ty,
            };
            self.effects
                .provisional
                .insert(name.clone(), effects::Provisional { params, own });
            self.trait_methods.push(name);
            let result = self
                .set_generics(&method.def)
                .and_then(|()| self.function(&method.def, &ty));
            self.clear_generics();
            result?;
        }
        Ok(())
    }

    /// The type an impl is for, with its type parameters: `List<T>`.
    pub fn impl_target(&self, def: &ImplDef) -> Checked<Ty> {
        let args: Vec<Ty> = def
            .args
            .iter()
            .map(|a| {
                Ty::Param(
                    def.generics
                        .iter()
                        .position(|g| g == a)
                        .expect("a type parameter") as u32,
                )
            })
            .collect();
        let arity = |n: usize| {
            if args.len() == n {
                Ok(())
            } else {
                Err(format!(
                    "{} takes {n} type argument{}",
                    def.target,
                    if n == 1 { "" } else { "s" }
                ))
            }
        };
        let ty = match &*def.target {
            "Nil" => Ty::Nil,
            "Bool" => Ty::Bool,
            "Float" => Ty::Float,
            "Char" => Ty::Char,
            "Str" => Ty::Str,
            "Bytes" => Ty::Bytes,
            "Range" => Ty::Range,
            name if Width::named(name).is_some() => Width::named(name).expect("named").ty(),
            "List" => {
                arity(1)?;
                return Ok(Ty::list(args[0].clone()));
            }
            name => {
                let Some(info) = self.type_info(name) else {
                    if self.is_trait(name) {
                        return Err(format!(
                            "{name} is a trait: an impl is for a type, like impl Show for Point"
                        ));
                    }
                    return Err(format!("unknown type {name}"));
                };
                if let Body::Refined(base) = &info.body {
                    let base = self.display(base);
                    return Err(format!(
                        "{name} has the traits that {base} has: write impl {} for {base}",
                        def.trait_name
                    ));
                }
                arity(info.params)?;
                return Ok(Ty::Named(def.target.clone(), args.into()));
            }
        };
        arity(0)?;
        Ok(ty)
    }

    /// The globals an impl defines: a method of its type for each of its
    /// trait's methods, its own or the trait's default.
    fn impl_globals(&self, def: &ImplDef) -> Vec<Rc<str>> {
        self.traits.get(&def.trait_name).map_or_else(Vec::new, |info| {
            info.methods
                .iter()
                .map(|m| format!("{}.{}", def.target, m.name).into())
                .collect()
        })
    }

    /// Whether the statement defines the global `name`.
    fn defines(&self, stmt: &StmtKind, name: &str) -> bool {
        match stmt {
            StmtKind::Impl(def) => self.impl_globals(def).iter().any(|g| **g == *name),
            kind => defined_names(kind).iter().any(|n| ***n == *name),
        }
    }

    /// Fail unless an impl can give `target` the built-in trait `which`: only
    /// `Eq`, and only for a class.
    fn can_implement(&self, which: Auto, target: &Rc<str>) -> Checked<()> {
        let name = which.name();
        if which != Auto::Eq {
            return Err(format!(
                "{name} is not implemented by hand: {}",
                match which {
                    Auto::Ord => "only integers, Floats, Chars and Strs have an order",
                    _ => "a type has it when everything it holds does",
                }
            ));
        }
        let info = self.type_info(target);
        if info.as_ref().is_some_and(|info| info.resource) {
            return Err(format!(
                "{target} is a resource, and resources cannot be compared"
            ));
        }
        // The prelude's Map and Set are classes that count as values.
        if !info.is_some_and(|info| info.class) || matches!(&**target, "Map" | "Set") {
            return Err(format!(
                "impl {name} is only for a class: any other type has {name} when everything it holds does"
            ));
        }
        Ok(())
    }

    /// Define an impl's methods, from their signatures, and the methods
    /// its type gets from the trait's defaults. `names` are the block's
    /// other definitions.
    fn define_impl(&mut self, def: &ImplDef, names: &BTreeSet<Rc<str>>) -> Checked<()> {
        let trait_name = &def.trait_name;
        if let Some(which) = Auto::named(trait_name) {
            self.can_implement(which, &def.target)?;
        }
        let Some(info) = self.traits.get(trait_name).cloned() else {
            if self.type_info(trait_name).is_some() {
                return Err(format!("{trait_name} is a type, not a trait"));
            }
            return Err(format!("unknown trait {trait_name}"));
        };
        let target = self.impl_target(def)?;
        let key = &def.target;
        for m in &info.methods {
            hides_built_in(key, &m.name)?;
        }
        let title = def.title();
        let mut provided = BTreeSet::new();
        for method in &def.methods {
            let name = method.method_name();
            if !info.methods.iter().any(|m| *m.name == *name) {
                self.pos = method.pos;
                let all: Vec<&str> = info.methods.iter().map(|m| &*m.name).collect();
                return Err(format!(
                    "{trait_name} has no method {name} (its methods: {})",
                    if all.is_empty() {
                        "none".into()
                    } else {
                        all.join(", ")
                    }
                ));
            }
            provided.insert(name);
        }
        let missing: Vec<&str> = info
            .methods
            .iter()
            .filter(|m| !m.default && !provided.contains(&*m.name))
            .map(|m| &*m.name)
            .collect();
        if !missing.is_empty() {
            return Err(format!("impl {title} needs {}", missing.join(", ")));
        }
        if self.types.get(key).is_some_and(|t| t.resource) {
            if info.methods.iter().any(|m| &*m.name == "drop") {
                return Err(format!(
                    "a resource's drop is its own: fn {key}.drop(self), not one from a trait"
                ));
            }
            // A default could keep or give away the self it is lent.
            if let Some(m) = info.methods.iter().find(|m| !provided.contains(&*m.name)) {
                return Err(format!(
                    "{key} is a resource, so impl {title} gives it every method itself: add {}",
                    m.name
                ));
            }
        }
        for m in &info.methods {
            let global = format!("{key}.{}", m.name);
            if let Some(owner) = self.owners.get(&*global)
                && owner != trait_name
            {
                return Err(format!(
                    "{key} already has a method {} from impl {owner} for {key}: two traits cannot give a type the same method",
                    m.name
                ));
            }
            if !provided.contains(&*m.name) && names.contains(&*global) {
                return Err(format!(
                    "{global} is defined twice here: it comes from {trait_name}'s default"
                ));
            }
            if !provided.contains(&*m.name)
                && self.globals.contains_key(&*global)
                && self.owners.get(&*global) != Some(trait_name)
            {
                return Err(format!(
                    "{key} has a method {} of its own, which {trait_name}'s default would replace: give impl {title} its own {}",
                    m.name, m.name
                ));
            }
        }
        // The impl's type parameters come first in each method's.
        let n = def.generics.len();
        let fill = |own: usize| -> Vec<Ty> {
            std::iter::once(target.clone())
                .chain((0..own).map(|k| Ty::Param((n + k) as u32)))
                .collect()
        };
        for method in &def.methods {
            self.pos = method.pos;
            let name = method.name.as_ref().expect("named");
            let m = info
                .methods
                .iter()
                .find(|m| *m.name == *method.method_name())
                .expect("a method of the trait");
            self.set_generics(method)?;
            self.self_ty = Some(target.clone());
            let ty = self.signature_as(method, Sig::Top(name.clone()));
            self.self_ty = None;
            let ty = ty?;
            self.trait_methods.push(name.clone());
            let own = m.scheme.params.len() - 1;
            let expected = replace_params(&m.scheme.ty, &fill(own));
            // Whether it suspends is checked once its body is (see
            // `trait_methods`), not by its type.
            let expected = match (expected, ty.eff()) {
                (Ty::Fn(ps, ret, _), Some(eff)) => Ty::Fn(ps, ret, eff.clone()),
                (expected, _) => expected,
            };
            let as_sets = |bounds: &[Rc<[Rc<str>]>]| -> Vec<BTreeSet<Rc<str>>> {
                bounds.iter().map(|b| b.iter().cloned().collect()).collect()
            };
            let bounds_fit = self
                .bounds
                .get(n..)
                .is_some_and(|b| as_sets(b) == as_sets(&m.scheme.bounds[1..]));
            if self.generics.len() != n + own || !bounds_fit || !self.unify(&ty, &expected) {
                let expected = Scheme {
                    params: def
                        .generics
                        .iter()
                        .cloned()
                        .chain(m.scheme.params[1..].iter().cloned())
                        .collect(),
                    bounds: def
                        .bounds
                        .iter()
                        .map(|b| b.iter().cloned().collect())
                        .chain(m.scheme.bounds[1..].iter().cloned())
                        .collect(),
                    ty: expected,
                    effects: 0,
                };
                let found = Scheme {
                    params: self.generics.clone(),
                    bounds: self.bounds.clone(),
                    ty,
                    effects: 0,
                };
                return Err(format!(
                    "{name} should be {expected}, as trait {trait_name} says, not {found}"
                ));
            }
            // Calls go by the trait, whichever type's method they reach.
            let optional = method.params.iter().find(|p| p.default.is_some());
            if let Some(what) = optional.map(|p| &p.name).or(method.symmetric.first()) {
                return Err(format!(
                    "{name} takes its arguments as trait {trait_name} says: leave out what it says of {what}, its {}",
                    if optional.is_some() {
                        "default"
                    } else {
                        "symmetric"
                    }
                ));
            }
            let own = method.params.iter().filter(|p| &*p.name != "self");
            for (slot, own) in m.slots.as_ref().into_iter().flat_map(|s| s.iter()).zip(own) {
                if slot.named() && !same_param(&slot.name, &own.name) {
                    return Err(format!(
                        "{name} has {} where trait {trait_name} has {}: calls go by the trait's names, so use them here too",
                        own.name, slot.name
                    ));
                }
            }
            self.define(name, ty, Kind::Fn)?;
            self.globals.get_mut(name).expect("defined").slots = m.slots.clone();
            self.clear_generics();
        }
        // The defaults it leaves to the trait.
        let impl_bounds: Vec<Rc<[Rc<str>]>> =
            def.bounds.iter().map(|b| b.iter().cloned().collect()).collect();
        for m in info.methods.iter().filter(|m| !provided.contains(&*m.name)) {
            let own = m.scheme.params.len() - 1;
            let mut uses = info.uses.clone();
            uses.insert(trait_name.clone());
            let scheme = Scheme {
                params: def
                    .generics
                    .iter()
                    .cloned()
                    .chain(m.scheme.params[1..].iter().cloned())
                    .collect(),
                bounds: impl_bounds
                    .iter()
                    .cloned()
                    .chain(m.scheme.bounds[1..].iter().cloned())
                    .collect(),
                ty: replace_params(&m.scheme.ty, &fill(own)),
                effects: m.scheme.effects,
            };
            self.globals.insert(
                format!("{key}.{}", m.name).into(),
                Global {
                    scheme,
                    kind: Kind::Fn,
                    uses,
                    static_fn: false,
                    owns: Rc::new([]),
                    slots: m.slots.clone(),
                    moves: Rc::new([]),
                    changes: None,
                    given: false,
                    requires: Rc::new([]),
                    checks_caller: false,
                },
            );
        }
        // Methods the trait no longer has go: from an earlier impl of it.
        let prefix = format!("{key}.");
        let stale: Vec<Rc<str>> = self
            .owners
            .iter()
            .filter(|(global, owner)| {
                *owner == trait_name
                    && global.starts_with(&prefix)
                    && !info.methods.iter().any(|m| *m.name == global[prefix.len()..])
            })
            .map(|(global, _)| global.clone())
            .collect();
        for global in stale {
            self.globals.remove(&global);
            self.removed.insert(global);
        }
        self.owners
            .retain(|global, owner| owner != trait_name || !global.starts_with(&prefix));
        for m in &info.methods {
            self.owners
                .insert(format!("{key}.{}", m.name).into(), trait_name.clone());
        }
        let arg_bounds = def
            .args
            .iter()
            .map(|a| {
                let i = def
                    .generics
                    .iter()
                    .position(|g| g == a)
                    .expect("a type parameter");
                impl_bounds[i].clone()
            })
            .collect();
        self.impls.insert(
            (trait_name.clone(), key.clone()),
            Rc::new(ImplInfo { arg_bounds, title }),
        );
        Ok(())
    }

    /// Check an impl's methods' bodies, for their global names.
    fn impl_bodies(&mut self, def: &ImplDef) -> Checked<Vec<Rc<str>>> {
        let target = self.impl_target(def)?;
        let mut names = Vec::new();
        for method in &def.methods {
            self.pos = method.pos;
            let name = method.name.clone().expect("named");
            let ty = self.globals[&name].scheme.ty.clone();
            self.user = User::Global(name.clone());
            let result = self.set_generics(method).and_then(|()| {
                self.self_ty = Some(target.clone());
                self.function(method, &ty)
            });
            self.self_ty = None;
            self.clear_generics();
            result?;
            let mut uses = std::mem::take(&mut self.uses);
            uses.insert(def.trait_name.clone());
            self.globals.get_mut(&name).expect("defined").uses = uses;
            names.push(name);
        }
        Ok(names)
    }

    /// Define the block's records and enums, before anything else, so
    /// they can refer to each other (and themselves) in any order.
    fn define_types(&mut self, block: &Block) -> Checked<()> {
        // A function type in a type definition can hold any function.
        let effs = std::mem::replace(&mut self.fn_effs, FnEffs::Never);
        let result = self.define_types_in(block);
        self.fn_effs = effs;
        result
    }

    fn define_types_in(&mut self, block: &Block) -> Checked<()> {
        let defs: Vec<(&Stmt, &Rc<TypeDef>)> = block
            .stmts
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Type(def) => Some((s, def)),
                _ => None,
            })
            .collect();
        let capital = |name: &str| own_name(name).starts_with(|c: char| c.is_ascii_uppercase());
        for (stmt, def) in &defs {
            self.pos = stmt.pos;
            if !self.scopes.is_empty() {
                return Err(
                    "records, classes and enums are defined at the top level, not inside a block".into(),
                );
            }
            let name = &def.name;
            // What its earlier definition gave it goes: the new one gives it
            // again.
            let prefix = format!("{name}.");
            let given = |global: &str, g: &Global| g.given && global.starts_with(&prefix);
            let stale: Vec<Rc<str>> = self
                .globals
                .iter()
                .filter(|(global, g)| given(global, g))
                .map(|(global, _)| global.clone())
                .collect();
            for global in stale {
                self.globals.remove(&global);
                self.removed.insert(global);
            }
            // (The prelude defines some of them.)
            let built_in = COLLECTIONS.contains(&own_name(name))
                || BUILT_IN_TYPES.contains(&own_name(name))
                || own_name(name) == STREAM;
            if built_in && !self.in_prelude {
                return Err(format!("{name} is built in: pick another name"));
            }
            if !capital(name) {
                return Err(format!(
                    "type names start with a capital letter, like {}",
                    capitalize(name)
                ));
            }
            if own_name(name) == "Self" {
                return Err(format!("{name} is built in: pick another name"));
            }
            if self.is_trait(name) {
                return Err(format!("{name} is a trait: pick another name"));
            }
            for param in &def.generics {
                // A module or a library does not see the program's own types
                // (the root's, the world's, and those a block takes), so its
                // type parameters can have their names.
                let sees_them = !name.contains('/');
                let a_type = BUILT_IN_TYPES.contains(&&**param)
                    || COLLECTIONS.contains(&&**param)
                    || matches!(&**param, "Self" | STREAM)
                    || sees_them
                        && (defs.iter().any(|(_, d)| d.name == *param) || self.types.contains_key(param));
                if a_type {
                    return Err(format!(
                        "{param} is a type: name {name}'s type parameter something else, like {name}<T>"
                    ));
                }
                if self.is_trait(param) {
                    return Err(format!(
                        "{param} is a trait: name {name}'s type parameter something else, like {name}<T>"
                    ));
                }
            }
            // Every name first, so field types can name any of them.
            self.types.insert(
                name.clone(),
                TypeInfo {
                    params: def.generics.len(),
                    generics: def.generics.iter().cloned().collect(),
                    bounds: def.bounds.iter().map(|b| b.iter().cloned().collect()).collect(),
                    body: Body::Record(Vec::new()),
                    rules: block.stmts.iter().find_map(|s| match &s.kind {
                        StmtKind::Fn(f) if f.source == def.source && f.checks(name) => Some(f.clone()),
                        _ => None,
                    }),
                    class: matches!(def.body, TypeBody::Class(_) | TypeBody::Resource(_)),
                    resource: matches!(def.body, TypeBody::Resource(_)),
                    vars: match &def.body {
                        TypeBody::Class(fields) | TypeBody::Resource(fields) => fields
                            .iter()
                            .filter(|(_, _, mutable)| mutable.0)
                            .map(|(f, ..)| f.clone())
                            .collect(),
                        _ => Rc::new([]),
                    },
                    defaults: Rc::default(),
                    source: def.source.clone(),
                },
            );
        }
        for (stmt, def) in &defs {
            self.pos = stmt.pos;
            let fields: Vec<&Rc<str>> = match &def.body {
                TypeBody::Record(fields) => fields.iter().map(|(f, _)| f).collect(),
                TypeBody::Class(fields) | TypeBody::Resource(fields) => {
                    fields.iter().map(|(f, ..)| f).collect()
                }
                TypeBody::Enum(cases) => cases
                    .iter()
                    .filter_map(|(_, holds)| match holds {
                        Holds::Fields(fields) => Some(fields),
                        _ => None,
                    })
                    .flatten()
                    .map(|(f, _)| f)
                    .collect(),
                TypeBody::Refined(_) => Vec::new(),
            };
            if !self.host_lines.contains(&def.pos.line)
                && let Some(field) = fields.iter().find(|f| f.starts_with("__"))
            {
                return Err(format!(
                    "{field}: names starting with __ are for the code made for a world's imports"
                ));
            }
            let field_types: Vec<&TypeExpr> = match &def.body {
                TypeBody::Record(fields) => fields.iter().map(|(_, te)| te).collect(),
                TypeBody::Class(fields) | TypeBody::Resource(fields) => {
                    fields.iter().map(|(_, te, _)| te).collect()
                }
                TypeBody::Enum(cases) => cases.iter().flat_map(|(_, holds)| holds.types()).collect(),
                TypeBody::Refined(base) => vec![base],
            };
            if field_types.into_iter().any(names_iter) {
                return Err(format!(
                    "{} cannot keep an Iter: an Iter is used where it is made, like xs.iter().map(f).sum()",
                    def.name
                ));
            }
            // Its type parameters are in force in its fields' types.
            let saved = std::mem::replace(&mut self.generics, def.generics.iter().cloned().collect());
            let saved_bounds = std::mem::replace(&mut self.bounds, self.types[&def.name].bounds.clone());
            let body = self.type_body(def);
            self.generics = saved;
            self.bounds = saved_bounds;
            let body = body?;
            for (i, param) in def.generics.iter().enumerate() {
                // A Stream's say what its writer gives, which its type does not.
                let writer = body.types().any(|ty| *ty == Ty::Writer);
                if !writer && !body.types().any(|ty| ty.has_param(i as u32)) {
                    return Err(format!(
                        "{} never uses its type parameter {param}: give a field or case a {param}, or leave {param} out",
                        def.name
                    ));
                }
            }
            self.types.get_mut(&def.name).expect("defined").body = body;
        }
        // A type that holds itself (through others or not) passes its
        // type parameters on as they are: `Tree<T>` may hold a
        // `List<Tree<T>>`, not a `Tree<List<T>>`, which would hold a
        // `Tree<List<List<T>>>`, and so on without end.
        for (stmt, def) in &defs {
            self.pos = stmt.pos;
            for ty in self.types[&def.name].body.types() {
                if let Some(bad) = self.growing(ty, &def.name) {
                    return Err(format!(
                        "{} holds {}, which holds {} again: a type that holds itself passes its type parameters on as they are, like {}<{}>",
                        def.name,
                        bad.show(&self.types[&def.name].generics),
                        def.name,
                        def.name,
                        def.generics.join(", ")
                    ));
                }
            }
        }
        // A class cannot hold a resource: it can be shared, and a shared
        // holder has no one moment to drop it. (A record holding one is
        // moved like one, so it has one owner.)
        for (stmt, def) in &defs {
            self.pos = stmt.pos;
            if !matches!(def.body, TypeBody::Class(_)) {
                continue;
            }
            let Body::Record(fields) = self.types[&def.name].body.clone() else {
                continue;
            };
            for (field, ty) in &fields {
                if self.affine(ty) {
                    return Err(format!(
                        "a class cannot hold a resource ({field}: {}): make {} a resource too",
                        self.display(ty),
                        def.name
                    ));
                }
            }
        }
        // Nor one defined earlier, whose field's type just became one.
        if !defs.is_empty() {
            let mut names: Vec<&Rc<str>> = self.types.keys().collect();
            names.sort();
            for name in names {
                let info = &self.types[name];
                let Body::Record(fields) = &info.body else {
                    continue;
                };
                if !info.class || info.resource {
                    continue;
                }
                if let Some((field, ty)) = fields.iter().find(|(_, ty)| self.affine(ty)) {
                    self.pos = defs[0].0.pos;
                    return Err(format!(
                        "{name} holds {field}: {}, which would be a resource: make {name} a resource too, in the same input",
                        self.display(ty)
                    ));
                }
            }
        }
        self.defaults(defs)
    }

    /// Check the defaults of the fields of `defs`, each after those of the
    /// records its own are made of, and note them for [`Checker::record`].
    fn defaults(&mut self, defs: Vec<(&Stmt, &Rc<TypeDef>)>) -> Checked<()> {
        let mut todo: Vec<&Rc<TypeDef>> = defs.into_iter().map(|(_, def)| def).collect();
        todo.retain(|def| !def.defaults.is_empty());
        while !todo.is_empty() {
            let ready = |def: &&Rc<TypeDef>| {
                let mut made = Vec::new();
                def.defaults
                    .iter()
                    .for_each(|(_, value)| records_in(value, &mut made));
                !todo.iter().any(|other| made.contains(&other.name))
            };
            let Some(next) = todo.iter().position(ready) else {
                self.pos = todo[0].defaults[0].1.pos;
                return Err(format!(
                    "a default of {} is made with that default again, without end: give the field a value there",
                    todo[0].name
                ));
            };
            let def = todo.remove(next);
            let info = self.types[&def.name].clone();
            let Body::Record(fields) = &info.body else {
                unreachable!("only fields have defaults");
            };
            let saved = std::mem::replace(&mut self.generics, info.generics.clone());
            let saved_bounds = std::mem::replace(&mut self.bounds, info.bounds.clone());
            let mut defaults = Vec::new();
            for (field, value) in &def.defaults {
                self.pos = value.pos;
                let Some(constant) = value.constant() else {
                    return Err(not_constant(field));
                };
                let (_, ty) = fields.iter().find(|(f, _)| f == field).expect("its own field");
                self.expect(value, ty, &format!("the default of {field}"))?;
                defaults.push((field.clone(), At::new(value.pos, constant)));
            }
            self.generics = saved;
            self.bounds = saved_bounds;
            self.types.get_mut(&def.name).expect("defined").defaults = Rc::new(defaults);
        }
        Ok(())
    }

    /// The parameters of `def`, a function of type `ty`, as its calls see
    /// them. Their defaults have to be constants of their types.
    fn slots(&mut self, def: &FnDef, ty: &Ty) -> Checked<Slots> {
        let Ty::Fn(types, ..) = ty else {
            unreachable!("a function's type");
        };
        let mut slots = Vec::new();
        for (i, (param, ty)) in def.params.iter().zip(types.iter()).enumerate() {
            if &*param.name == "self" {
                continue;
            }
            let default = match &param.default {
                Some(value) => {
                    let outer = std::mem::replace(&mut self.pos, value.pos);
                    let Some(constant) = value.constant() else {
                        return Err(not_constant(&param.name));
                    };
                    self.expect(value, ty, &format!("the default of {}", param.name))?;
                    self.pos = outer;
                    Some(Rc::new(At::new(value.pos, constant)))
                }
                None => None,
            };
            slots.push(Slot {
                name: called(&param.name),
                twin: def.twin(i).map(called),
                default,
            });
        }
        Ok(Some(slots.into()))
    }

    /// The parameters of the function `f`, a local or a global, if calls
    /// can name them.
    fn slots_of(&self, f: &str) -> Slots {
        match self.local_at(f) {
            Some((_, local)) => local.slots.clone(),
            None => self.globals.get(f)?.slots.clone(),
        }
    }

    /// Match the arguments of a call of `f` with its parameters `slots`:
    /// the names they give are right, those that have to have one do, and
    /// each parameter left out gets its default. As in a record, a variable
    /// with the parameter's own name says which it is: `move(from, to)`.
    fn arrange(&mut self, f: &str, slots: &Slots, args: &Args) -> Checked<()> {
        let names = || args.names.iter().flatten();
        let Some(slots) = slots else {
            return match names().next() {
                Some(name) => {
                    self.pos = name.pos;
                    Err(format!(
                        "{f} has no names for its arguments: leave out {}:",
                        name.node
                    ))
                }
                None => Ok(()),
            };
        };
        // Then the call says how many it takes.
        let all_required = slots.iter().all(|s| s.default.is_none());
        if all_required && names().next().is_none() && args.given.len() != slots.len() {
            return Ok(());
        }
        let call = self.pos;
        let mut defaults = Vec::new();
        let mut next = 0;
        for ((name, value), variable) in args.names.iter().zip(&args.given).zip(&args.variables) {
            let at = match name {
                Some(name) => {
                    self.pos = name.pos;
                    let Some(at) = slots.iter().position(|s| s.name == name.node) else {
                        let has: Vec<&str> = slots.iter().map(|s| &*s.name).collect();
                        return Err(match has.is_empty() {
                            true => format!("{f} has no parameter {}: it takes none", name.node),
                            false => format!("{f} has no parameter {}, only {}", name.node, has.join(", ")),
                        });
                    };
                    if at < next {
                        let given = !defaults.iter().any(|(i, _)| *i == at);
                        return Err(match given {
                            true => format!("{f} gets its argument {} twice", name.node),
                            false => format!(
                                "{} goes before {}: arguments are in the order of {f}'s parameters",
                                name.node,
                                slots[next - 1].name
                            ),
                        });
                    }
                    at
                }
                None => {
                    self.pos = value.pos;
                    let Some(slot) = slots.get(next) else {
                        let n = slots.len();
                        return Err(format!(
                            "{f} takes {n} argument{} at most, not {}",
                            if n == 1 { "" } else { "s" },
                            args.given.len()
                        ));
                    };
                    let name = &slot.name;
                    if slot.default.is_some() {
                        let named = slots[next..]
                            .iter()
                            .position(|s| Some(&s.name) == variable.as_ref());
                        next + named
                            .ok_or_else(|| format!("{name} is optional in {f}, so name it: {name}: ..."))?
                    } else if Some(name) == variable.as_ref() {
                        next
                    } else if let Some(twin) = &slot.twin {
                        return Err(format!(
                            "name this argument of {f}, as {name}: ... ({name} and {twin} are of one type, so nothing would tell if they were swapped)"
                        ));
                    } else {
                        next
                    }
                }
            };
            self.pos = call;
            self.left_out(f, slots, next..at, &mut defaults)?;
            next = at + 1;
        }
        self.left_out(f, slots, next..slots.len(), &mut defaults)?;
        args.defaults.get_or_init(|| defaults);
        Ok(())
    }

    /// Give the parameters of `f` in `range`, which a call leaves out, their
    /// defaults, or fail if one has none.
    fn left_out(
        &self,
        f: &str,
        slots: &[Slot],
        range: std::ops::Range<usize>,
        defaults: &mut Vec<(usize, At<Expr>)>,
    ) -> Checked<()> {
        for at in range {
            let Some(value) = &slots[at].default else {
                return Err(format!("{f} needs its argument {} too", slots[at].name));
            };
            let constant = value.constant().expect("checked where it is defined");
            // An error about it is the call's.
            defaults.push((at, At::new(self.pos, constant)));
        }
        Ok(())
    }

    /// Check that the traits the block's types ask of their type
    /// parameters are defined (traits are defined after types).
    fn type_bounds_known(&mut self, block: &Block) -> Checked<()> {
        for stmt in &block.stmts {
            let StmtKind::Type(def) = &stmt.kind else {
                continue;
            };
            for (param, bounds) in def.generics.iter().zip(&def.bounds) {
                for bound in bounds {
                    if !self.is_trait(bound) {
                        self.pos = stmt.pos;
                        return Err(if self.type_info(bound).is_some() {
                            format!(
                                "{bound} is a type, not a trait: {param} must be a trait's, like {param}: Show"
                            )
                        } else {
                            format!("unknown trait {bound}")
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Note that the type arguments `args` of the type `name` must have
    /// the traits it asks of them: checked once the input is.
    fn well_formed(&mut self, name: &str, args: &[Ty]) {
        let Some(info) = self.type_info(name) else {
            return;
        };
        for (arg, bounds) in args.iter().zip(info.bounds.iter()) {
            for bound in bounds.iter() {
                self.oblige(arg, bound);
            }
        }
    }

    /// The traits a function's type parameters have without saying so:
    /// for each type it takes or makes that asks traits of its arguments,
    /// those its type parameters are given as. `fn Map<K, V>.get(self,
    /// key: K)` has `K: Key` if `record Map<K: Key, V>`.
    fn implied_bounds(&self, te: &TypeExpr, generics: &[Rc<str>], out: &mut [Vec<Rc<str>>]) {
        match te {
            TypeExpr::Named(name, args) => {
                if let Some(info) = self.types.get(name) {
                    for (arg, bounds) in args.iter().zip(info.bounds.iter()) {
                        if let TypeExpr::Named(g, inner) = arg
                            && inner.is_empty()
                            && let Some(i) = generics.iter().position(|x| x == g)
                        {
                            for bound in bounds.iter() {
                                if !out[i].contains(bound) {
                                    out[i].push(bound.clone());
                                }
                            }
                        }
                    }
                }
                args.iter().for_each(|a| self.implied_bounds(a, generics, out));
            }
            TypeExpr::Fn(params, ret) => {
                params.iter().for_each(|p| self.implied_bounds(p, generics, out));
                if let Some(ret) = ret {
                    self.implied_bounds(ret, generics, out);
                }
            }
            TypeExpr::Tuple(parts) => parts.iter().for_each(|p| self.implied_bounds(p, generics, out)),
        }
    }

    /// A type in `ty` that holds the type `name` (or is it) and takes a
    /// type argument that holds a type parameter but is not one: then
    /// each copy of `name` holds a bigger one. (`Tree<Int>` is fine.)
    fn growing(&self, ty: &Ty, name: &Rc<str>) -> Option<Ty> {
        match ty {
            Ty::List(item) | Ty::Iter(item, _) => self.growing(item, name),
            Ty::Tuple(parts) => parts.iter().find_map(|p| self.growing(p, name)),
            Ty::Fn(params, ret, _) => params
                .iter()
                .chain(std::iter::once(&**ret))
                .find_map(|p| self.growing(p, name)),
            Ty::Named(n, args) => {
                let grows = |a: &Ty| !matches!(a, Ty::Param(_)) && has_any_param(a);
                if args.iter().any(grows) && self.holds_type(n, name) {
                    return Some(ty.clone());
                }
                args.iter().find_map(|a| self.growing(a, name))
            }
            _ => None,
        }
    }

    /// Whether the type `from` is `to` or holds it, through any others.
    fn holds_type(&self, from: &Rc<str>, to: &Rc<str>) -> bool {
        let mut seen: Vec<Rc<str>> = Vec::new();
        let mut todo = vec![from.clone()];
        while let Some(at) = todo.pop() {
            if at == *to {
                return true;
            }
            if seen.contains(&at) {
                continue;
            }
            seen.push(at.clone());
            let Some(info) = self.types.get(&at) else {
                continue;
            };
            let mut names = Vec::new();
            for ty in info.body.types() {
                named_in(ty, &mut names);
            }
            todo.extend(names);
        }
        false
    }

    /// What a type definition's fields or cases hold.
    fn type_body(&mut self, def: &TypeDef) -> Checked<Body> {
        Ok(match &def.body {
            TypeBody::Record(fields) => Body::Record(
                fields
                    .iter()
                    .map(|(field, te)| Ok((field.clone(), self.type_expr(te)?)))
                    .collect::<Checked<_>>()?,
            ),
            TypeBody::Class(fields) | TypeBody::Resource(fields) => Body::Record(
                fields
                    .iter()
                    .map(|(field, te, _)| Ok((field.clone(), self.type_expr(te)?)))
                    .collect::<Checked<_>>()?,
            ),
            TypeBody::Enum(cases) => {
                let mut out = Vec::new();
                for (case, holds) in cases {
                    if !own_name(case).starts_with(|c: char| c.is_ascii_uppercase()) {
                        return Err(format!(
                            "case names start with a capital letter, like {}",
                            capitalize(case)
                        ));
                    }
                    out.push((case.clone(), holds.try_map(|te| self.type_expr(te))?));
                }
                Body::Enum(out)
            }
            TypeBody::Refined(base) => {
                let ty = self.type_expr(base)?;
                match ty.width() {
                    None if !matches!(ty, Ty::Float | Ty::Char | Ty::Str) => {
                        return Err(format!(
                            "a type with a where is made of numbers, Chars or Strs, not {}: a record can have a where too",
                            self.display(&ty)
                        ));
                    }
                    _ => Body::Refined(ty),
                }
            }
        })
    }

    /// Whether values of `ty` are resources or hold one (an Option of one,
    /// an enum with a case that holds one, a record with a field that
    /// does, a list of them): moved, never copied.
    pub fn affine(&self, ty: &Ty) -> bool {
        self.affine_in(ty, &mut Vec::new())
    }

    fn affine_in(&self, ty: &Ty, seen: &mut Vec<Rc<str>>) -> bool {
        let (name, args) = match self.resolve(ty) {
            // A list of resources owns them.
            Ty::List(item) => return self.affine_in(&item, seen),
            // So does a tuple, as a record.
            Ty::Tuple(parts) => return parts.iter().any(|p| self.affine_in(p, seen)),
            Ty::Named(name, args) => (name, args),
            Ty::Param(i) => return self.resource_param == Some(i),
            _ => return false,
        };
        if args.iter().any(|a| self.affine_in(a, seen)) {
            return true;
        }
        if seen.contains(&name) {
            return false;
        }
        let Some(info) = self.types.get(&name) else {
            return false;
        };
        if info.resource {
            return true;
        }
        seen.push(name);
        match &info.body {
            Body::Enum(cases) => cases.iter().any(|(_, holds)| {
                holds
                    .types()
                    .any(|ty| self.affine_in(&replace_params(ty, &args), seen))
            }),
            // A record holding one owns it; a class cannot hold one.
            Body::Record(fields) if !info.class => fields.iter().any(|(_, ty)| {
                let ty = replace_params(ty, &args);
                self.affine_in(&ty, seen)
            }),
            Body::Record(_) | Body::Refined(_) => false,
        }
    }

    /// The local variable `name`, innermost first, and the depth of its
    /// scope.
    fn local_at(&self, name: &str) -> Option<(usize, &Local)> {
        self.scopes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(depth, scope)| scope.get(name).map(|local| (depth, local)))
    }

    /// A local named `name` would hide one of the scopes around it:
    /// two names for different things in one function, which is an error.
    ///
    /// A name defined in the innermost scope (`fresh` false) is looked for
    /// in the scopes around it: a second one in the same scope is caught
    /// apart. Parameters and a loop's variable go in a scope not pushed
    /// yet (`fresh` true): every scope there is now is around them.
    fn not_shadowing(&self, name: &str, fresh: bool) -> Checked<()> {
        // (A name no program can write is the parser's, as for the item of a
        // loop that takes it apart: its uses are where it is defined.)
        if is_ignored(name) || name.starts_with('(') {
            return Ok(());
        }
        let outer = match (self.scopes.len(), fresh) {
            (0, _) => return Ok(()),
            (_, true) => &self.scopes[..],
            (n, false) => &self.scopes[..n - 1],
        };
        match outer.iter().rev().find_map(|scope| scope.get(name)) {
            Some(local) => Err(format!(
                "{name} is already defined on line {}: pick another name for this one",
                local.pos.line
            )),
            None => Ok(()),
        }
    }

    /// The code being checked reads the local `name`, if it is one.
    fn note_read(&mut self, name: &str) {
        if let Some(local) = self.scopes.iter_mut().rev().find_map(|s| s.get_mut(name)) {
            local.used = true;
        }
    }

    /// The code being checked changes the local `name`, if it is one.
    fn note_change(&mut self, name: &str) {
        if let Some((depth, _)) = self.local_at(name) {
            for around in &mut self.loops_moved {
                around.changed.insert((depth, name.into()));
            }
        }
        if let Some(local) = self.scopes.iter_mut().rev().find_map(|s| s.get_mut(name)) {
            local.changed = true;
        }
    }

    /// Close the innermost scope: what moved in it is gone with it. If
    /// it was checked to its end (`checked`), its locals nothing used,
    /// or vars never changed, are errors; after an error they may only
    /// look unused because the check stopped early.
    fn pop_scope(&mut self, checked: bool) {
        if let Some(scope) = self.scopes.last().filter(|_| checked) {
            for (name, local) in scope {
                if is_ignored(name) || &**name == "self" {
                    continue;
                }
                // Holding a resource is using it: its drop runs as the
                // scope ends.
                let error = if !local.used && !self.affine(&local.ty) {
                    match local.kind {
                        Kind::Fn => format!("{name} is never called: call it, or delete it"),
                        _ => format!("{name} is never used: use it, delete it, or name it _{name}"),
                    }
                } else if local.only_changed > 0 && local.only_changed == local.named && !local.changes {
                    format!(
                        "{name} is changed but never used, so its changes are lost: use {name} after them, or change the {} where it is kept",
                        collection(&self.resolve(&local.ty)).map_or("list", Collection::noun)
                    )
                } else if local.kind == Kind::Var && !local.changed {
                    format!("{name} never changes: define it with let {name} = ...")
                } else {
                    continue;
                };
                self.strict.push((local.pos, error));
            }
        }
        self.scopes.pop();
        let depth = self.scopes.len();
        self.moved.retain(|(d, _), _| *d != depth);
        self.handed_on.retain(|(d, ..)| *d != depth);
        self.snapshots.retain(|s| s.name.0 != depth);
    }

    /// `expr`, of type `ty`, is moved: into a variable, a field, an own
    /// parameter or a case, or out of its block. If it is a resource in a
    /// variable, the variable is done with.
    fn consume(&mut self, expr: &At<Expr>, ty: &Ty) -> Checked<()> {
        self.consume_to(Dest::Keep, expr, ty)
    }

    /// As [`Self::consume`], into `dest`.
    fn consume_to(&mut self, dest: Dest, expr: &At<Expr>, ty: &Ty) -> Checked<()> {
        if let Some(lent) = self.fn_lent(expr) {
            return Err(format!(
                "this function uses {lent}, a list lent to the function around it, so it cannot be kept: copy the list first (let copy = list({lent})) and use the copy in it"
            ));
        }
        self.maybe_moved(expr, ty);
        if !self.affine(ty) {
            // A lent variable of a type not known yet may turn out to be
            // a resource: check it again once the statement is done.
            if let Expr::Var(name) = &expr.node
                && let Some((_, local)) = self.local_at(name)
                && (local.lent || local.lends_list.is_some())
                && matches!(self.resolve(ty), Ty::Var(_))
            {
                let lender = local.lends_list.filter(|_| dest == Dest::Change);
                self.lent_moves.push((ty.clone(), name.clone(), self.pos, lender));
            }
            return self.hand_on(dest, expr, ty);
        }
        match &expr.node {
            Expr::Var(name) => {
                let Some((depth, local)) = self.local_at(name) else {
                    if !self.globals.contains_key(&**name) {
                        // A case, like None.
                        return Ok(());
                    }
                    return Err(format!(
                        "{name} is a global, which the session keeps: lend it to functions, or define it again to drop it"
                    ));
                };
                if local.lent {
                    return Err(lent_error(name));
                }
                self.not_lent_place(Some((name.clone(), Vec::new())), "moved")?;
                self.moved.insert((depth, name.clone()), Move::at(self.pos));
                Ok(())
            }
            // Out of a record (or tuple) the code owns: that is done with
            // too, and what else it holds drops when its scope ends.
            Expr::Field(base, _) if let Some(base_ty) = self.owned_record(base) => {
                self.consume(base, &base_ty)
            }
            Expr::Field(_, field) => Err(format!(
                "a resource cannot be moved out of its field (.{field}): lend it, like x.{field}.f()"
            )),
            Expr::Index(..) => Err("a resource cannot be moved out of a list".into()),
            _ => Ok(()),
        }
    }

    /// `expr`, of type `ty`, is moved. If that type is not all known yet
    /// and may turn out to be a resource, the variable it is in may be done
    /// with: note that, to check its later uses once the type is known.
    fn maybe_moved(&mut self, expr: &Expr, ty: &Ty) {
        if self.affine(ty) {
            return;
        }
        let ty = self.resolve_deep(ty);
        if !ty.has_vars() {
            return;
        }
        if let Expr::Field(base, _) = expr
            && self.owned_record(base).is_none()
        {
            return;
        }
        if let Expr::Var(_) | Expr::Field(..) = expr
            && let Some((root, _)) = place_path(expr)
            && let Some((depth, local)) = self.local_at(&root)
            && !local.lent
        {
            let pos = self.pos;
            let so_far = self.moved.entry((depth, root)).or_insert_with(|| Move::none(pos));
            if !so_far.gone {
                so_far.unsure.get_or_insert(ty);
            }
        }
    }

    /// The type of the place `expr`, if it is a record or a tuple that the
    /// code being checked owns: a local variable not lent to it, or a field
    /// of one that is records all the way.
    fn owned_record(&mut self, expr: &Expr) -> Option<Ty> {
        let ty = match expr {
            Expr::Var(name) => match self.local_at(name) {
                Some((_, local)) if !local.lent => local.ty.clone(),
                _ => return None,
            },
            Expr::Field(base, field) => {
                let base = self.owned_record(base)?;
                self.field_of(&base, field).ok()?
            }
            _ => return None,
        };
        match self.concrete(&ty) {
            Ty::Tuple(_) => Some(ty),
            Ty::Named(name, _) => self
                .type_info(&name)
                .is_some_and(|info| !info.class)
                .then_some(ty),
            _ => None,
        }
    }

    /// Which parameters of the global function `f` take what they are
    /// given (`own`); none for a local function or a function value.
    fn owns_of(&self, f: &str) -> Rc<[bool]> {
        match (self.local_at(f), self.globals.get(f)) {
            (None, Some(global)) => global.owns.clone(),
            _ => Rc::new([]),
        }
    }

    /// Fail if a call of `f` is lent one resource twice (or one and a
    /// resource inside it): through either, it could change or take
    /// what the other still uses.
    fn lent_once(&self, f: &str, args: &[&At<Expr>], params: &[Ty]) -> Checked<()> {
        let paths: Vec<Option<Path>> = args
            .iter()
            .zip(params)
            .map(|(arg, param)| if self.affine(param) { place_path(arg) } else { None })
            .collect();
        // Nor what holds a place lent to the match arm being checked: the
        // call could change the place under the arm.
        for path in paths.iter().flatten() {
            if let Some((lent, to)) = self
                .lent_places
                .iter()
                .find(|(lent, _)| path.0 == lent.0 && path.1.len() < lent.1.len() && overlaps(path, lent))
            {
                return Err(format!(
                    "{} is lent to {to}, so {} cannot be passed to {f} in it",
                    show_path(lent),
                    show_path(path)
                ));
            }
        }
        for (i, a) in paths.iter().enumerate() {
            let Some(a) = a else { continue };
            if let Some(b) = paths[i + 1..].iter().flatten().find(|b| overlaps(a, b)) {
                let shorter = if a.1.len() <= b.1.len() { a } else { b };
                return Err(format!(
                    "{} is passed to {f} twice: a resource is lent to one parameter at a time",
                    show_path(shorter)
                ));
            }
        }
        Ok(())
    }

    /// Argument `i` of a call of `f` goes to an own parameter: move it,
    /// now, so later arguments cannot use it, and fail if an earlier
    /// argument lends the same resource.
    fn give(&mut self, f: &str, i: usize, args: &[&At<Expr>], params: &[Ty]) -> Checked<()> {
        self.consume_to(Dest::Change, args[i], &params[i])?;
        // A list taken by `own` may change in the function: the caller's
        // name for it must be one that may change it too.
        if !self.affine(&params[i]) && collection(&self.resolve(&params[i])).is_some() {
            self.list_may_change(args[i])?;
        }
        let Expr::Var(name) = &args[i].node else {
            return Ok(());
        };
        let lent = (0..i).any(|j| self.affine(&params[j]) && root_var(args[j]) == Some(name));
        if lent {
            return Err(format!(
                "{name} is given away to {f} and passed to it again: a resource is in one place at a time"
            ));
        }
        Ok(())
    }

    /// Fail if a function of `program` taking or making an Iter calls
    /// itself, directly or through others: its code is compiled into its
    /// callers, so it cannot (not yet).
    fn iters_do_not_recurse(&mut self, program: &Block) -> Checked<()> {
        let defs: HashMap<Rc<str>, &FnDef> = program
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Fn(def) if mentions_iter(def) => def.name.clone().map(|name| (name, &**def)),
                _ => None,
            })
            .collect();
        let calls: HashMap<&Rc<str>, Vec<Rc<str>>> = defs
            .iter()
            .map(|(name, def)| (name, crate::ast::calls(&def.body)))
            .collect();
        let mut names: Vec<&Rc<str>> = defs.keys().collect();
        names.sort();
        for start in names {
            let mut seen = HashSet::new();
            let mut work: Vec<&Rc<str>> = vec![start];
            while let Some(name) = work.pop() {
                for callee in calls.get(name).into_iter().flatten() {
                    if callee == start {
                        self.pos = defs[start].pos;
                        return Err(format!(
                            "{start} takes or makes an Iter and calls itself{}, which its code cannot do (not yet): have it take a function to call for each item",
                            if name == start {
                                String::new()
                            } else {
                                format!(" (through {name})")
                            }
                        ));
                    }
                    if let Some((key, _)) = defs.get_key_value(callee)
                        && seen.insert(key)
                    {
                        work.push(key);
                    }
                }
            }
        }
        Ok(())
    }

    /// Check what the statement just checked did with values whose types
    /// were not known yet, now that they are; and note which generic
    /// functions it gave a resource for a type parameter.
    fn check_instances(&mut self) -> Checked<()> {
        for (ty, name, line, lender) in std::mem::take(&mut self.lent_moves) {
            if self.affine(&ty) {
                self.pos = line;
                return Err(lent_error(&name));
            }
            if let Some(lender) = lender
                && let Some(kind) = collection(&self.resolve(&ty))
            {
                self.pos = line;
                return Err(lent_list_error(&name, &name, lender, kind, &name));
            }
        }
        for (ty, pos, error) in std::mem::take(&mut self.unsure_uses) {
            if self.affine(&ty) {
                self.pos = pos;
                return Err(error);
            }
        }
        for (ty, name, line) in std::mem::take(&mut self.copies) {
            if self.affine(&ty) {
                self.pos = line;
                return Err(copied_resource(&name));
            }
        }
        for ty in std::mem::take(&mut self.class_args) {
            if self.affine(&ty) {
                let name = match &ty {
                    Ty::Named(name, _) => name.clone(),
                    _ => "it".into(),
                };
                return Err(format!(
                    "a class cannot hold a resource ({}): make {name} a resource to hold one",
                    self.display(&ty)
                ));
            }
        }
        for instance in std::mem::take(&mut self.instances) {
            if iter_in(&self.resolve_deep(&instance.ty)) {
                return Err(format!(
                    "generic functions cannot take an Iter ({}): an Iter is used where it is made",
                    self.display(&instance.ty)
                ));
            }
            if self.affine(&instance.ty) {
                self.given.push(instance);
            }
        }
        Ok(())
    }

    /// Work out which type parameters of the generic functions of `program`
    /// can stand for a resource, and fail if one that cannot was given one.
    ///
    /// Nothing in a function's signature says so, as nothing says whether
    /// it suspends: its code does. A type parameter can if the code is
    /// right with that type a resource: it moves each value once, say. So
    /// each function is checked again for each of its type parameters.
    fn check_given(&mut self, program: &Block) -> Checked<()> {
        let defs: Vec<(&Rc<str>, &FnDef)> = program
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Fn(def) => Some((def.name.as_ref()?, &**def)),
                _ => None,
            })
            .filter(|(name, _)| !self.globals[*name].scheme.params.is_empty())
            .collect();
        if !defs.is_empty() {
            // In a checker of its own, so nothing it notes is kept.
            let mut trial = Checker {
                host_lines: self.host_lines.clone(),
                host_async: self.host_async.clone(),
                private: self.private.clone(),
                optional: self.optional.clone(),
                faked: self.faked.clone(),
                in_prelude: self.in_prelude,
                subst: self.subst.clone(),
                can_be: self.can_be.clone(),
                effects: self.effects.clone(),
                globals: std::mem::take(&mut self.globals),
                types: std::mem::take(&mut self.types),
                traits: std::mem::take(&mut self.traits),
                impls: std::mem::take(&mut self.impls),
                owners: std::mem::take(&mut self.owners),
                ..Checker::default()
            };
            // Its functions' types are solved: each use gets nodes of its own.
            trial.effects.provisional.clear();
            for (name, def) in defs {
                let params = 0..trial.globals[name].scheme.params.len();
                let moves = params.map(|param| trial.moves(name, def, param)).collect();
                trial.globals.get_mut(name).expect("defined").moves = moves;
            }
            self.globals = trial.globals;
            self.types = trial.types;
            self.traits = trial.traits;
            self.impls = trial.impls;
            self.owners = trial.owners;
        }
        for given in &self.given {
            let refusal = match given.how {
                Use::Call => self.refusal(&(given.f.clone(), given.param)),
                how => Some(not_called(&given.f, how)),
            };
            if let Some(why) = refusal {
                self.pos = given.pos;
                let ty = self.display(&given.ty);
                let instead = match &*given.f {
                    "List.iter" | "List.rev" => ": loop over the list itself, which lends each",
                    _ => "",
                };
                return Err(format!(
                    "{} cannot take a resource ({ty}): {why}{instead}",
                    given.f
                ));
            }
        }
        Ok(())
    }

    /// Why the type parameter `given` cannot stand for a resource, if it
    /// cannot.
    fn refusal(&self, given: &TypeParam) -> Option<Rc<str>> {
        self.refusal_from(given, &mut BTreeSet::new())
    }

    /// [`Checker::refusal`], unless it is that of one in `seen`: functions
    /// can call each other. Adds what it asked to `seen`; that is all that
    /// the code reaches if there is no refusal.
    fn refusal_from(&self, given: &TypeParam, seen: &mut BTreeSet<TypeParam>) -> Option<Rc<str>> {
        if !seen.insert(given.clone()) {
            return None;
        }
        let (f, param) = given;
        if *param >= MAX_RESOURCE_PARAMS {
            return Some(format!("only its first {MAX_RESOURCE_PARAMS} type parameters can be one").into());
        }
        // A resource's drop that is not defined takes anything.
        match self.globals.get(f)?.moves.get(*param) {
            Some(Ok(asks)) => {
                let mut asks = asks.iter();
                let ask = asks.find(|ask| self.refusal_from(&ask.given, seen).is_some())?;
                Some(ask.why.clone())
            }
            Some(Err(why)) => Some(why.clone()),
            // Not checked: an impl's.
            None => Some(not_called(f, Use::Trait)),
        }
    }

    /// Check the code of the generic function `name` again, with its type
    /// parameter `param` a resource.
    fn moves(&mut self, name: &Rc<str>, def: &FnDef, param: usize) -> Moves {
        self.reset_statement();
        self.instances.clear();
        self.given.clear();
        self.class_args.clear();
        self.copies.clear();
        self.obligations.clear();
        self.resource_param = Some(param as u32);
        self.pos = def.pos;
        let ty = self.globals[name].scheme.ty.clone();
        let checked = self
            .set_generics(def)
            .and_then(|()| self.function(def, &ty))
            .and_then(|()| self.check_instances())
            .and_then(|()| self.impls_take_no_resource());
        if let Err(why) = checked {
            return Err(self.why_at(self.pos, &why));
        }
        let given = std::mem::take(&mut self.given);
        let ask = |given: Instance| match given.how {
            Use::Call => Ok(Ask {
                why: self.why_at(given.pos, &format!("it passes one to {}, which cannot", given.f)),
                given: (given.f, given.param),
            }),
            how => Err(self.why_at(
                given.pos,
                &format!(
                    "it passes one to {}, which cannot: {}",
                    given.f,
                    not_called(&given.f, how)
                ),
            )),
        };
        given.into_iter().map(ask).collect()
    }

    /// `why`, found at `pos`, as the reason a function cannot take a
    /// resource. The prelude's code is not the program's to look at.
    fn why_at(&self, pos: Pos, why: &str) -> Rc<str> {
        match self.in_prelude {
            true => "it would copy one, or keep one it is lent".into(),
            false => format!("on line {}, {why}", pos.line).into(),
        }
    }

    /// Fail if a trait is asked of a generic type that holds a resource
    /// through a type argument: its impl was checked as if none was one.
    fn impls_take_no_resource(&mut self) -> Checked<()> {
        for o in std::mem::take(&mut self.obligations) {
            self.impl_takes_no_resource(&o.ty, &o.trait_name)?;
        }
        Ok(())
    }

    fn impl_takes_no_resource(&self, ty: &Ty, trait_name: &str) -> Checked<()> {
        let ty = self.zonk(ty);
        let args: &[Ty] = match &ty {
            Ty::List(item) => std::slice::from_ref(item),
            Ty::Named(_, args) => args,
            _ => &[],
        };
        if Auto::named(trait_name).is_none() && args.iter().any(|arg| self.affine(arg)) {
            return Err(format!(
                "impl {trait_name} for {} cannot take a resource ({}) (not yet)",
                type_key(&ty).unwrap_or("it"),
                self.display(&ty)
            ));
        }
        Ok(())
    }

    /// Whether `ty`, in the function being checked, is or holds a resource,
    /// for the interpreter.
    fn owns(&mut self, ty: &Ty) -> Owns {
        let always = self.affine(ty);
        let mut params = Vec::new();
        params_in(&self.resolve_deep(ty), &mut params);
        let mut owns = Owns { always, params: 0 };
        for i in params {
            self.resource_param = Some(i);
            if self.affine(ty) {
                owns.params |= crate::ast::param_bit(i as usize);
            }
        }
        self.resource_param = None;
        owns
    }

    /// Check `branches` (an if's, a match's arms) one after another, each
    /// starting from what was moved before them; afterwards, anything that
    /// any branch that goes on moved counts as moved.
    fn branches<T>(
        &mut self,
        count: usize,
        mut branch: impl FnMut(&mut Self, usize) -> Checked<T>,
    ) -> Checked<Vec<T>> {
        let before = self.moved.clone();
        let named = self.snapshots.clone();
        let mut names: Option<Vec<Snapshot>> = None;
        let mut after: Option<Moved> = None;
        let mut all_diverge = count > 0;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            self.moved = before.clone();
            self.snapshots = named.clone();
            self.diverges = false;
            out.push(self.knowing(&Known::new(), |c| branch(c, i))?);
            if self.diverges {
                continue;
            }
            all_diverge = false;
            let moved = std::mem::take(&mut self.moved);
            match &mut after {
                None => after = Some(moved),
                Some(after) => add_moves(after, moved),
            }
            let these = std::mem::take(&mut self.snapshots);
            match &mut names {
                None => names = Some(these),
                Some(names) => add_names(names, these),
            }
        }
        self.moved = after.unwrap_or(before);
        self.snapshots = names.unwrap_or(named);
        self.diverges = all_diverge;
        Ok(out)
    }

    /// Check a loop's body: it must not move what was defined outside it,
    /// which it would move again the next time round.
    /// `head` runs each time round too, but a break or continue in it is
    /// the loop's around this one. `body`, given what `head` gives, notes
    /// where the loop can end ([`Self::loop_can_end`]).
    fn loop_body<T>(
        &mut self,
        head: impl FnOnce(&mut Self) -> Checked<T>,
        body: impl FnOnce(&mut Self, T) -> Checked<()>,
    ) -> Checked<()> {
        let before = self.moved.clone();
        let names = self.snapshots.clone();
        let handed_on = self.handed_on.len();
        let head = head(self)?;
        // A continue goes round again from where it is, and a break
        // leaves from there: noted there.
        self.loops_moved.push(LoopMoves {
            outside: self.scopes.len(),
            before,
            at_breaks: Moved::new(),
            ends: false,
            changed: HashSet::new(),
        });
        let result = body(self, head);
        let LoopMoves {
            outside,
            before,
            at_breaks,
            ends,
            changed,
        } = self.loops_moved.pop().expect("pushed");
        result?;
        // A body that always leaves does not go round again.
        if !self.diverges {
            self.not_moved_again(outside, &before)?;
            self.not_changed_again(outside, &before, &changed)?;
        }
        // The next time round uses what this one handed on.
        for (_, _, uses) in self.handed_on[handed_on..].iter().filter(|(d, ..)| *d < outside) {
            uses.share.set(Share::Yes);
        }
        // What follows runs from where the loop ended. After one that does
        // not end, only code that did not run it (what comes after a closure
        // holding it, say): what was moved before it still is.
        self.moved = if ends { at_breaks } else { before };
        // The body may not run at all.
        add_names(&mut self.snapshots, names);
        self.diverges = !ends;
        Ok(())
    }

    /// The loop being checked can end here, by a `break` or as its head is
    /// done: what is moved now is moved after it.
    fn loop_can_end(&mut self) {
        let moved = self.moved.clone();
        if let Some(this) = self.loops_moved.last_mut() {
            this.ends = true;
            let outside = this.outside;
            add_moves(
                &mut this.at_breaks,
                moved.into_iter().filter(|((depth, _), _)| *depth < outside),
            );
        }
    }

    /// Fail if something defined outside a loop (scopes below `outside`)
    /// was moved since `before`, the loop's start: the next time round
    /// would move it again.
    fn not_moved_again(&mut self, outside: usize, before: &Moved) -> Checked<()> {
        let again: Vec<(Rc<str>, Move)> = self
            .moved
            .iter()
            .filter(|(key, new)| {
                key.0 < outside
                    && before
                        .get(*key)
                        .is_none_or(|old| !old.gone && (new.gone || old.unsure.is_none()))
                    && (new.gone || new.unsure.is_some())
            })
            .map(|((_, name), new)| (name.clone(), new.clone()))
            .collect();
        for (
            name,
            Move {
                pos, unsure, gone, ..
            },
        ) in again
        {
            let error = format!(
                "{name} is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after"
            );
            if let Some(ty) = unsure.filter(|_| !gone) {
                self.unsure_uses.push((ty, pos, error));
                continue;
            }
            self.pos = pos;
            if self
                .local_at(&name)
                .is_some_and(|(_, local)| matches!(self.resolve(&local.ty), Ty::Iter(..)))
            {
                return Err(format!(
                    "{name} is an Iter, used once, so a loop cannot use it: make it inside the loop"
                ));
            }
            return Err(error);
        }
        Ok(())
    }

    /// Fail if a list handed on since `before`, the loop's start, is one
    /// the loop changes (it is in `changed`): the next time round, what
    /// has the list would not follow.
    fn not_changed_again(
        &mut self,
        outside: usize,
        before: &Moved,
        changed: &HashSet<(usize, Rc<str>)>,
    ) -> Checked<()> {
        let again = self.moved.iter().find(|(key, new)| {
            key.0 < outside
                && new.kept
                && changed.contains(*key)
                && !before.get(*key).is_some_and(|old| old.kept)
        });
        if let Some(((_, name), Move { pos, .. })) = again {
            let copy = self.kind_at(name).copy(name);
            let error = format!(
                "the {} in {name} is given away here, and what has it would not change with it as the loop goes on changing {name}: give a copy: {copy}",
                self.kind_at(name).noun(),
            );
            self.pos = *pos;
            return Err(error);
        }
        Ok(())
    }

    /// A function's type from its signature: unknowns where it leaves
    /// types out.
    /// A function's type parameters: a method's receiver can name some
    /// (`List<T>`) or be one instance of its type (`List<Int>`).
    /// And the traits each must have.
    fn generics_of(&self, def: &FnDef) -> (Rc<[Rc<str>]>, Bounds) {
        let known = |name: &Rc<str>| match &def.receiver {
            Some(TypeExpr::Named(_, args)) => {
                args.iter()
                    .any(|a| matches!(a, TypeExpr::Named(n, _) if n == name))
                    && (BUILT_IN_TYPES.contains(&&**name) || self.types.contains_key(name))
            }
            _ => false,
        };
        let kept: Vec<usize> = (0..def.generics.len())
            .filter(|&i| !known(&def.generics[i]))
            .collect();
        let generics: Vec<Rc<str>> = kept.iter().map(|&i| def.generics[i].clone()).collect();
        let mut bounds: Vec<Vec<Rc<str>>> = kept
            .iter()
            .map(|&i| def.bounds.get(i).cloned().unwrap_or_default())
            .collect();
        let written = def
            .receiver
            .iter()
            .chain(def.params.iter().filter_map(|p| p.ty.as_ref()))
            .chain(def.ret.iter());
        for te in written {
            self.implied_bounds(te, &generics, &mut bounds);
        }
        (
            generics.into(),
            bounds.into_iter().map(|b| b.into_iter().collect()).collect(),
        )
    }

    /// Make `def`'s type parameters the ones in force, checking that the
    /// traits they need are defined.
    fn set_generics(&mut self, def: &FnDef) -> Checked<()> {
        let (generics, bounds) = self.generics_of(def);
        for (name, bounds) in generics.iter().zip(bounds.iter()) {
            for bound in bounds.iter() {
                if !self.is_trait(bound) {
                    return Err(if self.type_info(bound).is_some() {
                        format!("{bound} is a type, not a trait: {name} must be a trait's, like {name}: Show")
                    } else {
                        format!("unknown trait {bound}")
                    });
                }
            }
        }
        self.generics = generics;
        self.bounds = bounds;
        Ok(())
    }

    fn clear_generics(&mut self) {
        self.generics = Rc::new([]);
        self.bounds = Rc::new([]);
    }

    /// The type of a closure or local function: fresh effect nodes.
    fn signature(&mut self, def: &FnDef) -> Checked<Ty> {
        self.signature_as(def, Sig::Local)
    }

    /// The type of `def`, with effects as `sig` says.
    fn signature_as(&mut self, def: &FnDef, sig: Sig) -> Checked<Ty> {
        let saved = self.fn_effs.clone();
        let iter_fn = mentions_iter(def);
        match (&sig, iter_fn, &def.name) {
            (Sig::Local, true, Some(name)) => {
                return Err(format!(
                    "{name} is defined inside a block, so it cannot take or make an Iter (not yet): define it at the top level"
                ));
            }
            (Sig::Trait, true, _) => {
                return Err("a trait's method cannot take or make an Iter (not yet)".into());
            }
            _ => {}
        }
        if !matches!(sig, Sig::Top(_)) && crate::ast::writes_stream(def).is_some() {
            return Err(match sig {
                Sig::Trait => {
                    "a trait's default method cannot yield to a Stream (not yet): call a function that does"
                }
                _ => {
                    "only a function defined at the top level can yield to a Stream (not yet): call one here"
                }
            }
            .into());
        }
        self.fn_effs = match &sig {
            Sig::Top(name) => FnEffs::Params(name.clone(), Vec::new()),
            Sig::Local => FnEffs::Fresh,
            Sig::Trait => FnEffs::Count(0),
        };
        let params = self.signature_params(def);
        let (labelled, counted) = match std::mem::replace(&mut self.fn_effs, FnEffs::Fresh) {
            FnEffs::Params(_, nodes) => (nodes, 0),
            FnEffs::Count(n) => (Vec::new(), n),
            _ => (Vec::new(), 0),
        };
        if matches!(sig, Sig::Trait) {
            self.fn_effs = FnEffs::Suspends;
        }
        let ret = params.and_then(|params| self.signature_ret(def).map(|ret| (params, ret)));
        self.fn_effs = saved;
        let (params, ret) = ret?;
        let own = match sig {
            // It may call any function it is passed: which impl's method
            // runs is known only when it runs.
            Sig::Trait => Eff::Params((0..counted).collect::<Vec<_>>().into()),
            Sig::Local => Eff::Node(self.effects.fresh()),
            Sig::Top(name) => {
                let own = self.effects.fresh();
                self.effects.provisional.insert(
                    name,
                    effects::Provisional {
                        params: labelled,
                        own,
                    },
                );
                Eff::Node(own)
            }
        };
        // The Iter it makes runs its code as the Iter is used: it suspends
        // if that code does.
        let ret = match ret {
            Ty::Iter(item, _) => Ty::Iter(item, own.clone()),
            ret => ret,
        };
        Ok(Ty::func_eff(params, ret, own))
    }

    fn signature_params(&mut self, def: &FnDef) -> Checked<Vec<Ty>> {
        let mut params = Vec::new();
        for (i, param) in def.params.iter().enumerate() {
            params.push(match (&param.ty, &def.receiver) {
                (None, Some(receiver)) if i == 0 && &*param.name == "self" => self.type_expr(receiver)?,
                (Some(te), _) => self.type_expr(te)?,
                (None, Some(_)) if i == 0 => {
                    let name = def.name.as_deref().unwrap_or("fn");
                    return Err(format!(
                        "{name}: give the parameter {} a type, or name it self to make {name} a method",
                        param.name
                    ));
                }
                (None, _) if def.name.is_some() => {
                    return Err(format!(
                        "{}: give the parameter {} a type, like {}: Int",
                        def.name.as_deref().unwrap_or("fn"),
                        param.name,
                        param.name
                    ));
                }
                (None, _) => self.fresh(),
            });
        }
        // A static function's type is checked here, as a method's is as
        // the type of self.
        if def.is_static()
            && let Some(receiver) = &def.receiver
        {
            self.type_expr(receiver)?;
        }
        Ok(params)
    }

    fn signature_ret(&mut self, def: &FnDef) -> Checked<Ty> {
        let ret = match &def.ret {
            Some(te) => self.type_expr(te)?,
            None if def.name.is_some() && !self.generics_of(def).0.is_empty() => {
                return Err("generic functions need a result type: fn f<T>(x: T) -> T".into());
            }
            None => self.fresh(),
        };
        Ok(ret)
    }

    fn block(&mut self, block: &Block) -> Checked<Ty> {
        self.scopes.push(HashMap::new());
        let ty = self.knowing(&Known::new(), |c| c.block_in_scope(block));
        self.pop_scope(ty.is_ok());
        ty
    }

    /// [`Self::block`], where a `wanted` goes, as [`Self::expr_for`].
    fn block_for(&mut self, block: &Block, wanted: Option<&Ty>) -> Checked<Ty> {
        self.wanted = wanted.cloned();
        self.block(block)
    }

    fn block_in_scope(&mut self, block: &Block) -> Checked<Ty> {
        let outer = std::mem::replace(&mut self.available_at_start, self.available.clone());
        let ty = self.statements(block);
        self.available_at_start = outer;
        ty
    }

    fn statements(&mut self, block: &Block) -> Checked<Ty> {
        let wanted = self.wanted.take();
        self.hoist(block)?;
        let mut ty = Ty::Nil;
        let mut ended: Option<u32> = None;
        for (i, stmt) in block.stmts.iter().enumerate() {
            self.pos = stmt.pos;
            if let Some(line) = ended
                && !matches!(
                    stmt.kind,
                    StmtKind::Fn(_) | StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_)
                )
            {
                return Err(format!(
                    "this never runs: the code on line {line} leaves the block first"
                ));
            }
            self.diverges = false;
            let last = i + 1 == block.stmts.len();
            if last && matches!(stmt.kind, StmtKind::Expr(_)) {
                self.wanted = wanted.clone();
            }
            ty = self.stmt(&stmt.kind)?;
            if self.diverges {
                ended = Some(stmt.pos.line);
            }
            if let StmtKind::Expr(expr) = &stmt.kind {
                match last {
                    // The block's value moves out of it. A list is handed on
                    // only where it gets a name (the code taking the block's
                    // value hands on the lists in its tails): the value may
                    // only be read, as in (if c { xs } else { ys }).len().
                    // One in a name of this block is handed on here: the
                    // name ends with the block.
                    true => self.consume_to(Dest::Through, expr, &ty)?,
                    false => self.not_dropped(expr, &ty)?,
                }
            }
        }
        Ok(ty)
    }

    /// Fail if the value of `expr`, a statement whose value nothing
    /// takes, is not `Nil`: a result dropped by mistake (an error from a
    /// save, say). `let _ = f()` drops one on purpose.
    fn not_dropped(&mut self, expr: &Expr, ty: &Ty) -> Checked<()> {
        let ty = self
            .can_be(ty)
            .and_then(CanBe::default)
            .unwrap_or_else(|| self.resolve_deep(ty));
        if holds_nothing(&ty) {
            return Ok(());
        }
        match ty {
            Ty::Var(_) => Ok(()),
            ty => Err(format!(
                "the {} {} gives is not used: use it, or drop it on purpose with let _ = ...",
                self.display(&ty),
                describe(expr)
            )),
        }
    }

    /// Nothing takes the value of `body` (a loop's, or an if's without an
    /// else): fail if its last line gives one, which would be dropped.
    fn block_value_unused(&mut self, body: &Block, ty: &Ty) -> Checked<()> {
        if let Some(Stmt {
            kind: StmtKind::Expr(expr),
            ..
        }) = body.stmts.last()
        {
            self.pos = expr.pos;
            self.not_dropped(expr, ty)?;
        }
        Ok(())
    }

    /// Fail if `name`, being given `value` of type `ty`, could change
    /// (`changes`: a var, or a class's var field) a list (or Bytes) that
    /// never changes where it is: the program writes a copy, which shows
    /// that a change of one is no change of the other.
    fn not_shared(&mut self, name: &str, value: &At<Expr>, ty: &Ty, changes: bool) -> Checked<()> {
        // A list of resources moves: the old name cannot be used again.
        if !changes || self.affine(ty) {
            return Ok(());
        }
        let Some(kind) = collection(&self.resolve(ty)) else {
            return Ok(());
        };
        for place in tails(value) {
            if self.list_frozen(place)?.is_none() {
                continue;
            }
            let Some(path) = place_path(place) else {
                continue;
            };
            let shown = show_path(&path);
            let arg = copy_arg(&path);
            return Err(format!(
                "{name} could change the {} it is given, but {shown} never changes: give it a copy: {}",
                kind.noun(),
                kind.copy(&arg)
            ));
        }
        Ok(())
    }

    /// The lent list a function value `expr` gives uses, if it uses one
    /// (see [`FnCtx::uses_lent`]).
    fn fn_lent(&self, expr: &At<Expr>) -> Option<Rc<str>> {
        let one = |expr: &At<Expr>| match &expr.node {
            Expr::Fn(def) => self.lent_fns.get(&(&**def as *const FnDef)).cloned(),
            Expr::Var(name) => self.local_at(name).and_then(|(_, l)| l.uses_lent.clone()),
            _ => None,
        };
        one(expr).or_else(|| tails(expr).into_iter().find_map(one))
    }

    /// A function's body gives `ty`, its result: its last line hands on
    /// the lists in it.
    fn result_given(&mut self, body: &Block, ty: &Ty) -> Checked<()> {
        if let Some(Stmt {
            pos,
            kind: StmtKind::Expr(expr),
            ..
        }) = body.stmts.last()
            && !self.affine(ty)
        {
            self.pos = *pos;
            self.hand_on(Dest::Keep, expr, ty)?;
        }
        Ok(())
    }

    /// Who lends the items of the list at `list` that are lists too, if
    /// they may change after a name for one is taken: each is one of the
    /// list's places that can change, or the list is lent. A list made
    /// just now, or one that never changes, gives its items away.
    fn item_lender(&mut self, list: &Expr) -> Checked<Option<Lender>> {
        let Some((root, fields)) = place_path(list) else {
            return Ok(None);
        };
        if fields.iter().all(|f| &**f == "[]")
            && let Some((_, local)) = self.local_at(&root)
            && local.lends_list.is_some()
        {
            return Ok(Some(Lender::Loop));
        }
        Ok(match self.list_frozen(list)? {
            Some(_) => None,
            None => Some(Lender::Loop),
        })
    }

    /// The kind of collection `ty` is, if one that does not hold
    /// resources.
    fn list_like(&self, expr: &Expr, ty: &Ty) -> Option<Collection> {
        let ty = match self.resolve(ty) {
            // A variable's type may be known when the slot's is not yet.
            Ty::Var(_) => match expr {
                Expr::Var(name) => self.resolve(&self.local_at(name)?.1.ty),
                _ => return None,
            },
            ty => ty,
        };
        collection(&ty).filter(|_| !self.affine(&ty))
    }

    /// Whether a value of type `ty` can have a list in it that another
    /// value has too: a list itself (or Bytes, a Map, a Set), or one in a
    /// tuple, a record or an enum's case. Not one in a class's object,
    /// which every name for the object reaches there. A type not known
    /// yet, or a type parameter, can.
    pub fn has_lists(&self, ty: &Ty) -> bool {
        self.finds(ty, &mut Vec::new(), &|c, ty| match ty {
            Ty::Param(_) => true,
            Ty::Var(v) => c.can_be[*v as usize] == CanBe::Anything,
            ty => collection(ty).is_some(),
        })
    }

    /// Whether a value of type `ty` can hold one of type `other`, however
    /// deep, but not in a list.
    pub fn holds(&self, ty: &Ty, other: &Ty) -> bool {
        self.finds(ty, &mut Vec::new(), &|_, ty| ty == other)
    }

    /// Whether `test` holds for `ty` or a type a value of it can hold, but
    /// for those in a list, a class's object or one of the types in `seen`.
    fn finds(&self, ty: &Ty, seen: &mut Vec<Ty>, test: &dyn Fn(&Self, &Ty) -> bool) -> bool {
        let ty = self.resolve_deep(ty);
        if test(self, &ty) {
            return true;
        }
        if collection(&ty).is_some() || seen.contains(&ty) {
            return false;
        }
        // Types of ever more parts, each in the next, may never end.
        if seen.len() > MAX_HELD {
            return true;
        }
        let parts = self.parts_of(&ty);
        seen.push(ty);
        parts.iter().any(|part| self.finds(part, seen, test))
    }

    /// The types of what a value of the record or enum `name` holds; none
    /// for a class.
    fn parts_of(&self, ty: &Ty) -> Vec<Ty> {
        let (name, args) = match ty {
            Ty::Tuple(parts) => return parts.to_vec(),
            Ty::Named(name, args) => (name, args),
            _ => return Vec::new(),
        };
        let Some(info) = self.type_info(name) else {
            return Vec::new();
        };
        match &info.body {
            Body::Enum(cases) => cases
                .iter()
                .flat_map(|(_, holds)| holds.types())
                .map(|ty| replace_params(ty, args))
                .collect(),
            Body::Record(fields) if !info.class => {
                fields.iter().map(|(_, ty)| replace_params(ty, args)).collect()
            }
            Body::Record(_) | Body::Refined(_) => Vec::new(),
        }
    }

    /// Whether a value of type `ty` can hold, however deep, one that holds
    /// another of its own type, like a tree's node. The lists in such a
    /// value do not know that something else has them too: that would take
    /// a walk through all of it.
    fn nests(&self, ty: &Ty, around: &mut Vec<Ty>, seen: &mut Vec<Ty>) -> bool {
        let ty = self.resolve_deep(ty);
        if collection(&ty).is_some() {
            return false;
        }
        if around.contains(&ty) {
            return true;
        }
        if seen.contains(&ty) {
            return false;
        }
        if seen.len() > MAX_HELD {
            return true;
        }
        seen.push(ty.clone());
        let parts = self.parts_of(&ty);
        around.push(ty);
        let nests = parts.iter().any(|part| self.nests(part, around, seen));
        around.pop();
        nests
    }

    /// What a name of type `part` that a pattern gives a part of a `ty` has
    /// of the lists in it, if the pattern takes the value.
    fn has_part(&self, ty: &Ty, part: &Ty) -> Has {
        let part = self.resolve(part);
        // A type parameter can stand for a type that holds a `ty`, whose
        // lists then do not know either. If the part is of that type, and
        // `ty` has no other parameter, it is no list then.
        let may_nest = |_: &Self, ty: &Ty| matches!(ty, Ty::Param(_)) && *ty != part;
        match self.nests(ty, &mut Vec::new(), &mut Vec::new()) || self.finds(ty, &mut Vec::new(), &may_nest) {
            true => Has::Some,
            false => Has::Out,
        }
    }

    /// The value `expr` gives, of type `ty`, gets a second name: a
    /// variable, a field, an item, an own parameter, a result. A list in
    /// it goes on from there:
    ///
    /// - to something that can change it (a `var`, an own parameter, a
    ///   class's var field, an item of a list) only from a `var` or an own
    ///   parameter, which is done with it until it is assigned again.
    ///   From any other place, the program writes a copy, or `take`, so
    ///   that nobody takes a change of one for a change of the other;
    /// - to anything else always. If the first name goes on being used,
    ///   the two share the items, and the first to change copies them.
    fn hand_on(&mut self, dest: Dest, expr: &At<Expr>, ty: &Ty) -> Checked<()> {
        if self.in_map_at || !self.has_lists(ty) {
            return Ok(());
        }
        let kind = self.list_like(expr, ty);
        for tail in tails(expr) {
            match (&tail.node, place_path(tail)) {
                (_, Some(path)) => self.hand_on_place(dest, tail, &path, kind, ty)?,
                // Of a value made just now, which may hold what others do.
                (Expr::Try(inner), None) => {
                    if dest == Dest::Change
                        && let Some(kind) = kind
                        && let Some(path) = tails(inner)
                            .into_iter()
                            .filter_map(|tail| place_path(tail))
                            .find(|path| self.has_all(path).is_none())
                    {
                        let shown = show_path(&path);
                        return Err(format!(
                            "the {} in {shown} stays in it: keep a copy: {}",
                            kind.noun(),
                            kind.copy(&format!("{}?", copy_arg(&path)))
                        ));
                    }
                    tail.shares(match self.nested_tries.contains(&(&tail.node as *const Expr)) {
                        true => Share::Yes,
                        false => Share::IfHeld,
                    });
                }
                _ => {
                    if let Some(kind) = kind.filter(|_| dest == Dest::Change)
                        && let Some((field, _)) = self.object_field(tail)
                    {
                        return Err(format!(
                            "the {} in .{field} stays in its object: keep a copy: {}",
                            kind.noun(),
                            kind.copy("...")
                        ));
                    }
                    tail.shares(Share::Yes);
                }
            }
        }
        Ok(())
    }

    /// What the local variable at `path` has of the lists in it, and its
    /// scope's depth, if it can hand them on: it is one of the function
    /// being checked, that no function in it uses.
    fn has_all(&self, path: &Path) -> Option<(usize, Has)> {
        let (depth, local) = self.local_at(&path.0).filter(|_| path.1.is_empty())?;
        let own = self.fns.last().is_none_or(|f| depth >= f.base);
        (own && local.captured.is_none() && local.has != Has::Some).then_some((depth, local.has))
    }

    /// The value at the place `at` gets a second name: see
    /// [`Self::hand_on`]. It is a `kind`, or holds lists some other way.
    fn hand_on_place(
        &mut self,
        dest: Dest,
        at: &At<Expr>,
        path: &Path,
        kind: Option<Collection>,
        ty: &Ty,
    ) -> Checked<()> {
        let (root, fields) = path;
        // Those of a block around are handed on by what takes its value.
        if dest == Dest::Through && !self.scopes.last().is_some_and(|s| s.contains_key(root)) {
            return Ok(());
        }
        let frozen = match kind {
            Some(_) => self.list_frozen(at)?.is_some(),
            None => false,
        };
        if let Some(kind) = kind.filter(|_| dest == Dest::Change) {
            let shown = show_path(path);
            let arg = copy_arg(path);
            let items_only = fields.iter().all(|f| &**f == "[]");
            let copy = kind.copy(&arg);
            match self.local_at(root) {
                Some((_, local)) if items_only && local.lends_list.is_some() => {
                    let lender = local.lends_list.expect("checked");
                    return Err(lent_list_error(&shown, root, lender, kind, &arg));
                }
                Some((depth, local)) if fields.is_empty() && (local.kind == Kind::Var || local.own) => {
                    if let Some(line) = local.captured {
                        return Err(format!(
                            "{root} is used by the function on line {line}, which could still change it, so the {} cannot move out of {root}: keep a copy: {copy}",
                            kind.noun(),
                        ));
                    }
                    self.moved.insert((depth, root.clone()), Move::at(self.pos));
                    return Ok(());
                }
                _ if frozen => {}
                None if fields.is_empty() => {
                    return Err(format!(
                        "{shown} is a global var, so what it holds stays in it: keep a copy: {copy}"
                    ));
                }
                _ if items_only => {
                    return Err(format!(
                        "{shown} is an item of a list that can change, so it stays there: keep a copy: {copy}"
                    ));
                }
                _ => {
                    return Err(format!(
                        "{shown} is a var field, so what it holds stays in it: keep a copy: {copy}, or take it, leaving none there: take({shown})"
                    ));
                }
            }
        }
        if let Some((depth, has)) = self.has_all(path) {
            let uses = at.shares(match has {
                Has::Out => Share::IfHeld,
                _ => Share::No,
            });
            self.handed_on.push((depth, root.clone(), uses));
            if dest == Dest::Keep && kind.is_some() && !frozen {
                let pos = self.pos;
                let so_far = self
                    .moved
                    .entry((depth, root.clone()))
                    .or_insert_with(|| Move::none(pos));
                so_far.kept = true;
                so_far.pos = pos;
            }
            return Ok(());
        }
        // A let of what never changes is only one more name for it. What a
        // lent list holds may: the function's caller can change it. (What
        // it is may not be known: then it may be a list that does.)
        let stays = match kind {
            Some(_) => {
                let lent = self
                    .local_at(root)
                    .is_some_and(|(_, local)| local.lends_list.is_some());
                frozen && !(lent && fields.iter().all(|f| &**f == "[]"))
            }
            None => !matches!(self.resolve(ty), Ty::Var(_) | Ty::Param(_)),
        };
        match dest == Dest::Let && stays {
            true => self.lends_part(path),
            false => {
                at.shares(Share::Yes);
            }
        }
        Ok(())
    }

    /// Something names the value at `path`, or a part of it, and so may have
    /// lists of the variable there that do not know: whatever that is
    /// handed on to later shares them.
    fn lends_part(&mut self, path: &Path) {
        if let Some(local) = self.scopes.iter_mut().rev().find_map(|s| s.get_mut(&*path.0)) {
            local.has = Has::Some;
        }
    }

    /// What a `let` name given `value`, of type `ty`, has of the lists in
    /// it, as [`Self::hand_on`] left them.
    fn has_of(&mut self, value: &At<Expr>, ty: &Ty) -> Has {
        if self.affine(ty) {
            return Has::All;
        }
        let named_again = tails(value).into_iter().any(|tail| {
            place_path(tail).is_some_and(|path| self.has_all(&path).is_none()) && tail.share() != Share::Yes
        });
        match named_again {
            true => Has::Some,
            false => Has::All,
        }
    }

    /// The list at `list` changes: fail if something it was handed on to
    /// is meant to follow, and note the names that are out of date now.
    fn names_differ(&mut self, list: &Expr) -> Checked<()> {
        let Some((root, fields)) = place_path(list) else {
            return Ok(());
        };
        if fields.iter().all(|f| &**f == "[]")
            && let Some((depth, _)) = self.local_at(&root)
            && let Some(Move { pos, kept: true, .. }) = self.moved.get(&(depth, root.clone()))
        {
            let kind = self.kind_at(&root);
            return Err(format!(
                "the {} in {root} was given away on line {}, and what has it would not change with it: to go on changing {root}, give a copy there: {}",
                kind.noun(),
                pos.line,
                kind.copy(&root)
            ));
        }
        let old = self.snapshots.iter().filter(|s| {
            let (of, at) = &s.place;
            *of == root && fields.starts_with(at) && fields[at.len()..].iter().all(|f| &**f == "[]")
        });
        for Snapshot { name, place, pos } in old.cloned().collect::<Vec<_>>() {
            let shown = show_path(&place);
            let why = format!(
                "{shown} changed on line {} after {} was named for it on line {}, so {} has the old one: use {shown} for the new one",
                self.pos.line, name.1, pos.line, name.1,
            );
            let now = self.pos;
            let so_far = self.moved.entry(name).or_insert_with(|| Move::none(now));
            so_far.stale.get_or_insert(why.into());
        }
        Ok(())
    }

    /// The place at `path` gets another value, or is left empty: names for
    /// what it held are not out of date when that changes, and what that
    /// was given to is done with it.
    fn new_in_place(&mut self, path: &Path) {
        let (root, fields) = path;
        // Which item of a list it is in is not known.
        if !fields.iter().any(|f| &**f == "[]") {
            self.snapshots
                .retain(|s| s.place.0 != *root || !s.place.1.starts_with(fields));
        }
        if fields.is_empty()
            && let Some((depth, _)) = self.local_at(root)
            && let Some(so_far) = self.moved.get_mut(&(depth, root.clone()))
        {
            so_far.kept = false;
        }
    }

    /// The places that can change among those that may give `value`, a
    /// list, and that are still there after it.
    fn changing_places(&mut self, value: &At<Expr>) -> Checked<Vec<Path>> {
        let mut places = Vec::new();
        for tail in tails(value) {
            if let Some(path) = place_path(tail)
                && (self.local_at(&path.0).is_some() || self.globals.contains_key(&*path.0))
                && self.list_frozen(tail)?.is_none()
            {
                places.push(path);
            }
        }
        Ok(places)
    }

    /// Check a statement, for its type as the last one in a block.
    fn stmt(&mut self, stmt: &StmtKind) -> Checked<Ty> {
        match stmt {
            StmtKind::Expr(expr) => self.expr(expr),
            StmtKind::Contract(contract) => self.contract(contract).map(|()| Ty::Nil),
            StmtKind::Let(name, te, value, mutable) => {
                let ty = match te {
                    Some(te) => {
                        let ty = self.type_expr(te)?;
                        self.expect(value, &ty, &format!("{name}"))?;
                        ty
                    }
                    None => self.expr(value)?,
                };
                // A function using a lent list may have a let name, which
                // it cannot be kept through either.
                let uses_lent = match mutable.0 {
                    false => self.fn_lent(value),
                    true => None,
                };
                if uses_lent.is_none() {
                    let dest = if mutable.0 { Dest::Change } else { Dest::Let };
                    self.consume_to(dest, value, &ty)?;
                }
                if matches!(self.resolve(&ty), Ty::Iter(..)) {
                    if mutable.0 {
                        return Err(format!(
                            "{name} is an Iter, used once, so it cannot be a var: let {name} = ..."
                        ));
                    }
                    if self.scopes.is_empty() {
                        return Err(format!(
                            "{name} would be a global Iter, but an Iter is used where it is made: use it in the same statement"
                        ));
                    }
                }
                // `old(x)`: no name in the source is like it.
                if name.contains('(') {
                    self.only_looks(value)?;
                    self.note_looks(value);
                    self.stays_old(name, &ty)?;
                }
                self.not_shared(name, value, &ty, mutable.0)?;
                let has = self.has_of(value, &ty);
                // A let name for a list in a place that can change: but
                // `old(x)` is meant to have the old one.
                let of = match !mutable.0 && !name.contains('(') && self.list_like(value, &ty).is_some() {
                    true => self.changing_places(value)?,
                    false => Vec::new(),
                };
                self.define(name, ty, if mutable.0 { Kind::Var } else { Kind::Let })?;
                if let Some(local) = self.scopes.last_mut().and_then(|s| s.get_mut(name)) {
                    local.has = has;
                    for place in of {
                        self.snapshots.push(Snapshot {
                            name: (self.scopes.len() - 1, name.clone()),
                            place,
                            pos: self.pos,
                        });
                    }
                }
                if uses_lent.is_some()
                    && let Some(local) = self.scopes.last_mut().and_then(|s| s.get_mut(name))
                {
                    local.uses_lent = uses_lent;
                }
                Ok(Ty::Nil)
            }
            StmtKind::Unpack(pattern, value) => {
                let (ty, lends) = self.unpacked(value)?;
                self.always_fits(pattern)?;
                self.names_of(pattern, &ty, lends)?;
                Ok(Ty::Nil)
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                let (ty, lends) = self.unpacked(value)?;
                // It leaves, so what it moves does not count after it.
                let moved = self.moved.clone();
                let names = self.snapshots.clone();
                self.diverges = false;
                self.block(otherwise)?;
                if !self.diverges && !ends_in_todo(otherwise) {
                    self.pos = pattern.pos;
                    return Err(
                        "the else of this let goes on, with no value for its names: end it with return, break or continue".into(),
                    );
                }
                self.diverges = false;
                self.moved = moved;
                self.snapshots = names;
                self.pos = pattern.pos;
                self.names_of(pattern, &ty, lends)?;
                self.may_not_fit(pattern, &ty, NO_ELSE)?;
                Ok(Ty::Nil)
            }
            // Defined before the program's statements; checked by `top`.
            // (A test is only at the top level.)
            StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) | StmtKind::Test(..) => Ok(Ty::Nil),
            StmtKind::Fn(def) => {
                let name = def.name.as_ref().expect("named");
                let top = self.scopes.is_empty();
                let ty = match self.scopes.iter().rev().find_map(|s| s.get(name)) {
                    Some(local) => local.ty.clone(),
                    None => self.globals[name].scheme.ty.clone(),
                };
                self.note_fn(def, &ty);
                let result = if top {
                    self.set_generics(def).and_then(|()| self.function(def, &ty))
                } else {
                    let start = self.available_at_start.clone();
                    let here = std::mem::replace(&mut self.available, start);
                    let result = self.function(def, &ty);
                    self.available = here;
                    result
                };
                if top {
                    self.clear_generics();
                }
                result?;
                if let Some(lent) = self.last_fn_lent.take()
                    && let Some(local) = self.scopes.iter_mut().rev().find_map(|s| s.get_mut(name))
                {
                    local.uses_lent = Some(lent);
                }
                Ok(Ty::Nil)
            }
            StmtKind::Assign(target, op, value) => {
                match target {
                    Target::Var(name) if &**name == "_" => return Err(UNNAMED.into()),
                    Target::Var(name) => {
                        match self.kind_of(name) {
                            Some(Kind::Var) => {}
                            Some(Kind::Let) => {
                                return Err(format!(
                                    "{name} cannot change: define it with var {name} = ... to make it a variable"
                                ));
                            }
                            Some(Kind::Fn) => {
                                return Err(format!("{name} is a function: redefine it with fn"));
                            }
                            None => {
                                return Err(format!("{name} is not defined: var {name} = ... defines it"));
                            }
                        }
                        // Assigning a variable that was moved fills it again,
                        // also with what it moved into: f = step(f).
                        let slot = match op {
                            None => self.local_at(name).map(|(depth, _)| (depth, name.clone())),
                            Some(_) => None,
                        };
                        if let Some(slot) = &slot {
                            self.moved.remove(slot);
                        }
                        let ty = self.var(name)?;
                        self.note_change(name);
                        self.not_lent_place(Some((name.clone(), Vec::new())), "changed")?;
                        self.note_target(value, &ty);
                        self.assign(&ty, *op, value, name)?;
                        if op.is_none() {
                            self.not_shared(name, value, &ty, true)?;
                        }
                        // x op= v only reads v: a list in it does not move.
                        if op.is_none() || self.list_like(value, &ty).is_none() {
                            self.consume_to(Dest::Change, value, &ty)?;
                        }
                        if let Some(slot) = &slot {
                            self.moved.remove(slot);
                        }
                        if op.is_none() {
                            self.new_in_place(&(name.clone(), Vec::new()));
                        }
                    }
                    Target::Index(list, index) => {
                        let list_ty = self.expr(list)?;
                        if let Some((key, item)) = map_types(&self.resolve(&list_ty)) {
                            self.expect(index, &key, "the key")?;
                            self.consume(index, &key)?;
                            self.assign(&item, *op, value, "the value")?;
                            self.list_may_change(list)?;
                            self.not_lost(list, &list_ty)?;
                            self.not_walked(list)?;
                            if self.affine(&item) {
                                return Err(format!(
                                    "a class cannot hold a resource ({}), so a Map cannot either",
                                    self.display(&item)
                                ));
                            }
                            self.item_assigned(*op, value, &item)?;
                            self.use_global("Map.insert");
                            if op.is_some() {
                                self.use_global("Map.at");
                            }
                            return Ok(Ty::Nil);
                        }
                        let item = match self.resolve(&list_ty) {
                            Ty::List(item) => (*item).clone(),
                            Ty::Bytes => Ty::Sized(Width::U8),
                            Ty::Str => return Err("strings cannot change: build a new one".into()),
                            Ty::Var(_) => return Err("cannot tell what this is a list of: add a type".into()),
                            ty => return Err(format!("cannot assign into a {}", self.display(&ty))),
                        };
                        self.expect(index, &Ty::Int, "the index")?;
                        self.assign(&item, *op, value, "the element")?;
                        self.list_may_change(list)?;
                        self.not_lost(list, &list_ty)?;
                        self.not_walked(list)?;
                        if self.affine(&item) {
                            if !is_place(list) {
                                return Err(
                                    "the resources in this list would end with it: put the list in a variable first".into(),
                                );
                            }
                            self.not_global_list(list)?;
                            let path = place_path(list).map(|(root, mut fields)| {
                                fields.push("[]".into());
                                (root, fields)
                            });
                            self.not_lent_place(path, "changed")?;
                        }
                        self.item_assigned(*op, value, &item)?;
                        self.not_into_itself(list)?;
                    }
                    Target::Field(base, field) => {
                        let (base_ty, field_ty) = self.changeable_field(base, field)?;
                        // A method's own object is checked when it returns.
                        if let Some(class) = self.ruled(&base_ty)
                            && !self.checked_at_end(base)
                        {
                            if is_self(base) {
                                return Err(self.unchecked_change(&class, base, field));
                            }
                            self.keeps_rules(&class, &base_ty);
                        }
                        // A function cannot tell whether code that called it
                        // is looking at what this replaces.
                        if !self.fns.is_empty()
                            && self.affine(&field_ty)
                            && let Some(root) = self.global_resource(base)
                        {
                            return Err(format!(
                                "{root} is a global, which the session keeps: a function cannot swap the resources in it"
                            ));
                        }
                        let path = place_path(base).map(|(root, mut fields)| {
                            fields.push(field.clone());
                            (root, fields)
                        });
                        self.not_lent_place(path.clone(), "changed")?;
                        self.assign(&field_ty, *op, value, &format!("the field {field}"))?;
                        if op.is_none() {
                            self.not_shared(field, value, &field_ty, true)?;
                        }
                        // x op= v only reads v: a list in it does not move.
                        if op.is_none() || self.list_like(value, &field_ty).is_none() {
                            self.consume_to(Dest::Change, value, &field_ty)?;
                        }
                        if let Some(path) = path.filter(|_| op.is_none()) {
                            self.new_in_place(&path);
                        }
                        self.not_into_itself(base)?;
                    }
                }
                Ok(Ty::Nil)
            }
            StmtKind::Return(value) => {
                let Some(ret) = self.fns.last().map(|f| f.ret.clone()) else {
                    return Err("return outside a function".into());
                };
                if self.fns.last().is_some_and(|f| f.yields.is_some()) {
                    if value.is_some() {
                        if self.fns.last().is_some_and(|f| f.writes) {
                            return Err(
                                "this function yields to its Stream, so return takes no value: return ends the Stream, and Err(e)? ends it with an error"
                                    .into(),
                            );
                        }
                        return Err(
                            "this function yields its items, so return takes no value: return ends the Iter"
                                .into(),
                        );
                    }
                    self.diverges = true;
                    return Ok(self.fresh());
                }
                if matches!(self.resolve(&ret), Ty::Iter(..)) {
                    return Err(
                        "this function hands on the Iter on its last line, so it cannot return early (not yet)".into(),
                    );
                }
                match value {
                    Some(value) => {
                        if let Some(f) = self.fns.last_mut() {
                            f.returns = true;
                        }
                        self.expect(value, &ret, "the returned value")?;
                        self.consume(value, &ret)?;
                    }
                    None => self.want(&Ty::Nil, &ret, "the returned value")?,
                }
                self.leaves();
                self.diverges = true;
                // Nothing after it runs: it fits any type.
                Ok(self.fresh())
            }
            StmtKind::Yield(value) => {
                let Some(item) = self.fns.last().and_then(|f| f.yields.clone()) else {
                    return Err(match self.fns.last() {
                        Some(f) if matches!(self.resolve(&f.ret), Ty::Iter(..)) => {
                            "a closure cannot make an Iter yet: use a named function".into()
                        }
                        _ => "yield is for a function whose result is an Iter or a Stream, like fn evens() -> Iter<Int>"
                            .into(),
                    });
                };
                self.expect(value, &item, "the item yielded")?;
                self.consume(value, &item)?;
                Ok(Ty::Nil)
            }
            StmtKind::Break | StmtKind::Continue => {
                let loops = self.fns.last().map_or(self.top_loops, |f| f.loops);
                if loops == 0 {
                    return Err(format!(
                        "{} outside a loop",
                        if matches!(stmt, StmtKind::Break) {
                            "break"
                        } else {
                            "continue"
                        }
                    ));
                }
                // What was moved here is moved when the loop goes round
                // again (continue), or after it (break); the code after
                // this branch runs only if it was not taken.
                if let StmtKind::Continue = stmt {
                    if let Some(LoopMoves { outside, before, .. }) = self.loops_moved.last() {
                        let (outside, before) = (*outside, before.clone());
                        self.not_moved_again(outside, &before)?;
                    }
                } else {
                    self.loop_can_end();
                }
                self.diverges = true;
                Ok(self.fresh())
            }
        }
    }

    /// `value`, of type `ty`, goes into an item of a list, or under a key
    /// of a Map.
    fn item_assigned(&mut self, op: Option<BinOp>, value: &At<Expr>, ty: &Ty) -> Checked<()> {
        // x op= v only reads v: a list in it does not move.
        if op.is_none() || self.list_like(value, ty).is_none() {
            self.consume_to(Dest::Change, value, ty)?;
        }
        Ok(())
    }

    fn assign(&mut self, ty: &Ty, op: Option<BinOp>, value: &At<Expr>, what: &str) -> Checked<()> {
        match op {
            None => self.expect(value, ty, what),
            Some(op) => {
                let of = self.base(ty);
                let value_ty = self.expr_for(value, Some(&of))?;
                let value_ty = self.base(&value_ty);
                let result = self.arithmetic(op, &of, &value_ty)?;
                self.want(&result, ty, what)
            }
        }
    }

    /// Check a function's body against its type `ty`, where the interfaces
    /// it requires are there: each of which it has to need.
    fn function(&mut self, def: &FnDef, ty: &Ty) -> Checked<()> {
        let mut known: Known = def.requires.iter().map(|r| (r.node.clone(), true)).collect();
        // A fake's functions are the interface's own.
        if let Some(name) = &def.name
            && self.faked.contains(name)
            && let Some((interface, _)) = name.split_once('.')
        {
            known.insert((interface.into(), true));
        }
        let relied_on = std::mem::take(&mut self.relied_on);
        // What it replaces, it does once it is called.
        let names = self.snapshots.clone();
        let result = self.knowing(&known, |c| c.function_body(def, ty));
        self.snapshots = names;
        let relied_on = std::mem::replace(&mut self.relied_on, relied_on);
        result?;
        if let Some(needless) = def.requires.iter().find(|r| !relied_on.contains(&r.node)) {
            self.pos = needless.pos;
            return Err(format!(
                "{} requires available {interface}, but nothing in it needs that: leave requires available {interface} out",
                def.name.as_deref().unwrap_or("this function"),
                interface = needless.node
            ));
        }
        self.relied_on.extend(relied_on);
        Ok(())
    }

    fn function_body(&mut self, def: &FnDef, ty: &Ty) -> Checked<()> {
        let Ty::Fn(params, ret, eff) = self.resolve(ty) else {
            return Err(format!(
                "{} is not a function here",
                def.name.as_deref().unwrap_or("this")
            ));
        };
        let line = self.pos;
        let name = def.name.as_deref().unwrap_or("this function");
        if mentions_iter(def)
            && let Some(ty) = params.iter().find(|ty| self.affine(ty))
        {
            return Err(format!(
                "{name} takes or makes an Iter, so it cannot take a resource ({}) (not yet): pass it what it needs from the resource",
                self.display(ty)
            ));
        }
        for ty in params.iter().chain([&*ret]) {
            let ty = self.resolve_deep(ty);
            if iter_inside(&ty) {
                return Err(format!(
                    "an Iter cannot be kept in a {}: a function takes or makes an Iter itself",
                    self.display(&ty)
                ));
            }
        }
        let own = self.eff_node(
            &eff,
            &format!("{name} is a trait's method, and a trait's methods cannot suspend (not yet)"),
        )?;
        // A function whose result is an Iter makes one: its body runs
        // as the Iter is used, and yields its items (or, if it does not
        // yield, its value is the Iter it hands on).
        let yields = match self.resolve(&ret) {
            Ty::Iter(item, _) if crate::ast::yields(&def.body) => Some((*item).clone()),
            Ty::Named(stream, args) if &*stream == STREAM && crate::ast::yields(&def.body) => {
                self.keeps_params(name, def, &params)?;
                Some(args[0].clone())
            }
            _ => None,
        };
        // One that writes a Stream runs as the Stream is read, and may
        // suspend then: calling it does not.
        let writes = match (self.resolve(&ret), &yields) {
            (Ty::Named(_, args), Some(_)) => Some(args[1].clone()),
            _ => None,
        };
        let (ret, own) = match &writes {
            Some(error) => (Rc::new(Ty::result(Ty::Nil, error.clone())), self.effects.fresh()),
            None => (ret, own),
        };
        let mut scope = HashMap::new();
        for (param, ty) in def.params.iter().zip(params.iter()) {
            self.not_shadowing(&param.name, true)?;
            if scope.contains_key(&param.name) {
                return Err(format!("{name} has two parameters named {}", param.name));
            }
            let mut local = Local::new(ty.clone(), Kind::Let, !param.own, line);
            local.own = param.own;
            local.changes = param.changes;
            if !param.own {
                local.lends_list = Some(Lender::Caller);
                local.has = Has::Some;
            }
            scope.insert(param.name.clone(), local);
        }
        self.fns.push(FnCtx {
            name: name.into(),
            ret: (*ret).clone(),
            own,
            loops: 0,
            base: self.scopes.len(),
            yields: yields.clone(),
            writes: writes.is_some(),
            uses_lent: None,
            returns: false,
            left: Moved::new(),
        });
        // An `await` around a function does not reach into its body.
        let under = std::mem::take(&mut self.under);
        self.scopes.push(scope);
        let making = def.receiver.as_ref().and_then(|receiver| match receiver {
            TypeExpr::Named(of, _) if self.types.get(of)?.source == def.source => Some(of.clone()),
            _ => None,
        });
        let making = std::mem::replace(&mut self.making, making);
        let diverges = std::mem::take(&mut self.diverges);
        // Its body may run after the loops around it end (the run time
        // checks a call while they walk).
        let walked = std::mem::take(&mut self.walked);
        self.in_map_at = self.in_prelude && name == "Map.at";
        self.wanted = Some((*ret).clone());
        let body = self
            .block_in_scope(&def.body)
            .and_then(|ty| self.result_given(&def.body, &ty).map(|()| ty));
        self.in_map_at = false;
        self.walked = walked;
        let endless = std::mem::replace(&mut self.diverges, diverges);
        self.pop_scope(body.is_ok());
        let ctx = self.fns.pop();
        let making = std::mem::replace(&mut self.making, making);
        let returns = ctx.as_ref().is_some_and(|f| f.returns);
        self.last_fn_lent = ctx.and_then(|f| f.uses_lent);
        self.under = under;
        let body = body?;
        if yields.is_some() {
            if !self.unify(&body, &Ty::Nil) {
                self.pos = def.body.stmts.last().map_or(line, |s| s.pos);
                return Err(format!(
                    "{name} yields its items, so its last line has no value, but it is {}",
                    self.display(&body)
                ));
            }
            return Ok(());
        }
        // An Iter handed on: its items are this one's, and if its code
        // suspends, so does this one's (not the other way round: the Iter
        // it is given need not suspend).
        if let (Ty::Iter(inner, inner_eff), Ty::Iter(item, Eff::Node(own))) =
            (self.resolve(&body), self.resolve(&ret))
            && self.unify(&inner, &item)
        {
            let why = Why {
                pos: def.body.stmts.last().map_or(line, |s| s.pos),
                what: "the Iter it hands on".into(),
            };
            match inner_eff {
                Eff::Node(n) => self.effects.edge(n, own, why),
                Eff::Suspends => self.effects.flag(own, why)?,
                Eff::Params(ps) if ps.is_empty() => {}
                Eff::Params(_) => self.effects.flag(own, why)?,
            }
            return Ok(());
        }
        let made = std::mem::replace(&mut self.making, making);
        let gives = self.gives(name, &def.body, &body, &ret, endless && !returns);
        self.making = made;
        gives
    }

    /// Fail unless `found`, what the code `body` of the function `name` gives
    /// at its end, is the `ret` that the function should. If it never gives
    /// one (`endless`), and nothing says what that would be, it is Nil.
    fn gives(&mut self, name: &str, body: &Block, found: &Ty, ret: &Ty, endless: bool) -> Checked<()> {
        if endless && matches!(self.resolve(ret), Ty::Var(_)) {
            self.unify(ret, &Ty::Nil);
        }
        if self.fits(found, ret) {
            return Ok(());
        }
        self.pos = body.stmts.last().map_or(self.pos, |s| s.pos);
        Err(format!(
            "{name} should return {}, but its last line is {}",
            self.display(ret),
            self.display(found)
        ))
    }

    /// The function being checked can end here, before its last line.
    fn leaves(&mut self) {
        if let Some(f) = self.fns.last_mut() {
            add_moves(&mut f.left, self.moved.clone());
        }
    }

    /// A function's own code, which the check of its `ensures` comes after.
    fn body(&mut self, block: &Block) -> Checked<Ty> {
        let Some((name, ret)) = self.fns.last().map(|f| (f.name.clone(), f.ret.clone())) else {
            return Err("only a function has an ensures".into());
        };
        if matches!(self.resolve(&ret), Ty::Iter(..)) {
            return Err(format!(
                "{name} cannot have ensures: it makes an Iter, whose items come after it returns"
            ));
        }
        let diverges = std::mem::take(&mut self.diverges);
        self.wanted = Some(ret.clone());
        let outside = self.scopes.len();
        self.scopes.push(HashMap::new());
        let found = self
            .block_in_scope(block)
            .and_then(|ty| self.result_given(block, &ty).map(|()| ty));
        self.pop_scope(found.is_ok());
        let found = found?;
        if let Some(f) = self.fns.last_mut() {
            let left = std::mem::take(&mut f.left);
            add_moves(
                &mut self.moved,
                left.into_iter().filter(|((depth, _), _)| *depth < outside),
            );
        }
        let endless = std::mem::replace(&mut self.diverges, diverges);
        let returns = self.fns.last().is_some_and(|f| f.returns);
        self.gives(&name, block, &found, &ret, endless && !returns)?;
        Ok(ret)
    }

    /// Check a function's `requires` or `ensures`.
    fn contract(&mut self, contract: &Contract) -> Checked<()> {
        self.expect(&contract.condition, &Ty::Bool, "a contract's condition")?;
        self.only_looks(&contract.condition)?;
        self.note_looks(&contract.condition);
        for (_, value) in &contract.shown {
            self.expr(value)?;
        }
        Ok(())
    }

    /// Fail if a contract in `program` is not pure, or one from before is not
    /// any more, now that `program` is defined.
    fn contracts_are_pure(&mut self, program: &Block) -> Checked<()> {
        let changed = self.defs.changed_by(program);
        self.defs.add(program);
        let mut looks: Vec<(String, &At<Expr>)> = Vec::new();
        looks_in(program, &mut looks);
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Impl(def) => def.methods.iter().for_each(|m| looks_in(&m.body, &mut looks)),
                StmtKind::Trait(def) => def.methods.iter().for_each(|m| looks_in(&m.def.body, &mut looks)),
                _ => {}
            }
        }
        let new = looks.len();
        if changed {
            self.defs.all().for_each(|def| looks_in(&def.body, &mut looks));
        }
        let mut pass = Pass::new(self);
        for (i, (of, expr)) in looks.iter().enumerate() {
            // One that failed to check has no names noted.
            let Some(names) = self.recorded.looks.get(&(&raw const expr.node)) else {
                continue;
            };
            if let Err(why) = pass.must_be_pure(names, expr) {
                // The code of one from before is not this input's.
                let pos = if i < new { why.pos } else { self.pos };
                let message = format!("a contract only looks at values, but {of} {why}");
                self.pos = pos;
                return Err(message);
            }
        }
        Ok(())
    }

    /// Whether the `const` or `comptime assert` being checked is, so that
    /// `embed_bytes` and `embed_text` can be called.
    pub fn in_const(&self) -> bool {
        self.in_const
    }

    /// Fail unless each `const` and `comptime assert` in `program` can be
    /// worked out as it is built ([`crate::comptime`]): it is pure, reads
    /// no global but other constants (none but those are set by then), and
    /// a const holds data that can go into the program as it is.
    fn consts_are_built(&mut self, program: &Block) -> Checked<()> {
        if !program.stmts.iter().any(|s| s.comptime) {
            return Ok(());
        }
        // What the program's own lets and vars define: none is set yet.
        let mut set_later: BTreeMap<&Rc<str>, usize> = BTreeMap::new();
        for (i, stmt) in program.stmts.iter().enumerate() {
            if !stmt.comptime && matches!(stmt.kind, StmtKind::Let(..) | StmtKind::Unpack(..)) {
                set_later.extend(defined_names(&stmt.kind).into_iter().map(|n| (n, i)));
            }
        }
        let mut pass = Pass::new(self);
        let mut found: Option<(Pos, String)> = None;
        for (i, stmt) in program.stmts.iter().enumerate().filter(|(_, s)| s.comptime) {
            let (what, expr) = match &stmt.kind {
                StmtKind::Let(name, _, value, _) => (format!("const {}", own_name(name)), value),
                StmtKind::Expr(call) => ("comptime assert".to_string(), call),
                _ => continue,
            };
            if let Err(why) = pass.must_be_pure(&[], expr) {
                found = Some((
                    why.pos,
                    format!(
                        "{what} is worked out as the program is built, so it only works with values, but {why}"
                    ),
                ));
                break;
            }
            // The globals it reads, and those that what it calls reads.
            let mut seen: BTreeSet<Rc<str>> = BTreeSet::new();
            let mut next: Vec<(Rc<str>, Option<Rc<str>>)> = self
                .set_from
                .get(&i)
                .into_iter()
                .flatten()
                .map(|name| (name.clone(), None))
                .collect();
            while let Some((name, through)) = next.pop() {
                if !seen.insert(name.clone()) || self.consts.contains(&name) {
                    continue;
                }
                let global = self.globals.get(&name);
                if set_later.contains_key(&name) || global.is_some_and(|g| g.kind == Kind::Var) {
                    let by = match &through {
                        Some(f) => format!(", through {}", own_name(f)),
                        None => String::new(),
                    };
                    found = Some((
                        stmt.pos,
                        format!(
                            "{what} reads {}{by}, which is set as the program starts, after the build: make it a const too, or work it out inside the {}",
                            own_name(&name),
                            if matches!(stmt.kind, StmtKind::Let(..)) {
                                "const"
                            } else {
                                "assert"
                            }
                        ),
                    ));
                    break;
                }
                let uses = global.into_iter().flat_map(|g| &g.uses);
                let through = through.clone().or_else(|| Some(name.clone()));
                next.extend(uses.map(|u| (u.clone(), through.clone())));
            }
            if found.is_some() {
                break;
            }
            if let StmtKind::Let(name, ..) = &stmt.kind {
                let scheme = &self.globals[name].scheme;
                let why = match scheme.params.is_empty() {
                    true => self.not_data(&scheme.ty.clone(), &mut Vec::new()),
                    false => Some(format!(
                        "a type it does not say ({}): give it one, as in const {}: List<Int> = []",
                        self.display(&scheme.ty),
                        own_name(name)
                    )),
                };
                if let Some(why) = why {
                    found = Some((
                        stmt.pos,
                        format!("{what} goes into the program as a value, so it holds only data, not {why}"),
                    ));
                    break;
                }
            }
        }
        match found {
            Some((pos, message)) => {
                self.pos = pos;
                Err(message)
            }
            None => Ok(()),
        }
    }

    /// Fail for each top-level `let` in `program` whose value is fixed
    /// before the program runs ([`is_fixed`]): data like that is a `const`.
    fn data_is_const(&mut self, program: &Block) -> Checked<()> {
        if self.data_lets || self.in_prelude {
            return Ok(());
        }
        // The lets that could be consts, with the consts they read: one that
        // reads such a let could be one too.
        let lets: Vec<&Stmt> = program
            .stmts
            .iter()
            .filter(|s| !s.comptime && matches!(&s.kind, StmtKind::Let(name, _, _, crate::ast::Mutable(false)) if &**name != "_"))
            // A fake holds no consts: its lets stand in for the interface's.
            .filter(|s| !self.fake_lines.iter().any(|lines| lines.contains(&s.pos.line)))
            .collect();
        let mut fixed = self.consts.clone();
        let mut found: Vec<&Stmt> = Vec::new();
        loop {
            let before = found.len();
            for stmt in &lets {
                let StmtKind::Let(name, _, value, _) = &stmt.kind else {
                    continue;
                };
                if fixed.contains(name) || !is_fixed(&value.node, &fixed) {
                    continue;
                }
                let Some(global) = self.globals.get(name) else {
                    continue;
                };
                if !global.scheme.params.is_empty()
                    || self.not_data(&global.scheme.ty, &mut Vec::new()).is_some()
                {
                    continue;
                }
                fixed.insert(name.clone());
                found.push(stmt);
            }
            if found.len() == before {
                break;
            }
        }
        found.sort_by_key(|s| s.pos);
        let errors: Vec<(Pos, String)> = found
            .iter()
            .map(|stmt| {
                let StmtKind::Let(name, ..) = &stmt.kind else {
                    unreachable!()
                };
                let name = own_name(name);
                (
                    stmt.pos,
                    format!(
                        "{name} is data fixed before the program runs, so it is a const: const {name} = ..."
                    ),
                )
            })
            .collect();
        let Some((pos, first)) = errors.first().cloned() else {
            return Ok(());
        };
        match &mut self.collected {
            Some(collected) => {
                collected.extend(errors);
                Err(String::new())
            }
            None => {
                self.pos = pos;
                Err(first)
            }
        }
    }

    /// What in a value of `ty` is not data that a const can hold, if
    /// anything: a function, an Iter, a range, a class's object (a Map's and
    /// a Set's too) or a resource.
    fn not_data(&self, ty: &Ty, seen: &mut Vec<Rc<str>>) -> Option<String> {
        let (name, args) = match self.resolve(ty) {
            Ty::Nil | Ty::Bool | Ty::Int | Ty::Sized(_) | Ty::Float | Ty::Char | Ty::Str | Ty::Bytes => {
                return None;
            }
            Ty::List(item) => return self.not_data(&item, seen),
            Ty::Tuple(parts) => return parts.iter().find_map(|p| self.not_data(p, seen)),
            Ty::Range => return Some("a range: make it a list, (0..n).iter().to_list()".into()),
            Ty::Iter(..) => return Some("an Iter: make it a list with .to_list()".into()),
            Ty::Writer => return Some("a stream's writer".into()),
            Ty::Fn(..) => return Some("a function".into()),
            ty @ (Ty::Var(_) | Ty::Param(_)) => {
                return Some(format!("a type it does not say ({})", self.display(&ty)));
            }
            Ty::Named(name, args) => (name, args),
        };
        if let Some(why) = args.iter().find_map(|a| self.not_data(a, seen)) {
            return Some(why);
        }
        if seen.contains(&name) {
            return None;
        }
        let info = self.types.get(&name)?;
        if info.resource {
            return Some(format!("a resource ({name})"));
        }
        // Its fields can change, and a const cannot: a Map or a Set is
        // made as the program runs, from a const's list.
        if info.class {
            return Some(format!(
                "an object of the class {name}, which can change: make the const a list, and the {name} from it as the program runs"
            ));
        }
        seen.push(name);
        match &info.body {
            Body::Enum(cases) => cases.iter().find_map(|(_, holds)| {
                holds
                    .types()
                    .find_map(|ty| self.not_data(&replace_params(ty, &args), seen))
            }),
            Body::Record(fields) => fields
                .iter()
                .find_map(|(_, ty)| self.not_data(&replace_params(ty, &args), seen)),
            Body::Refined(_) => None,
        }
    }

    /// Note which methods in `program` can change an object that has
    /// `invariant`s, which they check when they return.
    fn note_keepers(&self, program: &Block) -> Result<(), (Pos, String)> {
        let mut methods: Vec<&Rc<FnDef>> = Vec::new();
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Fn(def) => methods.push(def),
                StmtKind::Impl(def) => methods.extend(&def.methods),
                _ => {}
            }
        }
        for stmt in &program.stmts {
            if let StmtKind::Type(def) = &stmt.kind {
                self.rules_stay_true(&def.name)?;
            }
        }
        let mut pass = Pass::new(self);
        for def in methods {
            let Some(name) = &def.name else { continue };
            let of_ruled = name
                .split_once('.')
                .and_then(|(ty, _)| self.types.get(ty))
                .is_some_and(|info| info.class && info.rules.is_some());
            if !of_ruled || def.is_static() || !pass.changes_self(name) {
                continue;
            }
            // One that takes a resource for good leaves none to check.
            if let Ty::Fn(params, ..) = &self.globals[name].scheme.ty
                && def.params[0].own
                && self.affine(&params[0])
            {
                continue;
            }
            let later = match &self.globals[name].scheme.ty {
                Ty::Fn(_, ret, _) => match &**ret {
                    Ty::Iter(..) => Some("makes an Iter"),
                    Ty::Named(ty, _) if &**ty == STREAM && crate::ast::yields(&def.body) => {
                        Some("writes a Stream")
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(later) = later {
                return Err((
                    def.pos,
                    format!(
                        "{name} {later}, so it returns before its changes, and the invariant could not be checked after them: change the object in a method that gives a list"
                    ),
                ));
            }
            def.keeps.set(true);
        }
        Ok(())
    }

    /// Fail if a rule of the type `name` reads an object in it: that can
    /// change without its rules being checked.
    fn rules_stay_true(&self, name: &Rc<str>) -> Result<(), (Pos, String)> {
        let info = &self.types[name];
        let (Some(def), Body::Record(fields)) = (&info.rules, &info.body) else {
            return Ok(());
        };
        let can_change =
            |ty: &Ty| self.object_in(ty, &mut Vec::new(), &|info| info.class && !info.vars.is_empty());
        let changing: Vec<(&Rc<str>, Rc<str>)> = fields
            .iter()
            .filter_map(|(field, ty)| Some((field, can_change(ty)?)))
            .collect();
        for rule in rules::rules(def) {
            let mut read = None;
            // The whole of self is all of its fields, but for where it is
            // only what one field is of.
            let mut whole = 0;
            crate::ast::walk_expr(&rule.condition, true, &mut |node, _| match node {
                Node::Expr(Expr::Field(base, field)) if is_self(base) => {
                    whole -= 1;
                    read = read.or_else(|| changing.iter().find(|(f, _)| *f == field));
                }
                Node::Expr(expr) if is_self(expr) => whole += 1,
                _ => {}
            });
            if whole > 0 {
                read = read.or(changing.first());
            }
            if let Some((field, class)) = read {
                return Err((
                    rule.condition.pos,
                    format!(
                        "{} cannot be kept: {field} holds an object ({class}) that can change with nothing to check this",
                        rule.title
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Fail unless the function `def`, which writes a Stream, keeps what it
    /// is passed (its parameters' types are `params`): it runs as the
    /// Stream is read, after the call that made it.
    fn keeps_params(&self, name: &str, def: &FnDef, params: &[Ty]) -> Checked<()> {
        for (param, ty) in def.params.iter().zip(params) {
            let ty = self.resolve(ty);
            if matches!(ty, Ty::Iter(..)) {
                return Err(format!(
                    "{name} writes its Stream after the call that made it, and an Iter ends with that call: take a List instead of the Iter {}",
                    param.name
                ));
            }
            let lent =
                self.affine(&ty) || collection(&ty).is_some() || matches!(ty, Ty::Param(_) | Ty::Fn(..));
            if lent && !param.own {
                return Err(format!(
                    "{name} writes its Stream after the call that made it, so it must keep what it is passed: write own {}",
                    param.name
                ));
            }
        }
        Ok(())
    }

    /// Note the names that `expr`, part of a contract, can use.
    fn note_looks(&mut self, expr: &At<Expr>) {
        let names = self.scopes.iter().flatten();
        let names = names
            .map(|(name, local)| (name.clone(), local.ty.clone()))
            .collect();
        self.recording.looks.insert(&raw const expr.node, names);
    }

    /// Fail if `expr`, part of a contract, does more than look: it leaves the
    /// function, or waits. ([`Checker::contracts_are_pure`] looks at what it
    /// calls.)
    fn only_looks(&mut self, expr: &At<Expr>) -> Checked<()> {
        let mut does = None;
        crate::ast::walk_expr(expr, false, &mut |node, _| {
            let what = match node {
                Node::Stmt(StmtKind::Return(_)) => "return",
                Node::Expr(Expr::Try(_)) => "leave the function with ?",
                Node::Expr(Expr::Await(_)) => "wait",
                _ => return,
            };
            does.get_or_insert(what);
        });
        match does {
            None => Ok(()),
            Some(what) => {
                self.pos = expr.pos;
                Err(format!("a contract only looks at values: it cannot {what}"))
            }
        }
    }

    /// Fail if `ty`, the type of an `old(...)`, holds an object: that is the
    /// same one when the function returns, with the changes made to it.
    fn stays_old(&self, name: &str, ty: &Ty) -> Checked<()> {
        let ty = self.resolve_deep(ty);
        match self.object_in(&ty, &mut Vec::new(), &|info| info.class) {
            None => Ok(()),
            Some(class) => Err(format!(
                "{name} would be the same {class} as at the end, with its changes: take the old value of what matters in it, like old(x.count)"
            )),
        }
    }

    /// A type of which `is` is true that values of `ty` are, or hold.
    fn object_in(&self, ty: &Ty, seen: &mut Vec<Ty>, is: &impl Fn(&TypeInfo) -> bool) -> Option<Rc<str>> {
        let Ty::Named(name, args) = ty else {
            return match ty {
                Ty::List(item) => self.object_in(item, seen, is),
                Ty::Tuple(parts) => parts.iter().find_map(|part| self.object_in(part, seen, is)),
                _ => None,
            };
        };
        if seen.contains(ty) {
            return None;
        }
        seen.push(ty.clone());
        let info = self.type_info(name)?;
        if is(&info) {
            return Some(name.clone());
        }
        let args = args.iter().find_map(|arg| self.object_in(arg, seen, is));
        args.or_else(|| {
            let mut parts = info.body.types();
            parts.find_map(|part| self.object_in(part, seen, is))
        })
    }

    // Expressions.

    /// Check `expr` against the type it should have. A function literal
    /// gets its parameter types from it: `xs.iter().map(fn(x) { x * 2 })`.
    fn expect(&mut self, expr: &At<Expr>, expected: &Ty, what: &str) -> Checked<()> {
        if let Expr::Fn(def) = &expr.node
            && (def.builtin.is_none() || matches!(self.resolve(expected), Ty::Fn(..)))
        {
            let outer = std::mem::replace(&mut self.pos, expr.pos);
            let ty = self.signature(def)?;
            self.want(&ty, expected, what)?;
            self.note_expr(expr, &ty);
            self.note_fn(def, &ty);
            self.function(def, &ty)?;
            self.pos = outer;
            return Ok(());
        }
        let ty = self.expr_for(expr, Some(expected))?;
        let outer = std::mem::replace(&mut self.pos, expr.pos);
        self.want(&ty, expected, what)?;
        self.pos = outer;
        Ok(())
    }

    /// [`Self::expect`], for a part of a value that has unknowns in its
    /// type, where what is wanted of the value may say more.
    fn expect_part(&mut self, expr: &At<Expr>, part: &Part, what: &str) -> Checked<()> {
        if matches!(expr.node, Expr::Fn(_)) || !self.resolve_deep(&part.ty).has_vars() {
            return self.expect(expr, &part.ty, what);
        }
        let wanted = match self.resolve(&part.wanted) {
            Ty::Var(_) => &part.ty,
            _ => &part.wanted,
        };
        let ty = self.expr_for(expr, Some(wanted))?;
        let outer = std::mem::replace(&mut self.pos, expr.pos);
        self.want(&ty, &part.ty, what)?;
        self.pos = outer;
        Ok(())
    }

    /// The type of `expr`, where a `wanted` goes, if that is known: only a
    /// case written `.Red` needs it. The caller checks that it is one.
    fn expr_for(&mut self, expr: &At<Expr>, wanted: Option<&Ty>) -> Checked<Ty> {
        self.wanted = wanted.cloned();
        self.expr(expr)
    }

    /// The type of `expr`. An error in it is where the innermost
    /// expression being checked is: the place stays there.
    pub fn expr(&mut self, expr: &At<Expr>) -> Checked<Ty> {
        let outer = std::mem::replace(&mut self.pos, expr.pos);
        let ty = self.expr_here(expr)?;
        // A name lent a part of a value (by a match on it, say) can still
        // be there as the value is taken from its place: its lists have to
        // know. (A list itself changes for the name too, wherever it is.)
        if takes_out(expr)
            && self.list_like(expr, &ty).is_none()
            && !matches!(self.resolve(&ty), Ty::Var(_) | Ty::Param(_))
            && self.has_lists(&ty)
        {
            expr.shares(Share::Yes);
        }
        self.pos = outer;
        Ok(ty)
    }

    fn expr_here(&mut self, expr: &Expr) -> Checked<Ty> {
        let ty = self.expr_type(expr)?;
        self.iter_where_made(expr, &ty)?;
        self.note_expr(expr, &ty);
        if self.too_big(&ty) {
            return Err(format!(
                "this expression's type is too big (more than {MAX_TYPE_SIZE} parts)"
            ));
        }
        Ok(ty)
    }

    /// The type of what a `for` loop walks, `iter`; with `for await`, an
    /// [`Expr::Await`] around it, which covers both the code making it and
    /// the loop asking an Iter for items.
    fn loop_head(&mut self, iter: &At<Expr>) -> Checked<Ty> {
        let Expr::Await(inner) = &iter.node else {
            let ty = self.expr(iter)?;
            self.pulls(&ty)?;
            return Ok(ty);
        };
        self.under.push(self.awaits.len());
        self.awaits.push(self.pos);
        let ty = self.expr(inner).and_then(|ty| self.pulls(&ty).map(|()| ty));
        self.under.pop();
        let ty = ty?;
        self.note_expr(iter, &ty);
        Ok(ty)
    }

    /// A loop over `iter`, a Stream of type `ty`: it takes the Stream, which
    /// ends with it, and is the loop `stream` ([`over_stream`]).
    fn for_stream(&mut self, iter: &At<Expr>, ty: Ty, stream: &At<Expr>) -> Checked<()> {
        if !matches!(iter.node, Expr::Await(_)) {
            return Err(
                "this loop waits for its Stream's parts, so it needs `await`: for await part in ...".into(),
            );
        }
        self.consume(crate::ast::loop_head(iter), &ty)?;
        let local = Local::new(ty, Kind::Let, false, self.pos);
        self.scopes.push(HashMap::from([(LOOP_STREAM.into(), local)]));
        let ty = self.expr(stream);
        self.pop_scope(ty.is_ok());
        ty.map(drop)
    }

    /// A loop over something of type `ty` asks it for items: an Iter's
    /// code runs then, and may suspend.
    fn pulls(&mut self, ty: &Ty) -> Checked<()> {
        match self.resolve(ty) {
            Ty::Iter(_, eff) => self.reaches(eff, LOOP_ITER),
            // Its loop calls Stream.next, which suspends.
            Ty::Named(name, _) if &*name == STREAM => {
                self.site(Eff::Suspends, "a loop's Stream");
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// An `Iter` stays where a call made it: in a variable, a parameter
    /// or a result, never inside another value; and only a call makes
    /// one (an `if` or a `match` cannot choose between two, not yet).
    fn iter_where_made(&self, expr: &Expr, ty: &Ty) -> Checked<()> {
        let ty = self.resolve_deep(ty);
        if iter_inside(&ty) {
            return Err(format!(
                "an Iter cannot be kept in a {}: use it where it is made, like xs.iter().map(f).sum()",
                self.display(&ty)
            ));
        }
        if matches!(ty, Ty::Iter(..))
            && !matches!(
                expr,
                Expr::Call(..) | Expr::Method(..) | Expr::Var(_) | Expr::Await(_)
            )
        {
            return Err("only a call makes an Iter: if, match and blocks cannot choose one (not yet)".into());
        }
        Ok(())
    }

    /// Whether `ty` has more than [`MAX_TYPE_SIZE`] nodes, counting no
    /// further than that.
    fn too_big(&self, ty: &Ty) -> bool {
        fn count(c: &Checker, ty: &Ty, budget: &mut usize) -> bool {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            match c.resolve(ty) {
                Ty::List(item) | Ty::Iter(item, _) => count(c, &item, budget),
                Ty::Tuple(parts) => parts.iter().all(|p| count(c, p, budget)),
                Ty::Fn(params, ret, _) => {
                    params.iter().all(|p| count(c, p, budget)) && count(c, &ret, budget)
                }
                Ty::Named(_, args) => args.iter().all(|a| count(c, a, budget)),
                _ => true,
            }
        }
        let mut budget = MAX_TYPE_SIZE;
        !count(self, ty, &mut budget)
    }

    /// The type of the literal `expr` where a `wanted` goes: if that is a
    /// Port, and it is one, a Port.
    fn refined_literal(&mut self, expr: &Expr, wanted: &Ty) -> Checked<Option<Ty>> {
        let wanted = self.resolve(wanted);
        let (Some(base), Some(value)) = (self.refined(&wanted).cloned(), Fixed::literal(expr)) else {
            return Ok(None);
        };
        let ty = self.expr_type(expr)?;
        if !self.unify(&ty, &base) {
            return Ok(Some(ty));
        }
        let name = type_key(&wanted).expect("a type with a where has a name");
        self.use_type(&Rc::from(name));
        let maker = self
            .type_info(name)
            .and_then(|info| info.rules)
            .expect("it has one");
        let name = own_name(name);
        for rule in rules::rules(&maker) {
            let shown = Constant(expr);
            match rules::holds(&rule.condition, &value) {
                Some(true) => {}
                Some(false) => return Err(format!("{shown} is not a value of {name}: {}", rule.title)),
                None => {
                    return Err(format!(
                        "whether {shown} is a value of {name} is known only when the program runs: write {name}({shown}), which fails if it is not"
                    ));
                }
            }
        }
        Ok(Some(wanted))
    }

    fn expr_type(&mut self, expr: &Expr) -> Checked<Ty> {
        let wanted = self.wanted.take();
        let wanted = wanted.as_ref();
        if let Some(wanted) = wanted
            && let Some(ty) = self.refined_literal(expr, wanted)?
        {
            return Ok(ty);
        }
        Ok(match expr {
            Expr::Nil => Ty::Nil,
            Expr::Bool(_) => Ty::Bool,
            Expr::Int(n, slot) => self.literal(*n, Some(slot)),
            Expr::Float(_) => Ty::Float,
            Expr::Char(c, byte) => self.char_literal(*c, Some(byte)),
            Expr::Str(_) => Ty::Str,
            Expr::List(items, owns) => {
                let item = self.fresh();
                let part = Part {
                    ty: item.clone(),
                    wanted: match wanted.map(|ty| self.resolve(ty)) {
                        Some(Ty::List(wanted)) => (*wanted).clone(),
                        _ => item.clone(),
                    },
                };
                // Each moved in as it comes, so a later item cannot use it.
                for (i, expr) in items.iter().enumerate() {
                    self.expect_part(expr, &part, &format!("item {i} of the list"))?;
                    self.consume_to(Dest::Change, expr, &item)?;
                }
                let ty = Ty::list(item);
                self.lists.push((ty.clone(), owns.clone()));
                ty
            }
            Expr::Var(name) => {
                if self.local_at(name).is_none()
                    && self
                        .globals
                        .get(&**name)
                        .is_some_and(|g| g.owns.iter().any(|o| *o))
                {
                    return Err(format!(
                        "{name} takes own parameters, so it is only called, never passed as a value"
                    ));
                }
                self.note_read(name);
                let first = self.instances.len();
                let ty = self.var(name)?;
                self.instances[first..]
                    .iter_mut()
                    .for_each(|i| i.how = Use::Value);
                ty
            }
            Expr::Case(case) => self.case_made(case, None, wanted)?,
            Expr::Unary(op, operand) => {
                let ty = self.expr(operand)?;
                let ty = self.base(&ty);
                if self.is_int_var(&ty) {
                    // Its type is not known yet: it must turn out signed.
                    if *op == UnOp::Neg {
                        self.negated.push((ty.clone(), self.pos));
                    }
                    return Ok(ty);
                }
                match (op, self.concrete(&ty)) {
                    (UnOp::Neg, ty @ (Ty::Int | Ty::Float)) => ty,
                    (UnOp::Neg, ty @ Ty::Sized(w)) if w.signed() => ty,
                    (UnOp::Neg, Ty::Sized(w)) => {
                        return Err(format!("cannot negate a {}: it has no sign", w.name()));
                    }
                    (UnOp::Not, Ty::Bool) => Ty::Bool,
                    // On an integer, ! flips every bit.
                    (UnOp::Not, ty @ (Ty::Int | Ty::Sized(_))) => ty,
                    (_, Ty::Var(_)) => return Err("cannot tell the type of this operand: add a type".into()),
                    (UnOp::Neg, ty) => return Err(format!("cannot negate a {}", self.display(&ty))),
                    (UnOp::Not, ty) => {
                        return Err(format!(
                            "! takes a Bool or an integer, not a {}",
                            self.display(&ty)
                        ));
                    }
                }
            }
            Expr::Binary(op, left, right) => {
                let l = self.expr(left)?;
                let l = self.base(&l);
                let r = self.expr_for(right, Some(&l))?;
                let r = self.base(&r);
                match op {
                    BinOp::Eq | BinOp::Ne => {
                        self.same(*op, &l, &r)?;
                        if self.affine(&l) {
                            return Err(format!("resources cannot be compared ({})", self.display(&l)));
                        }
                        self.require(&l, Auto::Eq)?;
                        Ty::Bool
                    }
                    BinOp::Same | BinOp::NotSame => {
                        self.same(*op, &l, &r)?;
                        self.has_identity(*op, &l)?;
                        Ty::Bool
                    }
                    BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        self.same(*op, &l, &r)?;
                        self.require_order(&l, "the type of the operands")?;
                        Ty::Bool
                    }
                    _ => self.arithmetic(*op, &l, &r)?,
                }
            }
            Expr::And(left, right) | Expr::Or(left, right) => {
                let op = if matches!(expr, Expr::And(..)) { "&&" } else { "||" };
                self.expect(left, &Ty::Bool, &format!("the left of {op}"))?;
                // The right may not run: if it leaves, what follows ran only
                // the left.
                let (diverges, moved) = (self.diverges, self.moved.clone());
                let names = self.snapshots.clone();
                self.diverges = false;
                let [holds, fails] = known_after(left);
                let known = if op == "&&" { holds } else { fails };
                self.knowing(&known, |c| {
                    c.expect(right, &Ty::Bool, &format!("the right of {op}"))
                })?;
                if self.diverges {
                    self.moved = moved;
                }
                add_names(&mut self.snapshots, names);
                self.diverges = diverges;
                Ty::Bool
            }
            Expr::Range(start, end) => {
                self.expect(start, &Ty::Int, "the start of the range")?;
                self.expect(end, &Ty::Int, "the end of the range")?;
                Ty::Range
            }
            Expr::Call(callee, args, _) if let Expr::Case(case) = &callee.node => {
                self.case_made(case, Some(args), wanted)?
            }
            Expr::Call(callee, args, new) => {
                // `Counter(args)`: `Counter.new(args)`.
                if let Expr::Var(ty_name) = &callee.node
                    && !self.is_value_name(ty_name)
                    && (self.types.contains_key(ty_name) || BUILT_IN_TYPES.contains(&&**ty_name))
                {
                    if !self.globals.contains_key(&*format!("{ty_name}.new")) {
                        let other = match self.type_info(ty_name).map(|info| info.body) {
                            Some(Body::Record(_)) => format!("or make one with {ty_name} {{ ... }}"),
                            _ => "or use one of its cases".into(),
                        };
                        return Err(format!(
                            "{ty_name}(...) calls {ty_name}.new, which is not defined: fn {ty_name}.new(...) defines it, {other}"
                        ));
                    }
                    let chosen = RefCell::new(Callee::Builtin);
                    let ty = self.static_call(expr, ty_name, &"new".into(), args, &chosen)?;
                    if let Callee::Static(f) = chosen.into_inner() {
                        *new.borrow_mut() = Some(f);
                    }
                    return Ok(ty);
                }
                match &callee.node {
                    Expr::Var(name) => {
                        self.note_read(name);
                        self.call_named(expr, name, args)?
                    }
                    _ => {
                        self.arrange("this function", &None, args)?;
                        let ty = self.expr(callee)?;
                        self.call(None, &ty, &args.all(), &[], &None)?
                    }
                }
            }
            Expr::Method(receiver, name, args, chosen) => {
                self.method_call(expr, receiver, name, args, chosen)?
            }
            Expr::Index(base, index) => {
                let base_ty = self.expr(base)?;
                // `m[key]`: the key's value, which must be there.
                if let Some((key, value)) = map_types(&self.resolve(&base_ty)) {
                    self.expect(index, &key, "the key")?;
                    self.use_global("Map.at");
                    return Ok(value);
                }
                self.expect(index, &Ty::Int, "the index")?;
                match self.concrete(&base_ty) {
                    // A list made just for this would end, with its
                    // resources, as soon as one is read.
                    Ty::List(item) if !is_place(base) && self.affine(&item) => {
                        return Err(
                            "the resources in this list would end with it: put the list in a variable first"
                                .into(),
                        );
                    }
                    Ty::List(item) => (*item).clone(),
                    Ty::Bytes => Ty::Sized(Width::U8),
                    Ty::Str => {
                        return Err(
                            "a string counts in bytes or in characters: say which, with s.byte_at(i) or s.char_at(i) (or for c in s)"
                                .into(),
                        );
                    }
                    Ty::Range => Ty::Int,
                    Ty::Var(_) => return Err("cannot tell what is being indexed: add a type".into()),
                    ty => return Err(format!("cannot index a {}", self.display(&ty))),
                }
            }
            Expr::Block(block) => self.block_for(block, wanted)?,
            Expr::Body(block) => self.body(block)?,
            Expr::If(cond, then, otherwise) => {
                let known = self.condition(cond)?;
                let mut leaves = [false; 2];
                let mut tys = self.branches(2, |c, i| {
                    let ty = c.knowing(&known[i], |c| match (i, otherwise) {
                        (0, Some(_)) => c.block_for(then, wanted),
                        // Without an else, nothing takes the value.
                        (0, None) => {
                            let ty = c.block(then)?;
                            c.block_value_unused(then, &ty)?;
                            Ok(ty)
                        }
                        (_, Some(otherwise)) => c.expr_for(otherwise, wanted),
                        (_, None) => Ok(Ty::Nil),
                    });
                    leaves[i] = c.diverges;
                    ty
                })?;
                // `if !available Clock { return }`: what follows ran the
                // other branch.
                let [holds, fails] = known;
                if leaves[0] {
                    self.available.extend(fails);
                }
                if leaves[1] {
                    self.available.extend(holds);
                }
                let else_ty = tys.pop().expect("two");
                let then_ty = tys.pop().expect("two");
                match otherwise {
                    None => Ty::Nil,
                    Some(_) => {
                        let [then_ty, else_ty] = self.alike([then_ty, else_ty]);
                        if !self.unify(&then_ty, &else_ty) {
                            return Err(format!(
                                "the branches of this if give different types, {} and {}: end both with the same type",
                                self.display(&then_ty),
                                self.display(&else_ty)
                            ));
                        }
                        then_ty
                    }
                }
            }
            Expr::While(cond, body) => {
                // The condition runs again each time round, like the body.
                let endless = matches!(cond.node, Expr::Bool(true));
                self.loop_body(
                    |c| c.condition(cond),
                    |c, [holds, _]| {
                        if !endless {
                            c.loop_can_end();
                        }
                        let ty = c.knowing(&holds, |c| c.in_loop(|c| c.block(body)))?;
                        c.block_value_unused(body, &ty)
                    },
                )?;
                match self.diverges {
                    // Nothing after it runs: it fits any type.
                    true => {
                        self.note_endless(expr);
                        self.fresh()
                    }
                    false => Ty::Nil,
                }
            }
            Expr::WhileLet(pattern, value, body) => {
                self.loop_body(|c| c.subject(value), |c, (ty, lends)| {
                    c.loop_can_end();
                    c.matched(pattern, pattern.pos, value, &ty, lends, "this while let", |c| {
                        let ty = c.in_loop(|c| c.block(body))?;
                        c.block_value_unused(body, &ty)
                    })?;
                    if c.missing(&[&pattern.node], &ty).is_none() {
                        c.pos = pattern.pos;
                        return Err(format!(
                            "this pattern fits every {}, so the while let would never end: use while true, with a let in it",
                            c.display(&ty)
                        ));
                    }
                    Ok(())
                })?;
                Ty::Nil
            }
            Expr::For(name, iter, body, stream) => {
                let iter_ty = self.loop_head(iter)?;
                if matches!(self.resolve(&iter_ty), Ty::Named(name, _) if &*name == STREAM) {
                    let stream = stream.get_or_init(|| Box::new(over_stream(name, body, self.pos)));
                    return self.for_stream(iter, iter_ty, stream).map(|()| Ty::Nil);
                }
                let walked_here = iter;
                // `for await x in ...`: what the loop walks is inside.
                let iter = crate::ast::loop_head(iter);
                let iter_ty = self.base(&iter_ty);
                let item = match self.concrete(&iter_ty) {
                    Ty::List(item) | Ty::Iter(item, _) => (*item).clone(),
                    Ty::Bytes => Ty::Sized(Width::U8),
                    Ty::Range => Ty::Int,
                    Ty::Str => Ty::Char,
                    Ty::Var(_) => return Err("cannot tell what this loops over: add a type".into()),
                    ty => {
                        let hint = match collection(&ty) {
                            Some(Collection::Map) => {
                                ": say what to loop over, like for (key, value) in m.iter(), or for key in m.keys()"
                            }
                            Some(_) => ": loop over its items, like for x in s.iter()",
                            None => "",
                        };
                        return Err(format!("cannot loop over a {}{hint}", self.display(&ty)));
                    }
                };
                // A list of resources lends each to the body, and stays put
                // while it does; a list made just for the loop ends after it.
                // An Iter gives the body each item, for good.
                let owns = self.affine(&item) && matches!(self.resolve(&iter_ty), Ty::List(_));
                let lent_place = match owns {
                    true => place_path(iter).map(|(root, mut fields)| {
                        fields.push("[]".into());
                        (root, fields)
                    }),
                    false => None,
                };
                // Any other list is walked where it is: the body cannot
                // change it (a list of resources cannot change while lent).
                let walked = match self.resolve(&iter_ty) {
                    Ty::List(_) if !owns => self.walked_place(iter),
                    Ty::Iter(..) => self
                        .iter_source(iter)
                        .and_then(|source| self.walked_place(source)),
                    _ => None,
                };
                // An item that is itself a list, of a list that can change
                // (or is lent), is lent to the body: it could change after.
                let lends_list = match self.resolve(&iter_ty) {
                    Ty::List(_) if !owns && collection(&self.resolve(&item)).is_some() => {
                        self.item_lender(iter)?
                    }
                    _ => None,
                };
                // The body may change an item where it is, and the loop
                // goes on with the items the list had as it started.
                if lends_list.is_some() {
                    walked_here.uses().changes.set(true);
                }
                self.not_shadowing(name, true)?;
                let mut scope = HashMap::new();
                let mut local = Local::new(item, Kind::Let, owns, self.pos);
                local.lends_list = lends_list;
                if matches!(self.resolve(&iter_ty), Ty::List(_)) {
                    local.has = Has::Some;
                }
                scope.insert(name.clone(), local);
                self.loop_body(
                    |_| Ok(()),
                    |c, ()| {
                        c.loop_can_end();
                        let pushed = lent_place.is_some();
                        if let Some(path) = lent_place {
                            c.lent_places.push((path, "this loop"));
                        }
                        let walking = walked.is_some();
                        c.walked.extend(walked);
                        c.scopes.push(scope);
                        let body = c
                            .in_loop(|c| c.block(body))
                            .and_then(|ty| c.block_value_unused(body, &ty));
                        c.pop_scope(body.is_ok());
                        if walking {
                            c.walked.pop();
                        }
                        if pushed {
                            c.lent_places.pop();
                        }
                        body
                    },
                )?;
                Ty::Nil
            }
            Expr::Fn(def) => {
                // Only where a function is wanted is a built-in's name one.
                if let Some(name) = &def.builtin {
                    return self.var(name);
                }
                let ty = self.signature(def)?;
                if iter_in(&self.resolve_deep(&ty)) {
                    return Err("a closure cannot take or make an Iter yet: use a named function".into());
                }
                self.note_fn(def, &ty);
                self.function(def, &ty)?;
                if let Some(lent) = self.last_fn_lent.take() {
                    self.lent_fns.insert(&**def as *const FnDef, lent);
                }
                ty
            }
            Expr::Interp(pieces) => {
                for piece in pieces {
                    if let Piece::Code(expr) = piece {
                        let ty = self.expr(expr)?;
                        if iter_in(&self.resolve_deep(&ty)) {
                            return Err(
                                "a string cannot show an Iter: use its items, like it.to_list()".into()
                            );
                        }
                    }
                }
                Ty::Str
            }
            Expr::Record(name, fields, base, defaults) => match name {
                Maker::Record(name) => self.record(name, fields, base.as_deref(), defaults, wanted)?,
                Maker::Case(case) => self.case_with_fields(case, fields, base.as_deref(), wanted)?,
            },
            // Each part moved in as it comes, as a record's fields.
            Expr::Tuple(parts) => {
                let mut tys = Vec::with_capacity(parts.len());
                let wanted = match wanted.map(|ty| self.resolve(ty)) {
                    Some(Ty::Tuple(wanted)) => wanted,
                    _ => Rc::from([]),
                };
                for (i, part) in parts.iter().enumerate() {
                    let ty = self.expr_for(part, wanted.get(i))?;
                    self.consume(part, &ty)?;
                    tys.push(ty);
                }
                Ty::tuple(tys)
            }
            Expr::Field(base, field) => self.field(expr, base, field)?,
            Expr::Match(subject, arms, form) => {
                let (subject_ty, lends) = match form {
                    Form::Is => self.looked_at(subject)?,
                    _ => self.subject(subject)?,
                };
                let result = self.fresh();
                // What the guards so far moved: they ran before a later arm.
                let mut guards = Moved::new();
                let tys = self.branches(arms.len(), |c, i| {
                    let arm = &arms[i];
                    add_moves(&mut c.moved, guards.clone());
                    let what = match form {
                        Form::Match => "this match's arm",
                        Form::IfLet | Form::IfLetElse => "this if let",
                        Form::Ensures => "this ensures",
                        Form::Is => "this is",
                    };
                    c.matched(&arm.pattern, arm.pos, subject, &subject_ty, lends, what, |c| {
                        if let Some(guard) = &arm.guard {
                            c.guard(guard, lends)?;
                            let [holds, _] = known_after(guard);
                            c.available.extend(holds);
                            guards = c.moved.clone();
                        }
                        let ty = c.expr_for(&arm.body, wanted)?;
                        // Without an else, nothing takes the value.
                        if let (Form::IfLet, Expr::Block(body)) = (form, &arm.body.node) {
                            c.block_value_unused(body, &ty)?;
                            return Ok(Ty::Nil);
                        }
                        c.consume_to(Dest::Through, &arm.body, &ty)?;
                        Ok(ty)
                    })
                })?;
                for (arm, ty) in arms.iter().zip(self.alike(tys)) {
                    self.pos = arm.pos;
                    if !self.unify(&ty, &result) {
                        let (first, second) = (self.display(&result), self.display(&ty));
                        return Err(match form {
                            Form::Match | Form::Is => format!(
                                "the arms of this match give different types, {first} and {second}: end them all with the same type"
                            ),
                            Form::IfLet | Form::IfLetElse => format!(
                                "the branches of this if give different types, {first} and {second}: end both with the same type"
                            ),
                            Form::Ensures => {
                                format!("a contract's condition should be {second}, not {first}")
                            }
                        });
                    }
                }
                let otherwise = match form {
                    Form::Match | Form::Ensures => None,
                    Form::IfLet | Form::IfLetElse => Some(NO_ELSE),
                    Form::Is => Some("this is always true: leave it out"),
                };
                if let Some(otherwise) = otherwise {
                    self.pos = arms[0].pos;
                    self.may_not_fit(&arms[0].pattern, &subject_ty, otherwise)?;
                }
                let patterns: Vec<&Pattern> = arms
                    .iter()
                    .filter(|a| a.guard.is_none())
                    .map(|a| &a.pattern)
                    .collect();
                match self.missing(&patterns, &subject_ty).as_deref() {
                    None => self.no_gaps(arms)?,
                    Some("_") => {
                        return Err(format!(
                            "this match does not cover every {}: add an arm _ => ...",
                            self.display(&subject_ty)
                        ));
                    }
                    Some(missing) => {
                        return Err(format!("this match does not cover {missing}: add an arm for it"));
                    }
                }
                result
            }
            Expr::Await(inner) => {
                self.under.push(self.awaits.len());
                self.awaits.push(self.pos);
                let ty = self.expr_for(inner, wanted);
                self.under.pop();
                ty?
            }
            Expr::Try(inner) => {
                let ty = self.expr(inner)?;
                self.consume(inner, &ty)?;
                let part = match self.resolve(&ty) {
                    Ty::Named(_, args) if !args.is_empty() => args[0].clone(),
                    ty => ty,
                };
                if self.has_part(&ty, &part) == Has::Some {
                    self.nested_tries.insert(expr as *const Expr);
                }
                self.leaves();
                let Some(ret) = self.fns.last().map(|f| f.ret.clone()) else {
                    if !self.top_fails && !self.in_test {
                        return Err("? returns early, so it works only inside a function".into());
                    }
                    // A module's top-level code: an Err fails its start.
                    return match self.concrete(&ty) {
                        Ty::Named(name, args) if &*name == "Result" && self.unify(&args[1], &Ty::Str) => {
                            Ok(args[0].clone())
                        }
                        Ty::Var(_) => Err("cannot tell the type of this, for its ?: add a type".into()),
                        Ty::Named(name, _) if &*name == "Option" && self.in_test => {
                            Err("? in a test needs to say why it fails, which a None does not: write .ok_or(\"why\")? on this Option".into())
                        }
                        ty => {
                            let (place, fails) = match self.in_test {
                                true => ("a test", "test"),
                                false => ("the top-level code", "start"),
                            };
                            Err(format!(
                                "? in {place} works on a Result whose Err is a Str, which fails the {fails} with its message, not a {}",
                                self.display(&ty)
                            ))
                        }
                    };
                };
                match self.concrete(&ty) {
                    Ty::Named(name, args) if &*name == "Option" => {
                        let returns = Ty::option(self.fresh());
                        if !self.unify(&ret, &returns) {
                            return Err(format!(
                                "? on an Option returns None, but this function returns {}",
                                self.display(&ret)
                            ));
                        }
                        args[0].clone()
                    }
                    Ty::Named(name, args) if &*name == "Result" => {
                        let returns = Ty::result(self.fresh(), args[1].clone());
                        if !self.unify(&ret, &returns) {
                            return Err(format!(
                                "? on a {} returns its Err, but this function returns {}",
                                self.display(&ty),
                                self.display(&ret)
                            ));
                        }
                        args[0].clone()
                    }
                    Ty::Var(_) => return Err("cannot tell the type of this, for its ?: add a type".into()),
                    ty => {
                        return Err(format!(
                            "? works on an Option or a Result, not a {}",
                            self.display(&ty)
                        ));
                    }
                }
            }
        })
    }

    /// `name { fields, ..base }`. Without a base, `filled` gets the fields
    /// left out that have a default.
    fn record(
        &mut self,
        name: &Rc<str>,
        fields: &[(Rc<str>, At<Expr>)],
        base: Option<&At<Expr>>,
        filled: &OnceCell<Box<Filled>>,
        wanted: Option<&Ty>,
    ) -> Checked<Ty> {
        let Some(info) = self.type_info(name) else {
            return Err(format!("unknown type {name}{}", self.as_a_case(name)));
        };
        let Body::Record(def) = &info.body else {
            return Err(format!(
                "{name} is an enum, not a record: make one with one of its cases, like {}",
                case_of(name, &info.body)
            ));
        };
        if def.iter().any(|(f, _)| f.starts_with("__")) {
            return Err(format!(
                "{name} is a resource the world imports: make one with {name}(...), if it has a constructor"
            ));
        }
        if !self.may_look_into(name) {
            return Err(format!(
                "{name}'s fields are its own: make one with {name}() or {name}.from(...)"
            ));
        }
        self.use_type(name);
        // A generic record's type arguments: unknowns, found from its
        // fields (or from where it goes).
        let vars: Vec<Ty> = (0..info.params).map(|_| self.fresh()).collect();
        let hints = match wanted.map(|ty| self.resolve(ty)) {
            Some(Ty::Named(wanted, args)) if wanted == *name => args.to_vec(),
            _ => vars.clone(),
        };
        let hinted = def;
        let def: Vec<(Rc<str>, Ty)> = def
            .iter()
            .map(|(f, t)| (f.clone(), replace_params(t, &vars)))
            .collect();
        self.well_formed(name, &vars);
        let ty = Ty::Named(name.clone(), vars.clone().into());
        if info.class && !info.resource && info.params > 0 {
            self.class_args.push(ty.clone());
        }
        // Its drop runs without a call: for these type arguments too. A
        // later input may be what defines it.
        if info.resource && !vars.is_empty() {
            self.note_instances(&format!("{name}.drop"), &vars, Use::Call);
        }
        for (field, value) in fields {
            let Some((_, field_ty)) = def.iter().find(|(f, _)| f == field) else {
                return Err(no_field(name, field, &def));
            };
            let (_, hint) = hinted.iter().find(|(f, _)| f == field).expect("the same fields");
            let part = Part {
                ty: field_ty.clone(),
                wanted: replace_params(hint, &hints),
            };
            self.expect_part(value, &part, &format!("the field {field}"))?;
            // A class's var field can change the list it is given.
            if info.class && info.vars.contains(field) {
                self.not_shared(field, value, field_ty, true)?;
                self.consume_to(Dest::Change, value, field_ty)?;
            } else {
                self.consume(value, field_ty)?;
            }
        }
        match base {
            Some(base) => {
                self.expect(base, &ty, "the record after ..")?;
                // A generic record's type arguments may be known only
                // later in the statement: checked then too.
                if self.affine(&ty) {
                    return Err(copied_resource(name));
                }
                if self.resolve_deep(&ty).has_vars() {
                    self.copies.push((ty.clone(), name.clone(), self.pos));
                }
            }
            None => {
                // As if they were written here, so that a generic record's
                // are of this one's type.
                let defaulted = info
                    .defaults
                    .iter()
                    .filter(|(f, _)| !fields.iter().any(|(g, _)| f == g));
                let filled = filled.get_or_init(|| {
                    Box::new(Filled {
                        defaults: defaulted
                            .map(|(f, value)| {
                                let constant = value.constant().expect("checked where it is defined");
                                (f.clone(), At::new(value.pos, constant))
                            })
                            .collect(),
                        resources: match info.resource {
                            true => vars.iter().map(|_| Cell::default()).collect(),
                            false => TypeArgs::default(),
                        },
                    })
                });
                for (i, ty) in vars.iter().enumerate().take(filled.resources.len()) {
                    self.type_args.push((ty.clone(), filled.resources.clone(), i));
                }
                for (field, value) in &filled.defaults {
                    let (_, field_ty) = def.iter().find(|(f, _)| f == field).expect("its own field");
                    self.expect(value, field_ty, &format!("the field {field}"))?;
                }
                if let Some(missing) = left_out(&def, fields.iter().chain(&filled.defaults)) {
                    return Err(format!(
                        "{name} needs {missing} too (or ..other to copy the rest from another {name})"
                    ));
                }
            }
        }
        if info.rules.is_some() {
            self.keeps_rules(name, &ty);
        }
        Ok(ty)
    }

    /// Code here checks the rules of the type `name`, of the `ty` it makes
    /// or changes.
    fn keeps_rules(&mut self, name: &str, ty: &Ty) {
        let keeper = format!("{name}.{}", rules::KEEPER);
        let scheme = self.scheme_of(&keeper).expect("it comes with the type");
        if let Ty::Fn(params, ..) = self.instantiate(&scheme, &keeper) {
            self.unify(&params[0], ty);
        }
    }

    /// `name { fields }`, making a case with named fields.
    fn case_with_fields(
        &mut self,
        name: &CaseName,
        fields: &[(Rc<str>, At<Expr>)],
        base: Option<&At<Expr>>,
        wanted: Option<&Ty>,
    ) -> Checked<Ty> {
        let (ty, holds) = self.case(name, wanted)?;
        let def = match holds {
            Holds::Fields(def) => def,
            Holds::One(_) => return Err(format!("{name} holds a value with no name: write {name}(x)")),
            Holds::Nothing => return Err(format!("{name} holds no value: write just {name}")),
        };
        if base.is_some() {
            return Err(format!(
                "{name} is a case, not a record: .. cannot copy the rest of it, as the value after .. may be another case"
            ));
        }
        for (field, value) in fields {
            let Some((_, part)) = def.iter().find(|(f, _)| f == field) else {
                return Err(no_field(&name.shown, field, &def));
            };
            self.expect_part(value, part, &format!("the field {field}"))?;
            self.consume(value, &part.ty)?;
        }
        match left_out(&def, fields) {
            Some(missing) => Err(format!("{name} needs {missing} too")),
            None => Ok(ty),
        }
    }

    /// Whether the code being checked may use the fields of the type
    /// `name`: a Map's and a Set's are for the prelude's methods.
    fn may_look_into(&self, name: &str) -> bool {
        self.in_prelude || !(COLLECTIONS.contains(&name) || name == STREAM)
    }

    /// `base.field`.
    fn field(&mut self, expr: &Expr, base: &At<Expr>, field: &Rc<str>) -> Checked<Ty> {
        let ty = self.expr(base)?;
        let field_ty = self.field_of(&ty, field)?;
        // A resource made just for this ends as soon as its field is read.
        if !is_place(base) && self.affine(&field_ty) {
            return Err(format!(
                "the resource in .{field} would end with the one holding it: put that in a variable first"
            ));
        }
        if place_path(expr).is_none()
            && collection(&self.resolve(&field_ty)).is_some()
            && let Ty::Named(name, _) = self.resolve(&ty)
            && let Some(info) = self.type_info(&name)
            && info.class
        {
            let var = info.vars.contains(field);
            self.object_fields.insert(expr as *const Expr, var);
        }
        Ok(field_ty)
    }

    /// The type of `.field` of a `ty`.
    fn field_of(&mut self, ty: &Ty, field: &Rc<str>) -> Checked<Ty> {
        let ty = ty.clone();
        if field.starts_with("__") {
            return Err(format!(
                "{field} is the world's: only the code made for a world's imports can use a field starting with __"
            ));
        }
        match self.concrete(&ty) {
            Ty::Named(name, args) => {
                let info = self.type_info(&name).expect("a known type");
                if !self.may_look_into(&name) {
                    return Err(format!(
                        "{name}'s fields are its own: use its methods, like x.len()"
                    ));
                }
                match &info.body {
                    Body::Record(fields) => match fields.iter().find(|(f, _)| f == field) {
                        Some((_, field_ty)) => {
                            self.use_type(&name);
                            Ok(replace_params(field_ty, &args))
                        }
                        None => Err(no_field(&name, field, fields)),
                    },
                    Body::Refined(base) => self.field_of(&base.clone(), field),
                    Body::Enum(_) => Err(format!(
                        "{} is an enum: match on it to see what it holds",
                        self.display(&ty)
                    )),
                }
            }
            Ty::Tuple(parts) => match field.parse::<usize>().ok().and_then(|i| parts.get(i)) {
                Some(part) => Ok(part.clone()),
                None => Err(format!(
                    "a {} has no part {field}: its parts are .0 to .{}",
                    self.display(&ty),
                    parts.len() - 1
                )),
            },
            Ty::Var(_) => Err(format!(
                "cannot tell the type of this, for its .{field}: add a type"
            )),
            ty => {
                let method =
                    type_key(&ty).is_some_and(|key| self.globals.contains_key(&*format!("{key}.{field}")));
                let hint = if method || builtins::find(field).is_some_and(|b| b.method) {
                    format!(": call the method, like x.{field}()")
                } else {
                    String::new()
                };
                Err(format!("a {} has no field {field}{hint}", self.display(&ty)))
            }
        }
    }

    /// Check that `pattern` can match a `ty`, and define the names it binds.
    fn pattern(&mut self, pattern: &Pattern, ty: &Ty) -> Checked<()> {
        let literal = |c: &mut Self, lit: Ty, text: String| {
            let of = c.base(ty);
            if c.unify(&of, &lit) {
                Ok(())
            } else {
                Err(format!(
                    "the pattern {text} is a{} {}, but this matches a {}",
                    if c.is_int_var(&lit) { "n" } else { "" },
                    c.display(&lit),
                    c.display(ty)
                ))
            }
        };
        match pattern {
            Pattern::Any => Ok(()),
            Pattern::Bind(name) => self.define(name, ty.clone(), Kind::Let),
            Pattern::Int(n) => {
                let int = self.literal(*n, None);
                literal(self, int, n.to_string())
            }
            Pattern::Char(c) => {
                let char = self.char_literal(*c, None);
                literal(self, char, format!("{c:?}"))
            }
            Pattern::Range(range) if range.chars => {
                let ends = [range.start, range.end].into_iter().flatten();
                for c in ends.filter_map(|n| char::from_u32(n as u32)) {
                    self.pattern(&Pattern::Char(c), ty)?;
                }
                Ok(())
            }
            Pattern::Range(range) => {
                for n in [range.start, range.end].into_iter().flatten() {
                    self.pattern(&Pattern::Int(n), ty)?;
                }
                Ok(())
            }
            Pattern::Str(s) => literal(self, Ty::Str, format!("{s:?}")),
            Pattern::Bool(b) => literal(self, Ty::Bool, b.to_string()),
            Pattern::Case(name, inner) => {
                let (case_ty, holds) = self.case(name, Some(ty))?;
                if !self.unify(ty, &case_ty) {
                    return Err(format!(
                        "{name} is a case of {}, but this matches a {}",
                        self.display(&case_ty),
                        self.display(ty)
                    ));
                }
                match (holds, inner) {
                    (Holds::One(holds), Some(inner)) => self.pattern(inner, &holds.ty),
                    (Holds::One(_), None) => Err(format!(
                        "{name} holds a value: match it with {name}(x), or {name}(_) to ignore it"
                    )),
                    (Holds::Nothing, Some(_)) => Err(format!("{name} holds no value: write just {name}")),
                    (Holds::Nothing, None) => Ok(()),
                    (Holds::Fields(fields), _) => Err(format!(
                        "{name} holds a value for each of its fields: match it with {name} {{ {} }}, or {name} {{ .. }} to ignore them",
                        names_of(&fields)
                    )),
                }
            }
            Pattern::Fields(pattern) => self.fields_pattern(pattern, ty),
            Pattern::Tuple(parts) => {
                let tys: Vec<Ty> = parts.iter().map(|_| self.fresh()).collect();
                if !self.unify(ty, &Ty::tuple(tys.clone())) {
                    return Err(format!(
                        "a pattern of a tuple of {} parts cannot match a {}",
                        parts.len(),
                        self.display(ty)
                    ));
                }
                for (part, ty) in parts.iter().zip(&tys) {
                    self.pattern(part, ty)?;
                }
                Ok(())
            }
            Pattern::Or(either) => self.either(either, ty),
        }
    }

    /// Check the guard of an arm, whose pattern's names are defined: they
    /// are lent to it, and then to the arm if `lends`.
    fn guard(&mut self, guard: &At<Expr>, lends: bool) -> Checked<()> {
        let depth = self.scopes.len() - 1;
        for local in self.scopes[depth].values_mut() {
            local.lent = true;
        }
        self.expect(guard, &Ty::Bool, "the condition of this arm")?;
        if let Some(((_, name), moved)) = self
            .moved
            .iter()
            .find(|((d, _), m)| *d == depth && (m.gone || m.unsure.is_some()))
        {
            let error = format!(
                "this arm's condition only looks at {name}, so it cannot move it: the next arm is tried with it if the condition is false"
            );
            self.pos = moved.pos;
            return Err(error);
        }
        for local in self.scopes[depth].values_mut() {
            local.lent = lends;
        }
        Ok(())
    }

    /// Fail if a range written with `..` in a pattern of `arms` leaves out
    /// just the one value before where another starts, `0..9` and then
    /// `10..=20`, and no arm has it: `..=` was meant.
    fn no_gaps(&mut self, arms: &[Arm]) -> Checked<()> {
        // Where one ends just before the next, if both can be asked of one
        // value: `(0..9, true)` and `(10.., false)` cannot.
        let mut gaps = Vec::new();
        for arm in arms.iter().filter(|arm| leaves_out(&arm.pattern)) {
            for other in arms {
                adjacent(&arm.pattern, &other.pattern, "", &mut |place, range, end| {
                    gaps.push((arm.pos, place, range, end));
                });
            }
        }
        if gaps.is_empty() {
            return Ok(());
        }
        // An arm may have the number, or ask for it in its condition.
        for arm in arms {
            taken(&arm.pattern, "", arm.guard.is_some(), &mut |place, range| {
                gaps.retain(|(_, at, _, end)| {
                    let inside = at
                        .strip_prefix(place)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
                    !(inside && range.is_none_or(|range| range.contains(*end)))
                });
            });
        }
        // The first in the code.
        let Some((pos, _, range, end)) = gaps
            .into_iter()
            .min_by_key(|(pos, _, _, end)| (pos.line, pos.col, *end))
        else {
            return Ok(());
        };
        self.pos = pos;
        let with = RangePattern {
            included: true,
            ..range
        };
        Err(format!(
            "{range} leaves out {end}, and no arm has it, though one starts at {}: write {with}, or give {end} an arm",
            end + 1
        ))
    }

    /// Check the patterns `either` of a [`Pattern::Or`] as
    /// [`Self::pattern`]: whichever fits, the same names are defined.
    fn either(&mut self, either: &[Pattern], ty: &Ty) -> Checked<()> {
        let mut scopes = Vec::with_capacity(either.len());
        for pattern in either {
            self.scopes.push(HashMap::new());
            let checked = self.pattern(pattern, ty);
            let scope = self.scopes.pop().expect("the pattern's");
            checked?;
            scopes.push(scope);
        }
        for name in either.iter().flat_map(Pattern::names) {
            if !scopes.iter().all(|scope| scope.contains_key(name)) {
                return Err(format!(
                    "only some of the patterns between | name {name}: name it in each, or write _ for it"
                ));
            }
        }
        let mut scopes = scopes.into_iter();
        let first = scopes.next().expect("two or more patterns");
        for scope in scopes {
            for name in either[0].names() {
                if !self.unify(&first[name].ty, &scope[name].ty) {
                    return Err(format!(
                        "{name} is a different type in the patterns between |, {} and {}: use another name in an arm of its own",
                        self.display(&first[name].ty),
                        self.display(&scope[name].ty)
                    ));
                }
            }
        }
        for name in either[0].names() {
            self.define(name, first[name].ty.clone(), Kind::Let)?;
        }
        Ok(())
    }

    /// Fail if the pattern of a `let` or a `for` names a case: a value may be
    /// another.
    fn always_fits(&self, pattern: &Pattern) -> Checked<()> {
        match pattern {
            Pattern::Tuple(parts) => parts.iter().try_for_each(|p| self.always_fits(p)),
            Pattern::Fields(FieldsPattern { name, fields, .. }) => {
                if let Maker::Case(case) = name {
                    return Err(format!(
                        "{case} is a case, and let and for take apart only what always fits, a record or a tuple: match on it"
                    ));
                }
                fields.iter().try_for_each(|(_, p)| self.always_fits(p))
            }
            _ => Ok(()),
        }
    }

    /// Fail if `pattern`, an `if let`'s, a `let ... else`'s or an `is`'s,
    /// fits every value of `ty`, so `otherwise`.
    fn may_not_fit(&self, pattern: &Pattern, ty: &Ty, otherwise: &str) -> Checked<()> {
        match self.missing(&[pattern], ty) {
            Some(_) => Ok(()),
            None => Err(format!(
                "this pattern fits every {}, so {otherwise}",
                self.display(ty)
            )),
        }
    }

    /// Check `name { fields }` as [`Self::pattern`]: a record's, or a
    /// case's with named fields.
    fn fields_pattern(&mut self, pattern: &FieldsPattern, ty: &Ty) -> Checked<()> {
        let maker = &pattern.name;
        let (of, def) = match maker {
            Maker::Record(name) => {
                let Some(info) = self.type_info(name) else {
                    return Err(format!("there is no record named {name}{}", self.as_a_case(name)));
                };
                let Body::Record(def) = &info.body else {
                    return Err(format!("{name} is an enum, not a record: match its cases"));
                };
                if !self.may_look_into(name) {
                    return Err(format!(
                        "a pattern looks into records and cases, and {name} is a class: name it, and use its methods, like x.len()"
                    ));
                }
                if info.class {
                    let kind = if info.resource { "resource" } else { "class" };
                    return Err(format!(
                        "a pattern looks into records and cases, and {name} is a {kind}: name it, and use its fields, like x.{}",
                        def.first().map_or("field", |(f, _)| &**f)
                    ));
                }
                self.use_type(name);
                let vars: Vec<Ty> = (0..info.params).map(|_| self.fresh()).collect();
                let def = def.iter().map(|(f, t)| (f.clone(), replace_params(t, &vars)));
                let def: Vec<(Rc<str>, Ty)> = def.collect();
                self.well_formed(name, &vars);
                (Ty::Named(name.clone(), vars.into()), def)
            }
            Maker::Case(name) => match self.case(name, Some(ty))? {
                (of, Holds::Fields(def)) => (of, def.into_iter().map(|(f, part)| (f, part.ty)).collect()),
                (_, Holds::One(_)) => {
                    return Err(format!(
                        "{name} holds a value with no name: match it with {name}(x)"
                    ));
                }
                (_, Holds::Nothing) => {
                    return Err(format!("{name} holds no value: write just {name}"));
                }
            },
        };
        let name = &*maker.to_string();
        if !self.unify(ty, &of) {
            return Err(format!(
                "a pattern of a {name} cannot match a {}",
                self.display(ty)
            ));
        }
        for (field, inner) in &pattern.fields {
            let Some((_, field_ty)) = def.iter().find(|(f, _)| f == field) else {
                // `_x`, as a name not used is written elsewhere.
                return Err(match field.strip_prefix('_') {
                    Some(f) if def.iter().any(|(g, _)| **g == *f) => {
                        format!("{name} has no field {field}: to ignore {f}, write {f}: _")
                    }
                    _ => no_field(name, field, &def),
                });
            };
            self.pattern(inner, field_ty)?;
        }
        match (left_out(&def, &pattern.fields), pattern.rest) {
            (Some(missing), false) => Err(format!(
                "this pattern leaves out {missing} of {name}: match every field, or end it with .. to ignore the rest"
            )),
            (None, true) => Err(format!(
                "this pattern has every field of {name}, so its .. ignores nothing: leave out the .."
            )),
            _ => Ok(()),
        }
    }

    /// A value of type `ty` that none of `patterns` matches, as a pattern
    /// (`_` for any), if there is one.
    fn missing(&self, patterns: &[&Pattern], ty: &Ty) -> Option<String> {
        let rows: Vec<Vec<&Pattern>> = patterns.iter().map(|p| vec![*p]).collect();
        self.missing_in(&rows, std::slice::from_ref(ty))
            .map(|mut values| values.remove(0))
    }

    /// Values of `tys`, one of each, that no row of `rows` (a pattern for
    /// each of `tys`) matches, as patterns, if there are some. The cases
    /// of an enum, `true` and `false`, a tuple's parts and a record's
    /// fields are tried one by one; any other value only `_` or a name surely matches.
    fn missing_in(&self, rows: &[Vec<&Pattern>], tys: &[Ty]) -> Option<Vec<String>> {
        const ANY: &Pattern = &Pattern::Any;
        let Some((ty, rest)) = tys.split_first() else {
            return rows.is_empty().then(Vec::new);
        };
        // A row for each pattern between |s.
        let mut either = Vec::with_capacity(rows.len());
        for row in rows {
            each_of(row[0], &mut |head| {
                either.push(std::iter::once(head).chain(row[1..].iter().copied()).collect());
            });
        }
        let rows: &[Vec<&Pattern>] = &either;
        if rows.is_empty() {
            return Some(vec!["_".into(); tys.len()]);
        }
        let wild = |p: &Pattern| matches!(p, Pattern::Any | Pattern::Bind(_));
        // A row of names and _ matches everything.
        if rows.iter().any(|row| row.iter().all(|p| wild(p))) {
            return None;
        }
        // The rows a value fits whose head `head` takes apart into `parts`
        // patterns, each row's head replaced by those (`_`s for a wild one).
        let specialize = |parts: usize, head: &dyn Fn(&Pattern) -> Option<Vec<&Pattern>>| {
            rows.iter()
                .filter_map(|row| {
                    let inner = match wild(row[0]) {
                        true => vec![ANY; parts],
                        false => head(row[0])?,
                    };
                    Some(
                        inner
                            .into_iter()
                            .chain(row[1..].iter().copied())
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let with = |first: String, mut found: Vec<String>| {
            found.insert(0, first);
            found
        };
        // No row looks into this value: only the rows' other parts can
        // leave something out, so try those, not every case of this one.
        let looks = rows.iter().any(|row| !wild(row[0]));
        match self.base(ty) {
            _ if !looks => {
                let rows = specialize(0, &|_| None);
                self.missing_in(&rows, rest).map(|found| with("_".into(), found))
            }
            Ty::Bool => [true, false].into_iter().find_map(|b| {
                let rows = specialize(0, &|p| matches!(p, Pattern::Bool(c) if *c == b).then(Vec::new));
                self.missing_in(&rows, rest)
                    .map(|found| with(b.to_string(), found))
            }),
            Ty::Tuple(parts) => {
                let rows = specialize(parts.len(), &|p| match p {
                    Pattern::Tuple(ps) => Some(ps.iter().collect()),
                    _ => None,
                });
                let tys: Vec<Ty> = parts.iter().chain(rest).cloned().collect();
                let mut found = self.missing_in(&rows, &tys)?;
                let after = found.split_off(parts.len());
                Some(with(format!("({})", found.join(", ")), after))
            }
            Ty::Named(name, args)
                if let Some(info) = self.type_info(&name)
                    && !info.class =>
            {
                // A record is as an enum with one case.
                let (cases, an_enum) = match info.body {
                    Body::Enum(cases) => (cases, true),
                    Body::Record(fields) => (vec![(name.clone(), Holds::Fields(fields))], false),
                    Body::Refined(_) => unreachable!("this is what it is made of"),
                };
                cases.iter().find_map(|(case, holds)| {
                    let held = holds.types().map(|ty| replace_params(ty, &args));
                    let tys: Vec<Ty> = held.chain(rest.iter().cloned()).collect();
                    let n = tys.len() - rest.len();
                    let rows = specialize(n, &|p| match (p, holds) {
                        (Pattern::Case(c, inner), _) if c.name == *case => {
                            Some(inner.iter().map(|p| &**p).collect())
                        }
                        (Pattern::Fields(p), Holds::Fields(fields)) if p.name.own() == case => {
                            Some(fields.iter().map(|(f, _)| p.field(f)).collect())
                        }
                        _ => None,
                    });
                    let mut found = self.missing_in(&rows, &tys)?;
                    let after = found.split_off(n);
                    let shown = match an_enum {
                        true => case_shown(&name, case),
                        false => case.to_string(),
                    };
                    let value = match holds {
                        Holds::Nothing => shown,
                        Holds::One(_) => format!("{shown}({})", found[0]),
                        Holds::Fields(fields) => missing_fields(&shown, fields, &found),
                    };
                    Some(with(value, after))
                })
            }
            ty => {
                // Numbers, by the stretches that every pattern takes whole
                // or not at all.
                // A type not known yet can turn out to be any of them.
                let ends = match ty.width() {
                    Some(width) => Some((width.min(), width.max())),
                    None => self.is_int_var(&ty).then(|| (Width::S64.min(), Width::U64.max())),
                };
                if let Some((min, max)) = ends {
                    let mut starts = vec![min];
                    for row in rows {
                        if let Some(range) = numbers(row[0]) {
                            starts.extend(range.start);
                            starts.extend(range.last().map(|last| last + 1));
                        }
                    }
                    starts.retain(|n| (min..=max).contains(n));
                    starts.sort_unstable();
                    starts.dedup();
                    return starts.iter().enumerate().find_map(|(i, &first)| {
                        let last = starts.get(i + 1).map_or(max, |next| next - 1);
                        let rows = specialize(0, &|p| numbers(p)?.contains(first).then(Vec::new));
                        let found = self.missing_in(&rows, rest)?;
                        // One that goes on to the type's end is any other.
                        let value = match (first == min || last == max, first == last) {
                            (true, _) => "_".into(),
                            (_, true) => first.to_string(),
                            _ => format!("{first}..={last}"),
                        };
                        Some(with(value, found))
                    });
                }
                let rows = specialize(0, &|_| None);
                self.missing_in(&rows, rest).map(|found| with("_".into(), found))
            }
        }
    }

    /// The type of what a `let` takes apart, and whether it only looks at
    /// it.
    fn unpacked(&mut self, value: &At<Expr>) -> Checked<(Ty, bool)> {
        let ty = self.expr(value)?;
        // Taking apart a lent variable lends its parts, as a
        // match on it does. A global's or a field's resources
        // would be lent for the rest of the block: match on it.
        let lends = match &value.node {
            Expr::Var(name) => match self.local_at(name) {
                Some((_, local)) => local.lent,
                None => !self.scopes.is_empty(),
            },
            value => is_place(value),
        };
        if lends
            && self.affine(&ty)
            && !matches!(&value.node, Expr::Var(name) if self.local_at(name).is_some())
        {
            return Err(format!(
                "this would lend the resources in a {} for the rest of the block: match on it to look at its parts",
                if matches!(&value.node, Expr::Var(_)) {
                    "global"
                } else {
                    "field"
                }
            ));
        }
        match lends {
            true => self.lends(value, &ty),
            false => self.consume(value, &ty)?,
        }
        Ok((ty, lends))
    }

    /// Define the names of a `let`'s `pattern`, taking apart a value of
    /// type `ty`, lent if `lends`.
    fn names_of(&mut self, pattern: &Pattern, ty: &Ty, lends: bool) -> Checked<()> {
        self.pattern(pattern, ty)?;
        let names: Vec<Rc<str>> = pattern.names().into_iter().cloned().collect();
        self.have_parts(names, ty, lends);
        Ok(())
    }

    /// Note what `names`, which a pattern gave the parts of a `ty` (lent if
    /// `lends`), have of the lists in it.
    fn have_parts(&mut self, names: Vec<Rc<str>>, ty: &Ty, lends: bool) {
        for name in names {
            let Some(local) = self.scopes.last().and_then(|scope| scope.get(&name)) else {
                continue;
            };
            let has = match lends {
                true => Has::Some,
                false => self.has_part(ty, &local.ty),
            };
            if let Some(local) = self.scopes.last_mut().and_then(|scope| scope.get_mut(&name)) {
                local.lent |= lends;
                local.has = has;
            }
        }
    }

    fn in_loop(&mut self, f: impl FnOnce(&mut Self) -> Checked<Ty>) -> Checked<Ty> {
        *self.loops() += 1;
        let result = f(self);
        *self.loops() -= 1;
        result
    }

    /// The type of what a match or a `while let` matches, and whether it
    /// only looks at it: what it names in a field, a global or a lent
    /// variable is lent to its body. Otherwise it takes the value.
    fn subject(&mut self, subject: &At<Expr>) -> Checked<(Ty, bool)> {
        let ty = self.expr(subject)?;
        let lends = match &subject.node {
            Expr::Var(name) => self.local_at(name).is_none_or(|(_, local)| local.lent),
            expr => is_place(expr),
        };
        match lends {
            true => self.lends(subject, &ty),
            false => self.consume(subject, &ty)?,
        }
        Ok((ty, lends))
    }

    /// The names of a pattern are lent the parts of `value`, of type `ty`.
    fn lends(&mut self, value: &Expr, ty: &Ty) {
        if self.has_lists(ty)
            && let Some(path) = place_path(value)
        {
            self.lends_part(&path);
        }
    }

    /// As [`Self::subject`], of an `is`, which only looks at a variable too.
    fn looked_at(&mut self, subject: &At<Expr>) -> Checked<(Ty, bool)> {
        match is_place(&subject.node) {
            true => Ok((self.expr(subject)?, true)),
            false => self.subject(subject),
        }
    }

    /// Check `body` with the names of `pattern` (at `pos`), which matches
    /// `subject`, of type `ty`, lent to `what` if `lends`.
    #[allow(clippy::too_many_arguments)]
    fn matched<T>(
        &mut self,
        pattern: &Pattern,
        pos: Pos,
        subject: &Expr,
        ty: &Ty,
        lends: bool,
        what: &'static str,
        body: impl FnOnce(&mut Self) -> Checked<T>,
    ) -> Checked<T> {
        self.pos = pos;
        self.scopes.push(HashMap::new());
        // Its resource must stay put while the body has it.
        let lent_place = match lends && self.affine(ty) {
            true => place_path(subject),
            false => None,
        };
        let pushed = lent_place.is_some();
        if let Some(path) = lent_place {
            self.lent_places.push((path, what));
        }
        let result = self.pattern(pattern, ty).and_then(|()| {
            let names = self
                .scopes
                .last()
                .expect("the pattern's")
                .keys()
                .cloned()
                .collect();
            self.have_parts(names, ty, lends);
            body(self)
        });
        self.pop_scope(result.is_ok());
        if pushed {
            self.lent_places.pop();
        }
        result
    }

    /// How many loops the code being checked is in, in its function.
    fn loops(&mut self) -> &mut u32 {
        match self.fns.last_mut() {
            Some(f) => &mut f.loops,
            None => &mut self.top_loops,
        }
    }

    /// Both operands of `op` must have one type.
    fn same(&mut self, op: BinOp, l: &Ty, r: &Ty) -> Checked<()> {
        if self.unify(l, r) {
            return Ok(());
        }
        let (l, r) = (self.zonk(l), self.zonk(r));
        let hint = match (&l, &r) {
            (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => ": float(x) and int(x) convert",
            (Ty::Float, Ty::Sized(_)) | (Ty::Sized(_), Ty::Float) => ": float(x) converts",
            (Ty::Int | Ty::Sized(_), Ty::Int | Ty::Sized(_)) => {
                ": int(x), u8(x), s32(x) and the like convert"
            }
            (Ty::Str, _) | (_, Ty::Str) if op == BinOp::Add => ": str(x) makes a string",
            _ => "",
        };
        Err(format!(
            "cannot use {op} on {} and {}{hint}",
            l.show(&self.generics),
            r.show(&self.generics)
        ))
    }

    /// `===` and `!==` ask whether two values are one object, so `ty` must be
    /// a class.
    fn has_identity(&mut self, op: BinOp, ty: &Ty) -> Checked<()> {
        let ty = self.concrete(ty);
        if matches!(ty, Ty::Var(_)) {
            return Err("cannot tell the type of the operands: add a type".into());
        }
        if self.affine(&ty) {
            return Err(format!("resources cannot be compared ({})", self.display(&ty)));
        }
        if let Ty::Named(name, _) = &ty
            && collection(&ty).is_none()
            && self.type_info(name).is_some_and(|info| info.class)
        {
            return Ok(());
        }
        let instead = if op == BinOp::Same { "==" } else { "!=" };
        Err(format!(
            "{op} asks whether two values are the same object of a class, and {} is not a class: write {instead}",
            self.display(&ty)
        ))
    }

    fn arithmetic(&mut self, op: BinOp, l: &Ty, r: &Ty) -> Checked<Ty> {
        let bits = matches!(
            op,
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr
        );
        if matches!(op, BinOp::Shl | BinOp::Shr) {
            // How far to shift can be any integer.
            let int = self.fresh_int();
            if !self.unify(r, &int) {
                return Err(format!("{op} shifts by an integer, not a {}", self.display(r)));
            }
        } else {
            self.same(op, l, r)?;
        }
        if self.is_integer(l) {
            return Ok(self.resolve(l));
        }
        match (op, self.concrete(l)) {
            (_, Ty::Var(_)) => Err("cannot tell the type of the operands: add a type".into()),
            (_, ty) if bits => Err(format!("{op} works on integers, not {}", self.display(&ty))),
            (_, ty @ Ty::Float) => Ok(ty),
            (BinOp::Add, ty @ Ty::List(_)) if self.affine(&ty) => Err(format!(
                "cannot use + on {}, which would copy its resources: push them one by one",
                self.display(&ty)
            )),
            (BinOp::Add, ty @ (Ty::Str | Ty::List(_) | Ty::Bytes)) => Ok(ty),
            (_, ty) => Err(format!("cannot use {op} on {}", self.display(&ty))),
        }
    }

    /// `receiver.name(args)`: the method `name` of the receiver's type, or
    /// else the built-in `name` with the receiver first. On a value whose
    /// type is a type parameter, the method of a trait it must have.
    fn method_call(
        &mut self,
        call: &Expr,
        receiver: &At<Expr>,
        name: &Rc<str>,
        args: &Args,
        chosen: &RefCell<Callee>,
    ) -> Checked<Ty> {
        if let Some(interface) = asks_about(call)
            && !self.may_be_missing(interface)
        {
            return Err(format!(
                "available asks about an interface that a use optional line names, and {interface} is not one"
            ));
        }
        // `Counter.new(...)`: a type's name, not a value's.
        if let Expr::Var(ty_name) = &receiver.node
            && !self.is_value_name(ty_name)
            && (self.types.contains_key(ty_name) || BUILT_IN_TYPES.contains(&&**ty_name))
        {
            return self.static_call(call, ty_name, name, args, chosen);
        }
        let mut receiver_ty = self.expr(receiver)?;
        let mut resolved = self.concrete(&receiver_ty);
        // A Port has its own methods, and a U16's.
        let has = |ty: &Ty| type_key(ty).is_some_and(|key| self.is_method(&format!("{key}.{name}")));
        if let Some(base) = self.refined(&resolved)
            && !has(&resolved)
            && (has(base) || builtins::find(name).is_some())
        {
            (receiver_ty, resolved) = (base.clone(), base.clone());
        }
        if &**name == "drop" && self.affine(&receiver_ty) {
            return Err("drop runs by itself when the owner is done with it: drop(x) ends it early".into());
        }
        if let Some(key) = type_key(&resolved) {
            let method: Rc<str> = format!("{key}.{name}").into();
            // A static function is not a method: a built-in of its name
            // still is.
            let static_fn = self.globals.get(&method).is_some_and(|g| g.static_fn);
            if static_fn && builtins::find(name).is_none() {
                return Err(format!(
                    "{method} is a static function: call it on the type, like {key}.{name}(...)"
                ));
            }
            if !self.in_prelude && &*method == "Map.at" {
                return Err("Map's method at is its own: write m[key]".into());
            }
            if !self.in_prelude && COLLECTION_OWN.contains(&&*method) {
                return Err(format!(
                    "{key}'s method {name} is its own: use its others, like x.len()"
                ));
            }
            if !static_fn && let Some(scheme) = self.scheme_of(&method) {
                self.visible(&method)?;
                self.can_be_called(&method)?;
                let ty = self.instantiate(&scheme, &method);
                self.note_callee(call, &ty);
                self.note_type_args(scheme.params.len(), args);
                let owns = self.owns_of(&method);
                let slots = self.globals[&method].slots.clone();
                self.arrange(&method, &slots, args)?;
                let args = args.all();
                let ret = self.apply_method(&method, &ty, receiver, &receiver_ty, &args, &owns, &slots)?;
                *chosen.borrow_mut() = Callee::Method(method);
                return Ok(ret);
            }
        }
        if let Ty::Param(i) = resolved {
            let traits = self
                .bounds
                .get(i as usize)
                .cloned()
                .unwrap_or_else(|| Rc::from([]));
            let found: Vec<(Rc<str>, Scheme, Slots)> = traits
                .iter()
                .filter(|t| Auto::named(t).is_none())
                .filter_map(|t| {
                    let m = self.traits.get(t)?.methods.iter().find(|m| m.name == *name)?;
                    Some((t.clone(), m.scheme.clone(), m.slots.clone()))
                })
                .collect();
            match &found[..] {
                [] => {}
                [(trait_name, scheme, slots)] => {
                    self.use_type(trait_name);
                    let method = format!("{trait_name}.{name}");
                    let ty = self.instantiate_trait_method(scheme, &method);
                    self.note_callee(call, &ty);
                    self.arrange(&method, slots, args)?;
                    let ret =
                        self.apply_method(&method, &ty, receiver, &receiver_ty, &args.all(), &[], slots)?;
                    *chosen.borrow_mut() = Callee::Trait(name.clone());
                    return Ok(ret);
                }
                [(a, ..), (b, ..), ..] => {
                    return Err(format!(
                        "{name} is a method of both {a} and {b}: which one {} means is unclear",
                        self.display(&resolved)
                    ));
                }
            }
        }
        if let Some(builtin) = builtins::find(name) {
            if !builtin.method {
                return Err(format!(
                    "{name} is a function, not a method: write {}",
                    builtin.usage()
                ));
            }
            self.arrange(name, &builtins::slots(name), args)?;
            let args = &args.given;
            *chosen.borrow_mut() = Callee::Builtin;
            let mut tys = vec![receiver_ty];
            // What a list is given is likely one of its items.
            let item = match self.resolve(&tys[0]) {
                Ty::List(item) => Some(item),
                _ => None,
            };
            for (i, arg) in args.iter().enumerate() {
                let index = &**name == "insert" && i == 0;
                let ty = self.expr_for(arg, if index { Some(&Ty::Int) } else { item.as_deref() })?;
                tys.push(match &item {
                    Some(item) if self.resolve(item) == self.resolve(&ty) => ty,
                    _ => self.base(&ty),
                });
            }
            self.builtin_takes(name, &tys)?;
            let ty = (builtin.check)(self, &tys).map_err(|e| format!("{name}: {e}"))?;
            self.list_changes(name, receiver, &args.iter().collect::<Vec<_>>(), &tys)?;
            return Ok(ty);
        }
        if let Ty::Var(_) = resolved {
            return Err(format!(
                "cannot tell the type of this, for its .{name}(): add a type"
            ));
        }
        if let Ty::Param(_) = resolved {
            let param = self.display(&resolved);
            return Err(format!(
                "{param} has no method {name}: require a trait that has it, like <{param}: Show>"
            ));
        }
        match type_key(&resolved) {
            None => Err(format!("a {} has no methods", self.display(&receiver_ty))),
            Some(key) => {
                // map, filter, sum and the like are methods of Iter.
                let on_iter = self.globals.get(&*format!("Iter.{name}")).map(|g| {
                    let makes_iter =
                        matches!(&g.scheme.ty, Ty::Fn(_, ret, _) if matches!(&**ret, Ty::Iter(..)));
                    if makes_iter { ".to_list() for a list" } else { "" }
                });
                let hint = if let Some(then) = on_iter
                    && matches!(key, "List" | "Range" | "Str")
                {
                    let source = if key == "Str" { "s.chars()" } else { "xs.iter()" };
                    format!(": {name} is a method of Iter, so write {source}.{name}(...){then}")
                } else if let Some(pattern) = tested_with_is(key, name) {
                    format!(": write x is {pattern}")
                } else if self.kind_of(name) == Some(Kind::Fn) {
                    format!(": {name}(x) calls the function {name}")
                } else {
                    format!(": fn {key}.{name}(self) defines one")
                };
                Err(format!(
                    "{} has no method {name}{hint}",
                    self.display(&receiver_ty)
                ))
            }
        }
    }

    /// Whether the global `name` is a method, not a static function.
    fn is_method(&self, name: &str) -> bool {
        self.globals.get(name).is_some_and(|g| !g.static_fn)
    }

    /// Check a call of the method `method`, of type `ty`, on a
    /// `receiver_ty`, for its result.
    #[allow(clippy::too_many_arguments)]
    fn apply_method(
        &mut self,
        method: &str,
        ty: &Ty,
        receiver: &At<Expr>,
        receiver_ty: &Ty,
        args: &[&At<Expr>],
        owns: &[bool],
        slots: &Slots,
    ) -> Checked<Ty> {
        let Ty::Fn(params, ret, _) = ty else {
            return Err(format!("{method} is not a function"));
        };
        self.calls(ty, method)?;
        if params.len() != args.len() + 1 {
            let n = params.len() - 1;
            return Err(format!(
                "{method} takes {n} argument{}, not {}",
                if n == 1 { "" } else { "s" },
                args.len()
            ));
        }
        if !self.unify(receiver_ty, &params[0]) {
            return Err(format!(
                "{method} works on {}, not {}",
                self.display(&params[0]),
                self.display(receiver_ty)
            ));
        }
        let mut all = vec![receiver];
        all.extend(args);
        if owns.first() == Some(&true) {
            self.give(method, 0, &all, params)?;
        }
        for (i, (arg, param)) in args.iter().zip(params[1..].iter()).enumerate() {
            self.expect(arg, param, &argument(method, i, slots))?;
            if owns.get(i + 1) == Some(&true) {
                self.give(method, i + 1, &all, params)?;
            }
        }
        self.lent_once(method, &all, params)?;
        if COLLECTION_CHANGES.contains(&method) {
            self.list_may_change(receiver)?;
            // Set.remove says whether it did, and Map.remove what it held.
            if !method.ends_with(".remove") {
                self.not_lost(receiver, receiver_ty)?;
            }
            self.not_walked(receiver)?;
        }
        if let Some(i) = self.globals.get(method).and_then(|g| g.changes) {
            self.list_may_change(all[i])?;
        }
        Ok((**ret).clone())
    }

    /// Fail if the method `f` is another file's own.
    fn visible(&self, f: &str) -> Checked<()> {
        match self.private.get(f) {
            Some(lines) if !lines.contains(&self.pos.line) => Err(format!(
                "{f} is private to the file it is in: mark it pub there to call it here"
            )),
            _ => Ok(()),
        }
    }

    /// The call with `args` is of a function that was just instantiated, with
    /// `n` type arguments: note whether each is a resource.
    fn note_type_args(&mut self, n: usize, args: &Args) {
        if n == 0 {
            return;
        }
        let owns = args.resources.get_or_init(|| vec![Cell::default(); n].into());
        for (i, instance) in self.instances[self.instances.len() - n..].iter().enumerate() {
            self.type_args.push((instance.ty.clone(), owns.clone(), i));
        }
    }

    /// Fail if the function `name` calls an interface that may be missing
    /// here: it is one of its functions, or it `requires` it.
    fn can_be_called(&mut self, name: &str) -> Checked<()> {
        let own = match self.optional.get(name).cloned() {
            Some((interface, false)) => {
                if self.available.contains(&(interface.clone(), false)) {
                    return Ok(());
                }
                return Err(format!(
                    "{name} says why {interface} is missing, so it is for where that is known: put this in if !available {interface} {{ ... }}, or in the else of an if available {interface}"
                ));
            }
            own => own.map(|(interface, _)| interface),
        };
        let requires = self.globals.get(name).map(|g| g.requires.clone());
        for interface in own.iter().chain(requires.iter().flat_map(|r| r.iter())) {
            self.relied_on.insert(interface.clone());
            if !self.available.contains(&(interface.clone(), true)) {
                let why = match own {
                    Some(_) => "which may be missing (its use line says optional)",
                    None => "which it requires and which may be missing",
                };
                return Err(format!(
                    "{name} needs {interface}, {why}: put this in if available {interface} {{ ... }}, or in a function with requires available {interface}"
                ));
            }
        }
        Ok(())
    }

    /// Whether a `use optional` line names `interface`.
    fn may_be_missing(&self, interface: &str) -> bool {
        self.globals.contains_key(&*format!("{interface}.{AVAILABLE}"))
    }

    /// Check a condition, for what is known of interfaces if it holds, and
    /// what if it does not.
    fn condition(&mut self, cond: &At<Expr>) -> Checked<[Known; 2]> {
        self.expect(cond, &Ty::Bool, "the condition")?;
        Ok(known_after(cond))
    }

    /// Run `f` where `known` is known too.
    fn knowing<T>(&mut self, known: &Known, f: impl FnOnce(&mut Self) -> T) -> T {
        let outer = self.available.clone();
        self.available.extend(known.iter().cloned());
        let result = f(self);
        self.available = outer;
        result
    }

    /// `ty_name.name(args)`: the static function `fn Type.name(...)`.
    fn static_call(
        &mut self,
        call: &Expr,
        ty_name: &Rc<str>,
        name: &Rc<str>,
        args: &Args,
        chosen: &RefCell<Callee>,
    ) -> Checked<Ty> {
        let f: Rc<str> = format!("{ty_name}.{name}").into();
        match self.globals.get(&f) {
            Some(global) if global.static_fn => {}
            Some(_) => {
                return Err(format!(
                    "{f} is a method: call it on a {ty_name}, like x.{name}()"
                ));
            }
            None => {
                return Err(format!(
                    "{ty_name} has no static function {name}: fn {ty_name}.{name}(...) defines one"
                ));
            }
        }
        self.visible(&f)?;
        self.can_be_called(&f)?;
        let scheme = self.scheme_of(&f).expect("defined");
        let ty = self.instantiate(&scheme, &f);
        self.note_callee(call, &ty);
        self.note_type_args(scheme.params.len(), args);
        let owns = self.owns_of(&f);
        let slots = self.globals[&f].slots.clone();
        self.arrange(&f, &slots, args)?;
        let ret = self.call(Some(&f), &ty, &args.all(), &owns, &slots)?;
        *chosen.borrow_mut() = Callee::Static(f);
        Ok(ret)
    }

    /// Whether `name` is a local or a global: a value, not a type.
    fn is_value_name(&self, name: &str) -> bool {
        self.scopes.iter().any(|s| s.contains_key(name)) || self.globals.contains_key(name)
    }

    /// A call of the function named `name`: a variable, a global or a
    /// built-in.
    fn call_named(&mut self, call: &Expr, name: &Rc<str>, args: &Args) -> Checked<Ty> {
        let defined = self.scheme_of(name).is_some();
        let slots = match defined {
            true => self.slots_of(name),
            false => builtins::slots(name),
        };
        let known =
            defined || builtins::find(name).is_some() || builtins::is_place_form(name, args.given.len());
        if known {
            self.arrange(name, &slots, args)?;
        }
        let given = args;
        let args = &args.all()[..];
        if !defined && self.host_lines.contains(&self.pos.line) && **name == *crate::module::HOST {
            // `__host(import, args...)`: its type is the import's, which
            // the generated function around it declares.
            // Then which arguments the import takes for good, as bits.
            let index = args.first().ok_or("takes an import's index")?;
            self.expect(index, &Ty::Int, "the import's index")?;
            let Some(Expr::Int(owns, _)) = args.get(1).map(|a| &a.node) else {
                return Err("__host takes which arguments it owns second, as a number".into());
            };
            let owns = *owns as u64;
            for (i, arg) in args[2..].iter().enumerate() {
                let ty = self.expr(arg)?;
                if owns >> i.min(63) & 1 == 1 {
                    self.consume(arg, &ty)?;
                }
            }
            // An async import's call waits for it.
            if let Expr::Int(i, _) = &index.node
                && self.host_async.get(*i as usize) == Some(&true)
            {
                self.suspends_here("an async import")?;
            }
            return Ok(self.fresh());
        }
        // take(x.file) and replace(x.file, new): change a place, giving
        // back what it held, which may be a resource.
        if !defined && builtins::is_place_form(name, args.len()) {
            let ty = self.changeable_place(name, args[0])?;
            if &**name == "take" {
                let item = self.fresh();
                if collection(&self.resolve(&ty)).is_none() && !self.unify(&ty, &Ty::option(item)) {
                    return Err(format!(
                        "take leaves None or an empty list, so it works on an Option, a list, Bytes, a Map or a Set, not on a {}: replace(x, new) works on anything",
                        self.display(&ty)
                    ));
                }
            } else {
                self.expect(args[1], &ty, "the new value")?;
                if let Some(path) = place_path(args[0]) {
                    self.not_shared(&show_path(&path), args[1], &ty, true)?;
                }
                self.consume_to(Dest::Change, args[1], &ty)?;
                // The new value is worked out after the place's object, and
                // must not move it: replace(x, eat(x)).
                if let Some((root, _)) = place_path(args[0])
                    && self.local_at(&root).is_some()
                {
                    self.var(&root)?;
                }
            }
            if let Some(path) = place_path(args[0]) {
                self.new_in_place(&path);
            }
            return Ok(ty);
        }
        if !defined && let Some(builtin) = builtins::find(name) {
            if builtin.method {
                return Err(format!("{name} is a method: write {}", builtin.usage()));
            }
            // A literal converted is of the type it is converted to:
            // `u64(0xffff_ffff_ffff_ffff)`.
            let converts_to = Width::ALL
                .into_iter()
                .find(|w| w.name().eq_ignore_ascii_case(name));
            let mut tys = Vec::new();
            for arg in args {
                tys.push(match (converts_to, &arg.node) {
                    (Some(width), Expr::Int(..)) => {
                        self.expect(arg, &width.ty(), "the argument")?;
                        width.ty()
                    }
                    _ => {
                        let ty = self.expr(arg)?;
                        self.base(&ty)
                    }
                });
            }
            self.builtin_takes(name, &tys)?;
            let ty = (builtin.check)(self, &tys).map_err(|e| format!("{name}: {e}"))?;
            if &**name == "drop" {
                self.consume(args[0], &tys[0])?;
            }
            return Ok(ty);
        }
        let first = self.instances.len();
        let ty = self.var(name).map_err(|e| {
            if self.kind_of(name).is_none() && builtins::find(name).is_none() {
                format!("no function named {name}{}", self.as_a_case(name))
            } else {
                e
            }
        })?;
        self.note_callee(call, &ty);
        self.note_type_args(self.instances.len() - first, given);
        let owns = self.owns_of(name);
        self.call(Some(name), &ty, args, &owns, &slots)
    }

    /// Fail if a resource is passed to a built-in that would keep or copy
    /// it: only print, str and drop take one, and len, push, insert and pop a
    /// list of them.
    fn builtin_takes(&self, name: &str, tys: &[Ty]) -> Checked<()> {
        if tys.iter().any(|ty| matches!(self.resolve(ty), Ty::Iter(..))) {
            return Err(format!(
                "{name} cannot take an Iter: use its items, like it.to_list()"
            ));
        }
        if matches!(name, "print" | "str" | "drop") {
            return Ok(());
        }
        if matches!(name, "len" | "push" | "insert" | "pop")
            && tys
                .first()
                .is_some_and(|ty| matches!(self.resolve(ty), Ty::List(_) | Ty::Var(_)))
        {
            return Ok(());
        }
        match tys.iter().find(|ty| self.affine(ty)) {
            Some(ty) => Err(format!("{name} cannot take a resource ({})", self.display(ty))),
            None => Ok(()),
        }
    }

    /// `push`, `insert` and `pop` change the list of resources at `list`,
    /// which so cannot be lent to a match arm; the first two move their
    /// item in. `args` are all the arguments but the list, and `tys` the
    /// types of all, the list's first.
    fn list_changes(&mut self, name: &str, list: &At<Expr>, args: &[&At<Expr>], tys: &[Ty]) -> Checked<()> {
        if builtins::changes(name) {
            self.list_may_change(list)?;
            // pop's item is a use of its own.
            if name != "pop" {
                self.not_lost(list, &tys[0])?;
            }
        }
        if !matches!(name, "push" | "insert" | "pop") {
            return Ok(());
        }
        if self.affine(&tys[0]) {
            self.not_global_list(list)?;
        }
        self.not_lent_place(place_path(list), "changed")?;
        self.not_walked(list)?;
        if let Some(i) = builtins::item_of(name) {
            self.consume_to(Dest::Change, args[i - 1], &tys[i])?;
            self.not_into_itself(list)?;
        }
        Ok(())
    }

    /// A function cannot change a global list of resources: code that
    /// called it may be lent one of its items.
    fn not_global_list(&self, list: &Expr) -> Checked<()> {
        match self.global_resource(list) {
            Some(root) if !self.fns.is_empty() => Err(format!(
                "{root} is a global, which the session keeps: a function cannot change the resources in it"
            )),
            _ => Ok(()),
        }
    }

    /// The class's field that `list` is (or is an item in), if it is in an
    /// object that is not in a place, like `find(id).lines`, and whether
    /// the field is a var.
    fn object_field(&self, list: &Expr) -> Option<(Rc<str>, bool)> {
        let mut at = list;
        while let Expr::Index(base, _) = at {
            at = base;
        }
        let Expr::Field(_, field) = at else {
            return None;
        };
        let var = self.object_fields.get(&(at as *const Expr))?;
        Some((field.clone(), *var))
    }

    /// Fail if nothing keeps the list that `list`, of type `ty`, gives:
    /// its changes would be lost.
    fn not_lost(&mut self, list: &Expr, ty: &Ty) -> Checked<()> {
        let Some(kind) = collection(&self.resolve(ty)).filter(|_| !self.affine(ty)) else {
            return Ok(());
        };
        if self.object_field(list).is_some() {
            return Ok(());
        }
        let Some((root, fields)) = place_path(list) else {
            return Err(format!(
                "nothing keeps the {0} this changes, so the change is lost: change it where it is kept, or name it first (var x = ...)",
                kind.noun()
            ));
        };
        if fields.iter().all(|f| &**f == "[]")
            && let Some(local) = self.scopes.iter_mut().rev().find_map(|s| s.get_mut(&*root))
        {
            local.only_changed += 1;
        }
        Ok(())
    }

    /// Fail unless the list (or Bytes) at `list` may change: one held by
    /// a `var`, or by a class's `var` field. A `let` means the list in it
    /// never changes, through that name or any other. A list that is not
    /// in a place (made just now) may change.
    fn list_may_change(&mut self, list: &Expr) -> Checked<()> {
        if let Some(error) = self.list_frozen(list)? {
            return Err(error);
        }
        self.names_differ(list)?;
        // Where an item changes in place, the list has to have it alone.
        let mut at = list;
        while let Expr::Index(base, _) = at {
            base.uses().changes.set(true);
            at = base;
        }
        if let Some((root, path)) = place_path(list)
            && path.iter().all(|f| &**f == "[]")
            && matches!(self.kind_of(&root), Some(Kind::Var))
        {
            self.note_change(&root);
        }
        Ok(())
    }

    /// The class with an `invariant` whose field holds the list at `list`,
    /// if this is not the code of a method of that object.
    fn ruled_around(&mut self, list: &Expr) -> Checked<Option<Rc<str>>> {
        match list {
            Expr::Index(base, _) => self.ruled_around(base),
            Expr::Field(base, _) if !self.checked_at_end(base) => {
                let ty = self.expr(base)?;
                Ok(self.ruled(&ty))
            }
            _ => Ok(None),
        }
    }

    /// Why the list (or Bytes) at `list` cannot change, if it cannot: what
    /// holds it is not a var, an own parameter or a class's var field.
    /// A value that is not a place is new, so it can.
    fn list_frozen(&mut self, list: &Expr) -> Checked<Option<String>> {
        let Some((root, path)) = place_path(list) else {
            return Ok(match self.object_field(list) {
                Some((field, false)) => Some(format!(
                    "the field {field} is not a var, so what it holds cannot change: declare it var {field}"
                )),
                _ => None,
            });
        };
        if let Some(class) = self.ruled_around(list)? {
            return Ok(Some(format!(
                "{class} has an invariant, so only its own methods change what is in its {}: add one that does this",
                path.iter().rfind(|f| &***f != "[]").map_or("fields", |f| f)
            )));
        }
        let Some(last) = path.iter().rposition(|f| &**f != "[]") else {
            let kind = self.kind_at(&root);
            if self
                .local_at(&root)
                .is_some_and(|(_, local)| local.own || local.changes)
            {
                return Ok(None);
            }
            return Ok(match self.kind_of(&root) {
                Some(Kind::Var) | None => None,
                Some(_) => Some(format!(
                    "{root} is not a var, so the {} in it cannot change: define it with var {root} = ..., take it with own, or change a copy: var copy = {}",
                    kind.noun(),
                    kind.copy(&root)
                )),
            });
        };
        // The type of what holds the field that holds the list.
        let mut ty = match self.local_at(&root) {
            Some((_, local)) => local.ty.clone(),
            None => match self.globals.get(&root) {
                Some(global) => global.scheme.ty.clone(),
                None => return Ok(None),
            },
        };
        for field in &path[..last] {
            ty = match &**field {
                "[]" => match self.resolve(&ty) {
                    Ty::List(item) => (*item).clone(),
                    ty => match map_types(&ty) {
                        Some((_, value)) => value,
                        None => return Ok(None),
                    },
                },
                _ => self.field_of(&ty, field)?,
            };
        }
        let field = &path[last];
        let held = self.field_of(&ty, field)?;
        let held = collection(&self.resolve(&held)).map_or("list", Collection::noun);
        let holder = self.resolve(&ty);
        let info = match &holder {
            Ty::Named(name, _) => self.type_info(name),
            _ => None,
        };
        Ok(match info {
            Some(info) if info.class && info.vars.contains(field) => None,
            Some(info) if info.class => Some(format!(
                "the field {field} is not a var, so the {held} in it cannot change: declare it var {field}"
            )),
            _ if matches!(holder, Ty::Tuple(_)) => Some(format!(
                "a tuple's parts do not change, so neither does the {held} in .{field}: build a new tuple with a new {held}"
            )),
            _ => Some(format!(
                "a record's fields do not change, so neither does the {held} in .{field}: build a new record with a new {held}"
            )),
        })
    }

    /// What kind of collection the variable `root` holds.
    fn kind_at(&self, root: &str) -> Collection {
        let ty = match self.local_at(root) {
            Some((_, local)) => Some(&local.ty),
            None => self.globals.get(root).map(|g| &g.scheme.ty),
        };
        ty.and_then(|ty| collection(&self.resolve(ty)))
            .unwrap_or(Collection::List)
    }

    /// Fail if what was just moved into `place` was what holds it: a
    /// resource would hold itself, and never be dropped.
    fn not_into_itself(&self, place: &Expr) -> Checked<()> {
        let Some((root, _)) = place_path(place) else {
            return Ok(());
        };
        match self.local_at(&root) {
            Some((depth, _)) if self.moved.get(&(depth, root.clone())).is_some_and(|m| m.gone) => Err(
                format!("{root} is moved into a place inside itself: a resource cannot hold itself"),
            ),
            _ => Ok(()),
        }
    }

    fn call(
        &mut self,
        name: Option<&str>,
        ty: &Ty,
        args: &[&At<Expr>],
        owns: &[bool],
        slots: &Slots,
    ) -> Checked<Ty> {
        let ty = match self.concrete(ty) {
            Ty::Var(v) => {
                let params: Vec<Ty> = args.iter().map(|_| self.fresh()).collect();
                let ret = self.fresh();
                let ty = Ty::func_eff(params, ret, Eff::Node(self.effects.fresh()));
                self.unify(&Ty::Var(v), &ty);
                ty
            }
            ty => ty,
        };
        let name = name.unwrap_or("this function");
        let Ty::Fn(params, ret, _) = &ty else {
            return Err(format!("{name} is a {}, not a function", self.display(&ty)));
        };
        let (params, ret) = (params.clone(), ret.clone());
        self.calls(&ty, name)?;
        if params.len() != args.len() {
            return Err(format!(
                "{name} takes {} argument{}, not {}",
                params.len(),
                if params.len() == 1 { "" } else { "s" },
                args.len()
            ));
        }
        for (i, (arg, param)) in args.iter().zip(params.iter()).enumerate() {
            self.expect(arg, param, &argument(name, i, slots))?;
            if owns.get(i) == Some(&true) {
                self.give(name, i, args, &params)?;
            }
        }
        self.lent_once(name, args, &params)?;
        Ok((*ret).clone())
    }
}

/// `ty` with each function type's effect replaced by `map`'s.
fn map_effects_with(ty: &Ty, map: &mut dyn FnMut(&Eff) -> Eff) -> Ty {
    match ty {
        Ty::List(item) => Ty::list(map_effects_with(item, map)),
        Ty::Iter(item, eff) => Ty::iter_eff(map_effects_with(item, map), map(eff)),
        Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| map_effects_with(p, map)).collect()),
        Ty::Fn(params, ret, eff) => {
            let params = params.iter().map(|p| map_effects_with(p, map)).collect();
            let ret = map_effects_with(ret, map);
            Ty::func_eff(params, ret, map(eff))
        }
        Ty::Named(name, args) => Ty::Named(
            name.clone(),
            args.iter().map(|a| map_effects_with(a, map)).collect(),
        ),
        ty => ty.clone(),
    }
}

/// `ty` with each type parameter replaced by its type in `with`.
pub fn replace_params(ty: &Ty, with: &[Ty]) -> Ty {
    match ty {
        Ty::Param(i) => with[*i as usize].clone(),
        Ty::List(item) => Ty::list(replace_params(item, with)),
        Ty::Iter(item, eff) => Ty::iter_eff(replace_params(item, with), eff.clone()),
        Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| replace_params(p, with)).collect()),
        Ty::Fn(params, ret, eff) => Ty::func_eff(
            params.iter().map(|p| replace_params(p, with)).collect(),
            replace_params(ret, with),
            eff.clone(),
        ),
        Ty::Named(name, args) => Ty::Named(
            name.clone(),
            args.iter().map(|a| replace_params(a, with)).collect(),
        ),
        ty => ty.clone(),
    }
}

/// The pattern to test for with `is`, for a method that Rust's `Option` or
/// `Result` has for that.
fn tested_with_is(key: &str, method: &str) -> Option<&'static str> {
    match (key, method) {
        ("Option", "is_some") => Some("Some(_)"),
        ("Option", "is_none") => Some("None"),
        ("Result", "is_ok") => Some("Ok(_)"),
        ("Result", "is_err") => Some("Err(_)"),
        _ => None,
    }
}

/// The name methods of `ty` go under: `List` for `List<Int>`. Tuples,
/// functions, unknowns and type parameters have none.
/// Fail if the method `key.method` would hide a built-in method: a
/// built-in type's methods do not take a built-in's name, so `xs.len()`
/// always means the built-in, whatever is defined later.
fn hides_built_in(key: &str, method: &str) -> Checked<()> {
    match builtins::find(method) {
        Some(builtin) if builtin.method && BUILT_IN_TYPES.contains(&key) => Err(format!(
            "{method} is a built-in method ({}): {key} cannot have one of its own, so pick another name",
            builtin.usage()
        )),
        _ => Ok(()),
    }
}

pub fn type_key(ty: &Ty) -> Option<&str> {
    Some(match ty {
        Ty::Nil => "Nil",
        Ty::Bool => "Bool",
        Ty::Int => "Int",
        Ty::Sized(width) => width.name(),
        Ty::Bytes => "Bytes",
        Ty::Float => "Float",
        Ty::Char => "Char",
        Ty::Str => "Str",
        Ty::Range => "Range",
        Ty::List(_) => "List",
        Ty::Iter(..) => "Iter",
        Ty::Named(name, _) => name,
        Ty::Tuple(_) | Ty::Fn(..) | Ty::Var(_) | Ty::Param(_) | Ty::Writer => return None,
    })
}

/// The names of `fields`: `x, y`.
fn names_of<T>(fields: &[(Rc<str>, T)]) -> String {
    let names: Vec<&str> = fields.iter().map(|(f, _)| &**f).collect();
    names.join(", ")
}

/// What calls name the parameter `name`: `_x` is an `x` the function does
/// not use, which is not theirs to know.
fn called(name: &Rc<str>) -> Rc<str> {
    match name.strip_prefix('_') {
        Some(used) if !used.is_empty() => used.into(),
        _ => name.clone(),
    }
}

/// The error for code that reads `_`, or assigns it.
pub(crate) const UNNAMED: &str =
    "_ is no name: it drops a value on purpose, so give the value a name to use it";

/// Whether a function's parameter `own` has the name `wanted` that its
/// trait or contract gives it.
pub(crate) fn same_param(wanted: &str, own: &str) -> bool {
    own == wanted || own.strip_prefix('_') == Some(wanted)
}

/// That the default of `name` is no constant.
fn not_constant(name: &str) -> String {
    format!(
        "the default of {name} is not a constant: a literal, an enum's case, or a list, tuple or record of them"
    )
}

/// What to call argument `i` of `f` in an error: by its name if calls have
/// to give it, or else by its place.
fn argument(f: &str, i: usize, slots: &Slots) -> String {
    match slots.as_ref().and_then(|slots| slots.get(i)) {
        Some(slot) if slot.named() => format!("the argument {} of {f}", slot.name),
        _ => format!("argument {} of {f}", i + 1),
    }
}

/// Those of the fields `def` that are not in `given`, if any: `x, y`.
fn left_out<'a, T: 'a, U>(
    def: &[(Rc<str>, U)],
    given: impl IntoIterator<Item = &'a (Rc<str>, T), IntoIter: Clone>,
) -> Option<String> {
    let given = given.into_iter();
    let missing: Vec<&str> = def
        .iter()
        .filter(|(f, _)| !given.clone().any(|(g, _)| f == g))
        .map(|(f, _)| &**f)
        .collect();
    (!missing.is_empty()).then(|| missing.join(", "))
}

/// A pattern of `name` with the pattern `found` for each of its `fields`,
/// leaving out those that match anything: `Rect { filled: true, .. }`.
fn missing_fields(name: &str, fields: &[(Rc<str>, Ty)], found: &[String]) -> String {
    let mut parts: Vec<String> = fields
        .iter()
        .zip(found)
        .filter(|(_, value)| *value != "_")
        .map(|((field, _), value)| format!("{field}: {value}"))
        .collect();
    if parts.len() < fields.len() {
        parts.push("..".into());
    }
    match parts.is_empty() {
        true => format!("{name} {{}}"),
        false => format!("{name} {{ {} }}", parts.join(", ")),
    }
}

/// A part of a value: what it is, and what is wanted of it, as far as that
/// is known.
#[derive(Clone)]
struct Part {
    ty: Ty,
    wanted: Ty,
}

/// That the enum (or not one) `owner` has no case `case`.
fn no_case(owner: &str, case: &str, info: &TypeInfo) -> String {
    match &info.body {
        Body::Enum(cases) => {
            let cases: Vec<&str> = cases.iter().map(|(c, _)| &**c).collect();
            format!("{owner} has no case {case} (its cases: {})", cases.join(", "))
        }
        Body::Record(_) | Body::Refined(_) => format!("{owner} is no enum, so it has no case {case}"),
    }
}

/// Whether `expr` is the object that the method it is in is called on.
pub fn is_self(expr: &Expr) -> bool {
    matches!(expr, Expr::Var(name) if &**name == "self")
}

/// How to write a case of the enum `name`, as an example.
fn case_of(name: &str, body: &Body) -> String {
    match body {
        Body::Enum(cases) => format!("{}.{}", own_name(name), cases.first().map_or("Case", |(c, _)| c)),
        Body::Record(_) | Body::Refined(_) => name.into(),
    }
}

fn no_field<T>(name: &str, field: &str, fields: &[(Rc<str>, T)]) -> String {
    format!("{name} has no field {field} (its fields: {})", names_of(fields))
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Whether `block` ends by calling `todo`, which stops the program.
fn ends_in_todo(block: &Block) -> bool {
    matches!(
        block.stmts.last().map(|stmt| &stmt.kind),
        Some(StmtKind::Expr(At { node: Expr::Call(f, ..), .. })) if matches!(&f.node, Expr::Var(name) if &**name == "todo")
    )
}

/// The names a `let` or `fn` statement defines.
fn defined_names(stmt: &StmtKind) -> Vec<&Rc<str>> {
    match stmt {
        StmtKind::Let(name, ..) => vec![name],
        StmtKind::Unpack(pattern, _) | StmtKind::LetElse(At { node: pattern, .. }, ..) => pattern.names(),
        StmtKind::Fn(def) => def.name.iter().collect(),
        _ => Vec::new(),
    }
}

/// Why an `if let` or a `let ... else` may not have a pattern that always
/// fits.
const NO_ELSE: &str = "there is no else to go to: use a plain let";

/// What is known of interfaces: that one is there, or (false) that it is
/// missing.
type Known = BTreeSet<(Rc<str>, bool)>;

/// What is known of interfaces if the condition `cond` holds, and what if it
/// does not.
fn known_after(cond: &Expr) -> [Known; 2] {
    if let Some(interface) = asks_about(cond) {
        return [true, false].map(|there| Known::from([(interface.clone(), there)]));
    }
    match cond {
        Expr::Unary(UnOp::Not, cond) => {
            let [holds, fails] = known_after(cond);
            [fails, holds]
        }
        // Both hold, or it is not known which failed; and the reverse.
        Expr::And(left, right) => {
            let ([mut holds, left], [right, fails]) = (known_after(left), known_after(right));
            holds.extend(right);
            [holds, &left & &fails]
        }
        Expr::Or(left, right) => {
            let ([left, mut fails], [holds, right]) = (known_after(left), known_after(right));
            fails.extend(right);
            [&left & &holds, fails]
        }
        _ => [Known::new(), Known::new()],
    }
}

/// The variable that `expr` reads from: `f` in `f`, `f.a` and `f.a.b`.
fn root_var(expr: &Expr) -> Option<&Rc<str>> {
    match expr {
        Expr::Var(name) => Some(name),
        Expr::Field(base, _) => root_var(base),
        _ => None,
    }
}

/// `name` is used after the move at `pos`.
fn moved_error(name: &str, pos: Pos) -> String {
    format!(
        "{name} was moved on line {}, so it cannot be used after that",
        pos.line
    )
}

/// Why the generic function `f`, used as `how` and not called by its own
/// name, cannot take a resource there.
fn not_called(f: &str, how: Use) -> Rc<str> {
    match how {
        Use::Trait => "it is a trait's method, and those cannot (not yet)".into(),
        _ => format!("only a call gives it one, so call it in a function: fn(x) {{ {f}(x) }}").into(),
    }
}

fn lent_error(name: &str) -> String {
    format!("{name} is lent to this function, which cannot keep it or give it away: take it with own {name}")
}

/// The list (or other collection) at `shown`, in `root`, is lent, so it
/// cannot be kept.
fn lent_list_error(shown: &str, root: &str, lender: Lender, kind: Collection, arg: &str) -> String {
    let copy = kind.copy(arg);
    match lender {
        Lender::Caller => format!(
            "{shown} is lent to this function, so the {} cannot go where it could change: take it with own {root}, or give a copy: {copy}",
            kind.noun()
        ),
        Lender::Loop => {
            format!("{root} is an item of a list, so it cannot go where it could change: give a copy: {copy}")
        }
    }
}

/// Whether `expr` takes a value from its place: `take(x.f)`,
/// `replace(x.f, new)`, `xs.pop()` or `m.remove(key)`.
fn takes_out(expr: &Expr) -> bool {
    match expr {
        Expr::Call(callee, args, ..) => {
            matches!(&callee.node, Expr::Var(name) if builtins::is_place_form(name, args.given.len()))
        }
        Expr::Method(_, name, ..) => matches!(&**name, "pop" | "remove"),
        _ => false,
    }
}

/// What to show as the argument of a copy of the list at `path`: the
/// place, unless it is an item of a list (its index is not known here).
fn copy_arg(path: &Path) -> String {
    if path.1.iter().any(|f| &**f == "[]") {
        "...".into()
    } else {
        show_path(path)
    }
}

/// A place as a variable and the fields under it: `p.a.b`.
type Path = (Rc<str>, Vec<Rc<str>>);

/// The places (and `x?`s) `expr` may give as its value: itself, or the last lines
/// of its block, its if's branches or its match's arms. Not those in a
/// name its block or arm defines, which is gone when `expr` is done (and
/// checked there).
fn tails(expr: &At<Expr>) -> Vec<&At<Expr>> {
    match &expr.node {
        Expr::Var(_) | Expr::Field(..) | Expr::Index(..) | Expr::Try(_) => vec![expr],
        Expr::Await(inner) => tails(inner),
        Expr::Block(block) => block_tails(block),
        Expr::If(_, then, other) => {
            let mut all = block_tails(then);
            if let Some(other) = other {
                all.extend(tails(other));
            }
            all
        }
        Expr::Match(_, arms, _) => arms
            .iter()
            .flat_map(|arm| outside(tails(&arm.body), &arm.pattern.names()))
            .collect(),
        _ => Vec::new(),
    }
}

/// What a pattern of integers takes, as a range.
fn numbers(pattern: &Pattern) -> Option<RangePattern> {
    match pattern {
        Pattern::Int(n) => Some(RangePattern {
            chars: false,
            start: Some(*n),
            end: Some(*n),
            included: true,
        }),
        // An ASCII character, of a U8.
        Pattern::Char(c) => numbers(&Pattern::Int(u32::from(*c).into())),
        Pattern::Range(range) => Some(*range),
        _ => None,
    }
}

/// Whether `pattern` has a range written with `..` that has an end.
fn leaves_out(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Range(range) => !range.included && range.end.is_some(),
        Pattern::Or(parts) | Pattern::Tuple(parts) => parts.iter().any(leaves_out),
        Pattern::Case(_, Some(inner)) => leaves_out(inner),
        Pattern::Fields(pattern) => pattern.fields.iter().any(|(_, p)| leaves_out(p)),
        _ => false,
    }
}

/// Whether one value can fit both `a` and `b`, of one type.
fn overlap(a: &Pattern, b: &Pattern) -> bool {
    match (a, b) {
        (Pattern::Or(either), other) | (other, Pattern::Or(either)) => {
            either.iter().any(|p| overlap(p, other))
        }
        (Pattern::Any | Pattern::Bind(_), _) | (_, Pattern::Any | Pattern::Bind(_)) => true,
        (Pattern::Tuple(a), Pattern::Tuple(b)) => a.iter().zip(b).all(|(a, b)| overlap(a, b)),
        (Pattern::Case(a, None), Pattern::Case(b, None)) => a.name == b.name,
        (Pattern::Case(a, Some(p)), Pattern::Case(b, Some(q))) => a.name == b.name && overlap(p, q),
        (Pattern::Fields(a), Pattern::Fields(b)) => {
            a.name.own() == b.name.own() && a.fields.iter().all(|(field, p)| overlap(p, b.field(field)))
        }
        (Pattern::Str(a), Pattern::Str(b)) => a == b,
        (Pattern::Bool(a), Pattern::Bool(b)) => a == b,
        (a, b) => match (numbers(a), numbers(b)) {
            (Some(a), Some(b)) => {
                let before = |a: RangePattern, b: RangePattern| {
                    a.last().zip(b.start).is_some_and(|(last, start)| last < start)
                };
                !before(a, b) && !before(b, a)
            }
            _ => false,
        },
    }
}

/// Call `f` with each range in `a` that is written with `..` and ends just
/// before where a number or a range in `b` starts, and with the one number
/// between them. They are for the same part of the value (`place`, and in
/// it), and its other parts can fit both.
fn adjacent(a: &Pattern, b: &Pattern, place: &str, f: &mut impl FnMut(String, RangePattern, i128)) {
    match (a, b) {
        (Pattern::Or(either), b) => either.iter().for_each(|a| adjacent(a, b, place, f)),
        (a, Pattern::Or(either)) => either.iter().for_each(|b| adjacent(a, b, place, f)),
        (Pattern::Tuple(a), Pattern::Tuple(b)) => {
            let fits = |i: usize| overlap(&a[i], &b[i]);
            for i in 0..a.len() {
                if (0..a.len()).all(|other| other == i || fits(other)) {
                    adjacent(&a[i], &b[i], &format!("{place}.{i}"), f);
                }
            }
        }
        (Pattern::Case(case, Some(a)), Pattern::Case(other, Some(b))) if case.name == other.name => {
            adjacent(a, b, &format!("{place}.{}", case.name), f);
        }
        (Pattern::Fields(a), Pattern::Fields(b)) if a.name.own() == b.name.own() => {
            for (field, p) in &a.fields {
                let mut others = a.fields.iter().filter(|(other, _)| other != field);
                if others.all(|(other, p)| overlap(p, b.field(other))) {
                    adjacent(p, b.field(field), &format!("{place}.{}.{field}", a.name.own()), f);
                }
            }
        }
        (Pattern::Range(range), b) if !range.included => {
            if let (Some(end), Some(next)) = (range.end, numbers(b))
                && next.start == Some(end + 1)
            {
                f(place.into(), *range, end);
            }
        }
        _ => {}
    }
}

/// Call `f` with each number and range of numbers in `pattern`, and which
/// part of the value matched it is for (`place`, or in it). With `any`,
/// also with the parts where it takes anything, and no range.
fn taken(pattern: &Pattern, place: &str, any: bool, f: &mut impl FnMut(&str, Option<RangePattern>)) {
    match pattern {
        Pattern::Or(either) => either.iter().for_each(|p| taken(p, place, any, f)),
        Pattern::Tuple(parts) => {
            for (i, part) in parts.iter().enumerate() {
                taken(part, &format!("{place}.{i}"), any, f);
            }
        }
        Pattern::Case(case, Some(inner)) => taken(inner, &format!("{place}.{}", case.name), any, f),
        Pattern::Fields(FieldsPattern { name, fields, rest }) => {
            let name = name.own();
            for (field, inner) in fields {
                taken(inner, &format!("{place}.{name}.{field}"), any, f);
            }
            if any && *rest {
                f(&format!("{place}.{name}"), None);
            }
        }
        Pattern::Any | Pattern::Bind(_) if any => f(place, None),
        pattern => {
            if let Some(range) = numbers(pattern) {
                f(place, Some(range));
            }
        }
    }
}

/// Call `f` with each pattern between `|`s in `pattern`, or with
/// `pattern` itself.
fn each_of<'a>(pattern: &'a Pattern, f: &mut impl FnMut(&'a Pattern)) {
    match pattern {
        Pattern::Or(either) => either.iter().for_each(|p| each_of(p, f)),
        pattern => f(pattern),
    }
}

/// The `places` that are not in a variable of `names`.
fn outside<'a>(places: Vec<&'a At<Expr>>, names: &[&Rc<str>]) -> Vec<&'a At<Expr>> {
    let inside = |place: &&At<Expr>| place_path(place).is_some_and(|(root, _)| names.contains(&&root));
    places.into_iter().filter(|place| !inside(place)).collect()
}

fn block_tails(block: &Block) -> Vec<&At<Expr>> {
    match block.stmts.last().map(|stmt| &stmt.kind) {
        Some(StmtKind::Expr(expr)) => {
            let names: Vec<&Rc<str>> = block
                .stmts
                .iter()
                .flat_map(|stmt| defined_names(&stmt.kind))
                .collect();
            outside(tails(expr), &names)
        }
        _ => Vec::new(),
    }
}

/// The place `expr` names, if it is one: `p`, `p.a`, `p.a.b`.
fn place_path(expr: &Expr) -> Option<Path> {
    match expr {
        Expr::Var(name) => Some((name.clone(), Vec::new())),
        Expr::Field(base, field) => {
            let (root, mut fields) = place_path(base)?;
            fields.push(field.clone());
            Some((root, fields))
        }
        // Any item of a list, as one place.
        Expr::Index(base, _) => {
            let (root, mut fields) = place_path(base)?;
            fields.push("[]".into());
            Some((root, fields))
        }
        _ => None,
    }
}

/// Whether one place is the other or inside it.
fn overlaps(a: &Path, b: &Path) -> bool {
    a.0 == b.0 && a.1.iter().zip(&b.1).all(|(x, y)| x == y)
}

fn show_path(path: &Path) -> String {
    // As its file writes it, as messages say what to write.
    let mut out = own_name(&path.0).to_string();
    for field in &path.1 {
        match &**field {
            "[]" => out.push_str("[_]"),
            field => {
                out.push('.');
                out.push_str(field);
            }
        }
    }
    out
}

/// Whether `ty` is or holds an `Iter`.
fn iter_in(ty: &Ty) -> bool {
    match ty {
        Ty::Iter(..) => true,
        ty => iter_inside(ty),
    }
}

/// Whether `ty` holds an `Iter` inside it (an `Iter` of an `Iter` too).
fn iter_inside(ty: &Ty) -> bool {
    match ty {
        Ty::List(item) | Ty::Iter(item, _) => iter_in(item),
        Ty::Tuple(parts) => parts.iter().any(iter_in),
        Ty::Fn(params, ret, _) => params.iter().any(iter_in) || iter_in(ret),
        Ty::Named(_, args) => args.iter().any(iter_in),
        _ => false,
    }
}

/// Whether the type `te` names `Iter`.
fn names_iter(te: &TypeExpr) -> bool {
    match te {
        TypeExpr::Named(name, args) => &**name == "Iter" || args.iter().any(names_iter),
        TypeExpr::Fn(params, ret) => params.iter().any(names_iter) || ret.as_deref().is_some_and(names_iter),
        TypeExpr::Tuple(parts) => parts.iter().any(names_iter),
    }
}

/// Whether `def`'s signature names `Iter`.
pub fn mentions_iter(def: &FnDef) -> bool {
    let names = names_iter;
    def.receiver.as_ref().is_some_and(names)
        || def.params.iter().any(|p| p.ty.as_ref().is_some_and(names))
        || def.ret.as_ref().is_some_and(names)
}

/// The records and enums `ty` names, anywhere in it.
fn named_in(ty: &Ty, out: &mut Vec<Rc<str>>) {
    match ty {
        Ty::List(item) | Ty::Iter(item, _) => named_in(item, out),
        Ty::Tuple(parts) => parts.iter().for_each(|p| named_in(p, out)),
        Ty::Fn(params, ret, _) => {
            params.iter().for_each(|p| named_in(p, out));
            named_in(ret, out);
        }
        Ty::Named(name, args) => {
            out.push(name.clone());
            args.iter().for_each(|a| named_in(a, out));
        }
        _ => {}
    }
}

/// Add the type parameters that `ty` holds to `out`.
fn params_in(ty: &Ty, out: &mut Vec<u32>) {
    match ty {
        Ty::Param(i) => out.push(*i),
        Ty::List(item) | Ty::Iter(item, _) => params_in(item, out),
        Ty::Tuple(parts) | Ty::Named(_, parts) => parts.iter().for_each(|p| params_in(p, out)),
        _ => {}
    }
}

/// Whether `ty` holds a type parameter.
fn has_any_param(ty: &Ty) -> bool {
    match ty {
        Ty::Param(_) => true,
        Ty::List(item) | Ty::Iter(item, _) => has_any_param(item),
        Ty::Tuple(parts) | Ty::Named(_, parts) => parts.iter().any(has_any_param),
        Ty::Fn(params, ret, _) => has_any_param(ret) || params.iter().any(has_any_param),
        _ => false,
    }
}

/// Why `Name { ..base }` cannot be made: it would copy a resource.
fn copied_resource(name: &str) -> String {
    format!("..x copies the rest of x's fields, and a resource is not copied: give {name} every field")
}

/// Whether `name` says on purpose that it is not used: `_` or `_x`.
fn is_ignored(name: &str) -> bool {
    name.starts_with('_')
}

/// A short name for the expression `expr` in an error: `save(...)`.
fn describe(expr: &Expr) -> String {
    match expr {
        Expr::Call(callee, ..) => match &callee.node {
            Expr::Var(name) => format!("{name}(...)"),
            _ => "this call".into(),
        },
        Expr::Method(_, name, ..) => format!(".{name}(...)"),
        Expr::Await(inner) => format!("await {}", describe(inner)),
        _ => "this".into(),
    }
}

/// Whether a value of type `ty` holds nothing to drop by mistake: `Nil`,
/// or lists and tuples of it, like what `at_once` gives for functions
/// that give nothing.
fn holds_nothing(ty: &Ty) -> bool {
    match ty {
        Ty::Nil => true,
        Ty::List(item) => holds_nothing(item),
        Ty::Tuple(items) => items.iter().all(holds_nothing),
        _ => false,
    }
}
