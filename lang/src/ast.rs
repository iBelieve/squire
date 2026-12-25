//! The syntax tree the parser builds and the interpreter walks.

pub use crate::lexer::Pos;
use crate::types::{Ty, Width};
use std::cell::Cell;
use std::fmt;
use std::ops::Deref;
use std::rc::Rc;

/// A node of the tree and where it is: where an error about it points.
/// For most expressions that is where they start; for an operator
/// (`a + b`, `!a`, `x?`, `xs[i]`) it is the operator, and for `x.f` and
/// `x.f(args)` it is the name `f`. It derefs to the node, so code that
/// does not need the place can take `&Expr`.
#[derive(Debug)]
pub struct At<T> {
    pub pos: Pos,
    pub node: T,
    /// What the checker found out about it, once it has checked.
    pub note: Option<Box<Note>>,
}

/// What the checker found out about an expression.
#[derive(Debug, Default)]
pub struct Note {
    /// Its place among all those the checker wrote, by which the code generator
    /// knows it (`lang/parser/compiling.sq`).
    pub number: u32,
    /// Its type. Inside a generic function it can hold [`Ty::Param`]s.
    pub ty: Option<Ty>,
    /// For a call of a function or a method by name: its type at this call.
    pub callee: Option<Ty>,
    /// For the value of `x op= value`: the type of `x`, as a shift's may differ.
    pub target: Option<Ty>,
    /// For a `while true` with no `break`, that nothing after it runs.
    pub endless: bool,
    /// Whether it is a second name for the list it gives.
    pub share: Share,
    /// Whether an item of that list changes where it is: `xs` in `xs[0].push(1)`.
    pub changes: bool,
    /// Whether it is the list of a `let` name that never goes on to
    /// anything that keeps it (other than a call the name is lent to).
    pub only_read: bool,
    /// Whether the resources in its value, if it holds any, are lent: the
    /// value counts as a use of each, which dropping it ends.
    pub lent: bool,
    /// Whether it only names what is lent so: taking it adds the use.
    pub borrows: bool,
}

/// How much of a second name for a list an expression is. Two names
/// share the items until code changes one of them: that one gets items of
/// its own first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Share {
    /// None: whatever held the list is done with it.
    #[default]
    No,
    /// One if the list comes out of a value that something else may hold
    /// too, like `Some(xs)`. The list knows, when the code is compiled.
    IfHeld,
    /// One: the list goes on where it is.
    Yes,
}

impl<T> At<T> {
    pub fn new(pos: Pos, node: T) -> At<T> {
        At {
            pos,
            node,
            note: None,
        }
    }

    /// How the expression shares the list it gives.
    pub fn share(&self) -> Share {
        self.note.as_ref().map_or(Share::No, |note| note.share)
    }

    /// Whether an item of the list changes where it is.
    pub fn changes(&self) -> bool {
        self.note.as_ref().is_some_and(|note| note.changes)
    }

    /// Whether the resources in its value are lent.
    pub fn is_lent(&self) -> bool {
        self.note.as_ref().is_some_and(|note| note.lent)
    }

    /// Whether it only names what is lent.
    pub fn borrows(&self) -> bool {
        self.note.as_ref().is_some_and(|note| note.borrows)
    }

    /// The type of a checked expression.
    pub fn ty(&self) -> &Ty {
        self.known_ty().expect("the checker has seen it")
    }

    /// Its type, if it is checked.
    pub fn known_ty(&self) -> Option<&Ty> {
        self.note.as_ref()?.ty.as_ref()
    }

    /// For a call of a function by name, the type of that at this call.
    pub fn callee_ty(&self) -> Option<&Ty> {
        self.note.as_ref()?.callee.as_ref()
    }
}

impl At<Expr> {
    /// If this is the item of a list that is to change where it is, as
    /// `xs[0][i]` in `xs[0][i].push(1)`: `xs`, and the indexes after it.
    pub fn steps(&self) -> Option<(&At<Expr>, Vec<&At<Expr>>)> {
        let mut indexes = Vec::new();
        let mut at = self;
        while let Expr::Index(base, index) = &at.node
            && base.changes()
        {
            indexes.push(&**index);
            at = base;
        }
        indexes.reverse();
        (!indexes.is_empty()).then_some((at, indexes))
    }

    /// Whether evaluating this only reads: no code of the program runs,
    /// and no list gets a second name.
    pub fn only_reads(&self) -> bool {
        self.share() == Share::No
            && match &self.node {
                Expr::Nil
                | Expr::Bool(_)
                | Expr::Int(..)
                | Expr::Float(_)
                | Expr::Char(..)
                | Expr::Str(_)
                | Expr::Var(_)
                | Expr::Case(_) => true,
                Expr::Binary(_, a, b) | Expr::Index(a, b) => a.only_reads() && b.only_reads(),
                Expr::Field(base, _) => base.only_reads(),
                _ => false,
            }
    }
}

/// Whether a list on the way to an item that changes, which `indexes` lead
/// to ([`At::steps`]), may get a second name after its items became its own:
/// as an index is worked out, or one of `args`. Then code finds the item
/// once more, by the same indexes, just before the change.
pub fn shares_late(indexes: &[&At<Expr>], args: &[&At<Expr>]) -> bool {
    !indexes.iter().chain(args).all(|expr| expr.only_reads())
}

/// Whether `arg`, one of `args`, is an item that changes, on such a way.
pub fn changes_late(arg: &At<Expr>, args: &[&At<Expr>]) -> bool {
    arg.steps()
        .is_some_and(|(_, indexes)| shares_late(&indexes, args))
}

impl<T> Deref for At<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.node
    }
}

#[derive(Debug)]
pub enum Expr {
    Nil,
    Bool(bool),
    /// An integer: `-1`, `0xff`. Its type comes from where it is used, so
    /// the checker says it (`Int` unless something says otherwise).
    Int(i128, Width),
    Float(f64),
    /// `'a'`, and whether it is a `U8`, not a `Char`, as the checker says where
    /// a `U8` is wanted.
    Char(char, bool),
    Str(Rc<str>),
    /// `[a, b]`, and whether its items are resources (the checker says).
    List(Vec<At<Expr>>, Owns),
    Var(Rc<str>),
    /// An enum's case: `.Folder`, `Kind.Folder` or `None`. One that holds a
    /// value is what a [`Expr::Call`] calls: `Some(1)`.
    Case(Box<CaseName>),
    Unary(UnOp, Box<At<Expr>>),
    /// `await f(x)`: the calls in it may suspend. The checker requires it
    /// exactly where they can; it changes nothing when the code runs.
    Await(Box<At<Expr>>),
    /// `start f(x)`: run the call as a task of its own. The [`Expr::Call`]
    /// inside calls a function literal that makes the call, with what that
    /// keeps for it.
    Start(Box<At<Expr>>),
    Binary(BinOp, Box<At<Expr>>, Box<At<Expr>>),
    And(Box<At<Expr>>, Box<At<Expr>>),
    Or(Box<At<Expr>>, Box<At<Expr>>),
    Range(Box<At<Expr>>, Box<At<Expr>>),
    /// `f(args)`. Calling a type's name, `Counter(args)`, runs its static
    /// function `new`: the checker notes its global name (`Counter.new`).
    Call(Box<At<Expr>>, Box<Args>, Option<Rc<str>>),
    /// `x.f(args)`: the method `f` of `x`'s type (`fn Type.f(self, ...)`),
    /// or else the built-in `f(x, args)`; or `Type.f(args)`, a static
    /// function (`fn Type.f(...)`, no self). The checker notes which, so
    /// that the code runs what it was checked against.
    Method(Box<At<Expr>>, Rc<str>, Box<Args>, Callee),
    Index(Box<At<Expr>>, Box<At<Expr>>),
    Block(Block),
    /// The code of a function that has an `ensures`, after which the rest of
    /// its body runs: a `return` in it gives this its value.
    Body(Block),
    /// `defer { .. }` (the second), and the function's code after it (the first), as a
    /// [`Expr::Body`]: the second runs once that ends, also if its task is
    /// stopped.
    Defer(Rc<Block>, Rc<Block>),
    If(Box<At<Expr>>, Block, Option<Box<At<Expr>>>),
    /// An `if` that has an `else` and several conditions, of which some name
    /// things. The first is an if in an if for each condition, which has a
    /// [`StmtKind::ToElse`] where its condition is false: that goes on with
    /// the second.
    IfAll(Box<At<Expr>>, Box<At<Expr>>),
    While(Box<At<Expr>>, Rc<Block>),
    /// `while let pattern = value { ... }`: works out the value each time
    /// round, and ends the first time it does not fit the pattern.
    WhileLet(Box<At<Pattern>>, Box<At<Expr>>, Rc<Block>),
    /// `for name in items { ... }`. For a loop over a Stream, the checker
    /// adds the `while let` it is, which has the same body.
    For(Rc<str>, Box<At<Expr>>, Rc<Block>, Option<Box<At<Expr>>>),
    Fn(Rc<FnDef>),
    /// `"a {x} b"`.
    Interp(Vec<Piece>),
    /// `Name { field: value, ..base }`, a record or a case with named fields,
    /// and the fields left out that have defaults, with those (the checker
    /// fills them in).
    Record(Maker, Fields, Option<Box<At<Expr>>>, Option<Box<Filled>>),
    /// `x.field`.
    Field(Box<At<Expr>>, Rc<str>),
    Match(Box<At<Expr>>, Vec<Arm>, Form),
    /// `x?`: the value in a `Some` or `Ok`, or return the `None` or `Err`.
    Try(Box<At<Expr>>),
    /// `(a, b)`: a tuple, of two or more values.
    Tuple(Vec<At<Expr>>),
}

/// An enum's case, as code names it.
///
/// `Kind.Folder` says which enum's it is, and so does `None`, as only the
/// prelude's enums have cases that need no dot. `.Folder` leaves it to the
/// checker, which notes what it finds.
#[derive(Debug, Clone)]
pub struct CaseName {
    /// As the code writes it, for errors.
    pub shown: Rc<str>,
    /// Its own name: `Folder`.
    pub name: Rc<str>,
    /// The enum, if the code says.
    pub owner: Option<Rc<str>>,
    /// The enum's name and its own, `Kind.Folder`: what its values are
    /// called as the interpreter runs.
    full: Rc<str>,
}

impl CaseName {
    /// `.name`.
    pub fn implied(name: Rc<str>) -> Box<CaseName> {
        let shown: Rc<str> = format!(".{name}").into();
        Box::new(CaseName {
            full: shown.clone(),
            shown,
            name,
            owner: None,
        })
    }

    /// The case `name` of `owner`, written `shown`.
    pub fn of(owner: Rc<str>, name: Rc<str>, shown: Rc<str>) -> Box<CaseName> {
        Box::new(CaseName {
            full: format!("{owner}.{name}").into(),
            shown,
            name,
            owner: Some(owner),
        })
    }

    /// Note that it is `owner`'s.
    pub fn note(&mut self, owner: &str) {
        self.full = format!("{owner}.{}", self.name).into();
    }

    /// `Kind.Folder`, once it is checked.
    pub fn full(&self) -> Rc<str> {
        self.full.clone()
    }

    /// Another, with nothing of what the checker noted.
    fn fresh(&self) -> Box<CaseName> {
        match &self.owner {
            Some(owner) => CaseName::of(owner.clone(), self.name.clone(), self.shown.clone()),
            None => CaseName::implied(self.name.clone()),
        }
    }

    /// Whether `other` is the same case. (Of the same type, that is; one
    /// that does not say of which enum could be any's.)
    fn same(&self, other: &CaseName) -> bool {
        let owners = self.owner.as_ref().zip(other.owner.as_ref());
        self.name == other.name && owners.is_none_or(|(a, b)| a == b)
    }
}

impl fmt::Display for CaseName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown)
    }
}

/// What the `Name` of `Name { ... }` is.
#[derive(Debug, Clone)]
pub enum Maker {
    Record(Rc<str>),
    Case(Box<CaseName>),
}

impl Maker {
    /// The record's name, or the case's own: what tells two apart of one
    /// type.
    pub fn own(&self) -> &Rc<str> {
        match self {
            Maker::Record(name) => name,
            Maker::Case(case) => &case.name,
        }
    }
}

impl fmt::Display for Maker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Maker::Record(name) => f.write_str(name),
            Maker::Case(case) => case.fmt(f),
        }
    }
}

/// How a [`Expr::Match`] is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// `match value { ... }`.
    Match,
    /// `if let pattern = value { ... }`: an arm for the pattern, and a `_`
    /// arm that does nothing.
    IfLet,
    /// `if let pattern = value { ... } else ...`: the `_` arm is what comes
    /// after the `else`.
    IfLetElse,
    /// `ensures pattern => condition`: the `_` arm is `true`.
    Ensures,
    /// `value is pattern`: an arm for the pattern that gives true, and a `_`
    /// arm that gives false. It only looks at the value.
    Is,
}

/// Values for a record's fields, by name.
pub type Fields = Vec<(Rc<str>, At<Expr>)>;

/// What the checker fills in where a record, class or resource is made.
#[derive(Debug, Default)]
pub struct Filled {
    /// The fields left out, with their defaults.
    pub defaults: Fields,
    /// For a generic resource, whether each of its type arguments is a
    /// resource.
    pub resources: TypeArgs,
}

impl Filled {
    /// The fields left out of `filled`'s, if the checker filled any in.
    pub fn defaults(filled: &Option<Box<Filled>>) -> &[(Rc<str>, At<Expr>)] {
        filled.as_ref().map_or(&[], |filled| &filled.defaults)
    }
}

/// The bit of the type parameter `i` in [`Owns`]. Only the first 64 can stand
/// for a resource: the checker refuses one for others, which have no bit.
pub fn param_bit(i: usize) -> u64 {
    1u64.checked_shl(i as u32).unwrap_or(0)
}

/// Whether each type argument of a call is a resource.
pub type TypeArgs = Vec<Owns>;

/// Whether a type written in a function is a resource, or holds one: in a
/// generic function, that can depend on its type arguments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Owns {
    /// Whatever they are.
    pub always: bool,
    /// If any of these type parameters (as bits) stands for one.
    pub params: u64,
}

/// Those of `args` (as bits) that are resources, in a call where the type
/// parameters `resources` are.
pub fn resource_args(args: &[Owns], resources: u64) -> u64 {
    args.iter()
        .enumerate()
        .filter(|(_, owns)| owns.given(resources))
        .fold(0, |bits, (i, _)| bits | param_bit(i))
}

impl Owns {
    /// Whether it does in a call where the type parameters `resources` (as
    /// bits) stand for resources.
    pub fn given(self, resources: u64) -> bool {
        self.always || self.params & resources != 0
    }
}

/// A call's arguments: `(url, body, headers: hs)`. They come in the order of
/// the parameters, named or not, so they run in the order they are written.
#[derive(Debug, Default)]
pub struct Args {
    /// Those written, in order.
    pub given: Vec<At<Expr>>,
    /// The parameter each of them names, and where, if it does.
    pub names: Vec<Option<At<Rc<str>>>>,
    /// Those that name none and are just a variable: its name, as the file
    /// has it (not as the whole package does). It names the parameter of
    /// that name.
    pub variables: Vec<Option<Rc<str>>>,
    /// The defaults of the parameters it leaves out, each with its place
    /// among all the arguments (the checker fills them in).
    pub defaults: Vec<(usize, At<Expr>)>,
    /// If it calls a generic function by name: whether each of its type
    /// arguments is a resource (the checker says).
    pub resources: TypeArgs,
}

impl Args {
    /// `(a, b)`: arguments that name no parameters.
    pub fn plain(given: Vec<At<Expr>>) -> Box<Args> {
        let names = given.iter().map(|_| None).collect();
        Args::new(given, names)
    }

    /// Arguments, and the parameters they name.
    pub fn new(given: Vec<At<Expr>>, names: Vec<Option<At<Rc<str>>>>) -> Box<Args> {
        let variable = |(e, name): (&At<Expr>, &Option<_>)| match &e.node {
            Expr::Var(of) if name.is_none() => Some(of.clone()),
            _ => None,
        };
        Box::new(Args {
            variables: given.iter().zip(&names).map(variable).collect(),
            names,
            given,
            defaults: Vec::new(),
            resources: Vec::new(),
        })
    }

    /// The type parameters (as bits) of the function it calls that stand
    /// for resources, in a call where those in `resources` do.
    pub fn resources(&self, resources: u64) -> u64 {
        resource_args(&self.resources, resources)
    }

    /// Whether any names its parameter.
    pub fn named(&self) -> bool {
        self.names.iter().any(Option::is_some)
    }

    /// Every argument the function gets, in the order of its parameters:
    /// those given, and the defaults of those left out.
    pub fn all(&self) -> Vec<&At<Expr>> {
        let mut all: Vec<&At<Expr>> = self.given.iter().collect();
        for (at, value) in &self.defaults {
            all.insert(*at, value);
        }
        all
    }
}

/// What `x.f(args)` calls, as the checker chose it.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Callee {
    /// The built-in `f`, with `x` first.
    #[default]
    Builtin,
    /// The method with this global name (`Point.norm`), with `x` as self.
    Method(Rc<str>),
    /// The static function with this global name (`Counter.new`): `x` is
    /// its type, not a value, and is not passed.
    Static(Rc<str>),
    /// A trait's method `f`, on a value whose type is a type parameter
    /// (`x: T` where `T: Show`): the method of the type `x` turns out to
    /// have when the code runs.
    Trait(Rc<str>),
    /// `Side.cases()`: a list of the cases of the enum with this name, which
    /// all hold nothing. `x` is the enum, as for a static function.
    Cases(Rc<str>),
    /// `side.index()`: where the case `x` is in that list.
    CaseIndex,
}

/// A piece of an interpolated string.
#[derive(Debug)]
pub enum Piece {
    Text(Rc<str>),
    Code(At<Expr>),
}

/// `pattern => body` or `pattern if guard => body`, in a match.
#[derive(Debug)]
pub struct Arm {
    pub pattern: Pattern,
    /// Asked once the pattern fits: if it is false, the next arm is tried.
    pub guard: Option<At<Expr>>,
    pub body: At<Expr>,
    /// Where its pattern starts.
    pub pos: Pos,
}

#[derive(Debug)]
pub enum Pattern {
    /// `_`: anything.
    Any,
    /// `name`: anything, named.
    Bind(Rc<str>),
    /// An integer, of whatever integer type is matched.
    Int(i128),
    /// A character, of a `Char` or a `U8`.
    Char(char),
    /// `1..5`, `1..=5`, `1..`, `'a'..='z'` and the like.
    Range(RangePattern),
    Str(Rc<str>),
    Bool(bool),
    /// `OFFER`: the value of a const. Only in code that is not checked: the
    /// checker puts the value in its place.
    Const(Rc<str>),
    /// `.Case` or `.Case(pattern)`.
    Case(Box<CaseName>, Option<Box<Pattern>>),
    /// `Point { x, y: 0, .. }`: a record's fields, or those of a case with
    /// named fields.
    Fields(FieldsPattern),
    /// `(a, b)`: a tuple's parts.
    Tuple(Vec<Pattern>),
    /// `a | b`: what fits any of these, two or more, tried in order. Each
    /// names the same things, of the same types.
    Or(Vec<Pattern>),
}

/// A range of integers, or of characters (by their numbers), in a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangePattern {
    /// Whether its ends are characters.
    pub chars: bool,
    /// Where it starts: `None` for the least value.
    pub start: Option<i128>,
    /// Where it ends: `None` for the greatest value.
    pub end: Option<i128>,
    /// Whether it includes its end: written `..=`, not `..`.
    pub included: bool,
}

impl RangePattern {
    /// The last value in it, if it has an end.
    pub fn last(&self) -> Option<i128> {
        self.end.map(|end| if self.included { end } else { end - 1 })
    }

    pub fn contains(&self, n: i128) -> bool {
        self.start.is_none_or(|start| start <= n) && self.last().is_none_or(|last| n <= last)
    }
}

impl fmt::Display for RangePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let chars = self.chars;
        let end =
            |f: &mut fmt::Formatter<'_>, n: Option<i128>| match (n, n.and_then(|n| char::from_u32(n as u32)))
            {
                (None, _) => Ok(()),
                (_, Some(c)) if chars => write!(f, "{c:?}"),
                (Some(n), _) => write!(f, "{n}"),
            };
        end(f, self.start)?;
        f.write_str(if self.included { "..=" } else { ".." })?;
        end(f, self.end)
    }
}

/// `Name { field: pattern, ... }`, in a pattern.
#[derive(Debug)]
pub struct FieldsPattern {
    /// The record's or the case's name.
    pub name: Maker,
    /// The fields it names, as written: `x` alone is `x: x`.
    pub fields: Vec<(Rc<str>, Pattern)>,
    /// Whether it ends in `..`: it leaves out some fields.
    pub rest: bool,
}

impl FieldsPattern {
    /// The pattern for `field`: `_` if it leaves it out.
    pub fn field(&self, field: &str) -> &Pattern {
        const ANY: &Pattern = &Pattern::Any;
        self.fields
            .iter()
            .find(|(f, _)| **f == *field)
            .map_or(ANY, |(_, p)| p)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// `&`, `|`, `^`: on integers, bit by bit.
    BitAnd,
    BitOr,
    BitXor,
    /// `<<`, `>>`: bits shifted out are dropped; `>>` keeps the sign of a
    /// signed integer.
    Shl,
    Shr,
    /// `a === b`, `a !== b`: whether they are one object of a class.
    Same,
    NotSame,
}

impl BinOp {
    /// Whether it fails for some integers: if what it gives does not fit, to
    /// divide by 0, or to shift by more bits than there are.
    pub fn can_fail(self) -> bool {
        use BinOp::*;
        matches!(self, Add | Sub | Mul | Div | Rem | Shl | Shr)
    }
}

impl Expr {
    /// An integer literal, of a type to be inferred.
    pub fn int(n: i128) -> Expr {
        Expr::Int(n, Width::S64)
    }

    /// A character literal: a `Char`, unless the checker finds it is a byte.
    pub fn char(c: char) -> Expr {
        Expr::Char(c, false)
    }

    /// Another expression like this one, with nothing of what the checker
    /// noted in it, if it is a constant: a literal, an enum's case, or a
    /// list, tuple or record of them. `None` if it is not.
    pub fn constant(&self) -> Option<Expr> {
        let at = |e: &At<Expr>| Some(At::new(e.pos, e.node.constant()?));
        let all = |items: &[At<Expr>]| items.iter().map(at).collect::<Option<Vec<_>>>();
        Some(match self {
            Expr::Nil => Expr::Nil,
            Expr::Bool(b) => Expr::Bool(*b),
            Expr::Int(n, _) => Expr::int(*n),
            Expr::Float(x) => Expr::Float(*x),
            Expr::Char(c, _) => Expr::char(*c),
            Expr::Str(s) => Expr::Str(s.clone()),
            Expr::List(items, _) => Expr::List(all(items)?, Owns::default()),
            Expr::Tuple(items) => Expr::Tuple(all(items)?),
            Expr::Unary(UnOp::Neg, e) if matches!(e.node, Expr::Float(_)) => {
                Expr::Unary(UnOp::Neg, Box::new(at(e)?))
            }
            Expr::Case(case) => Expr::Case(case.fresh()),
            Expr::Call(callee, args, _) if matches!(callee.node, Expr::Case(_)) => {
                if args.named() {
                    return None;
                }
                let args = Args::plain(all(&args.given)?);
                Expr::Call(Box::new(at(callee)?), args, None)
            }
            Expr::Record(name, fields, None, _) => {
                let fields = fields.iter().map(|(f, e)| Some((f.clone(), at(e)?)));
                let name = match name {
                    Maker::Record(name) => Maker::Record(name.clone()),
                    Maker::Case(case) => Maker::Case(case.fresh()),
                };
                Expr::Record(name, fields.collect::<Option<_>>()?, None, None)
            }
            _ => return None,
        })
    }

    /// Whether this [`Expr::constant`] is the same as `other`, wherever
    /// each is.
    pub fn same_constant(&self, other: &Expr) -> bool {
        let all = |a: &[At<Expr>], b: &[At<Expr>]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same_constant(b))
        };
        match (self, other) {
            (Expr::Nil, Expr::Nil) => true,
            (Expr::Bool(a), Expr::Bool(b)) => a == b,
            (Expr::Int(a, _), Expr::Int(b, _)) => a == b,
            (Expr::Float(a), Expr::Float(b)) => a.to_bits() == b.to_bits(),
            (Expr::Char(a, _), Expr::Char(b, _)) => a == b,
            (Expr::Str(a), Expr::Str(b)) => a == b,
            (Expr::Case(a), Expr::Case(b)) => a.same(b),
            (Expr::List(a, _), Expr::List(b, _)) | (Expr::Tuple(a), Expr::Tuple(b)) => all(a, b),
            (Expr::Unary(a, x), Expr::Unary(b, y)) => a == b && x.same_constant(y),
            (Expr::Call(f, a, _), Expr::Call(g, b, _)) => f.same_constant(g) && all(&a.given, &b.given),
            (Expr::Record(a, x, ..), Expr::Record(b, y, ..)) => {
                let same = match (a, b) {
                    (Maker::Record(a), Maker::Record(b)) => a == b,
                    (Maker::Case(a), Maker::Case(b)) => a.same(b),
                    _ => false,
                };
                same && same_constants(x, y)
            }
            _ => false,
        }
    }
}

/// A constant expression, to show as code.
pub struct Constant<'a>(pub &'a Expr);

/// Whether two records' constant fields are the same, in the same order.
pub fn same_constants(a: &Fields, b: &Fields) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((f, x), (g, y))| f == g && x.same_constant(y))
}

/// A constant ([`Expr::constant`]) as Squire text: what the generated WIT
/// says an optional parameter's default is.
impl fmt::Display for Constant<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |f: &mut fmt::Formatter<'_>, items: &[At<Expr>]| {
            for (i, item) in items.iter().enumerate() {
                let sep = if i == 0 { "" } else { ", " };
                write!(f, "{sep}{}", Constant(item))?;
            }
            Ok(())
        };
        match self.0 {
            Expr::Nil => f.write_str("nil"),
            Expr::Bool(b) => write!(f, "{b}"),
            Expr::Int(n, _) => write!(f, "{n}"),
            Expr::Float(x) => {
                // Squire has no literals with an exponent.
                let text = crate::value::float_plain(*x);
                let point = if text.contains('.') { "" } else { ".0" };
                write!(f, "{text}{point}")
            }
            Expr::Char(c, _) => f.write_str(&crate::value::quote_char(*c)),
            Expr::Str(s) => {
                f.write_str("\"")?;
                for part in s.split_inclusive(['{', '}']) {
                    let text = part.strip_suffix(['{', '}']).unwrap_or(part);
                    let brace = &part[text.len()..];
                    let quoted = crate::value::quote(text);
                    write!(f, "{}{brace}{brace}", &quoted[1..quoted.len() - 1])?;
                }
                f.write_str("\"")
            }
            Expr::List(items, _) => {
                f.write_str("[")?;
                list(f, items)?;
                f.write_str("]")
            }
            Expr::Tuple(items) => {
                f.write_str("(")?;
                list(f, items)?;
                f.write_str(")")
            }
            Expr::Unary(_, e) => write!(f, "-{}", Constant(e)),
            Expr::Case(case) => case.fmt(f),
            Expr::Call(callee, args, _) => {
                write!(f, "{}(", Constant(callee))?;
                list(f, &args.given)?;
                f.write_str(")")
            }
            Expr::Record(name, fields, ..) => {
                write!(f, "{name} {{")?;
                for (i, (field, value)) in fields.iter().enumerate() {
                    let sep = if i == 0 { "" } else { "," };
                    write!(f, "{sep} {field}: {}", Constant(value))?;
                }
                f.write_str(" }")
            }
            _ => unreachable!("not a constant"),
        }
    }
}

impl fmt::Display for BinOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Same => "===",
            BinOp::NotSame => "!==",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::BitAnd => "&",
            BinOp::BitOr => "|",
            BinOp::BitXor => "^",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
        })
    }
}

/// Statements in braces. Its value is the last statement's, if that is an
/// expression, and nil otherwise.
#[derive(Debug, Default)]
pub struct Block {
    pub stmts: Vec<Stmt>,
}

/// A statement, where it starts and the line it ends on.
#[derive(Debug)]
pub struct Stmt {
    pub pos: Pos,
    pub end: u32,
    /// Whether it is marked `pub`: other files can use what it defines
    /// ([`crate::package`]).
    pub public: bool,
    /// Whether it runs as the program is built: a `const`, which is a
    /// [`StmtKind::Let`], or a `comptime assert`, a [`StmtKind::Expr`]
    /// ([`crate::comptime`]).
    pub comptime: bool,
    pub kind: StmtKind,
}

#[derive(Debug)]
pub enum StmtKind {
    /// `let name = value`, or `var name = value` (`mutable`), which can
    /// be assigned again.
    Let(Rc<str>, Option<TypeExpr>, At<Expr>, Mutable),
    /// `let (a, b) = value` or `let Point { x, y } = value`: a tuple or a
    /// record taken apart. The pattern is a [`Pattern::Tuple`] or a
    /// [`Pattern::Fields`] of names, `_`s, tuples and records, so it always
    /// fits.
    Unpack(Pattern, At<Expr>),
    /// `let Some(n) = value else { ... }`, inside a block: names what the
    /// pattern does for the rest of the block. If the value does not fit,
    /// runs the `else`, which leaves (it returns, breaks or continues).
    LetElse(At<Pattern>, At<Expr>, Block),
    /// `record`, `class`, `resource` or `enum`.
    Type(Rc<TypeDef>),
    /// `trait Name { ... }`.
    Trait(Rc<TraitDef>),
    /// `impl Trait for Type { ... }`.
    Impl(Rc<ImplDef>),
    /// `fn name(...) { ... }`.
    Fn(Rc<FnDef>),
    /// `target = value`, or `target op= value`.
    Assign(Target, Option<BinOp>, At<Expr>),
    Return(Option<At<Expr>>),
    /// `yield value`: in a function whose result is an `Iter`, the next
    /// item of the iterator it makes.
    Yield(At<Expr>),
    Break,
    Continue,
    /// Go to the `else` of the [`Expr::IfAll`] around it.
    ToElse,
    Expr(At<Expr>),
    /// A function's `requires` or `ensures`: it fails if that is not so.
    Contract(Box<Contract>),
    /// `test "name" { ... }`, at the top level: a unit test, its body an
    /// [`Expr::Block`]. It is checked with the program, but is no part of
    /// it: only [`crate::testing`] and the REPL run it.
    Test(Rc<str>, At<Expr>),
}

/// Whether a variable can be assigned: defined by `var`, not `let`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mutable(pub bool);

/// A type definition: `record Point { x: Int, y: Int }`,
/// `class Counter { name: Str, var count: Int }`,
/// `resource Log { conn: Conn, var lines: Int }`, or
/// `enum Shape { Circle(Float), Rect { width: Float, height: Float }, Empty }`.
#[derive(Debug)]
pub struct TypeDef {
    pub name: Rc<str>,
    /// Its type parameters: `T` in `record Box<T> { value: T }`.
    pub generics: Vec<Rc<str>>,
    /// The traits each type parameter must have: `record Map<K: Key, V>`.
    /// Every `Map<X, Y>` written or made needs `X: Key`, and a function
    /// that takes a `Map<K, V>` has `K: Key` without saying so.
    pub bounds: Vec<Vec<Rc<str>>>,
    pub body: TypeBody,
    /// The values of the fields that can be left out:
    /// `record Style { size: Int = 12 }`.
    pub defaults: Fields,
    pub source: Rc<str>,
    pub pos: Pos,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeBody {
    /// Its fields and their types.
    Record(Vec<(Rc<str>, TypeExpr)>),
    /// A class's fields, their types, and whether each is a `var`.
    Class(Vec<(Rc<str>, TypeExpr, Mutable)>),
    /// A resource's fields, as a class's.
    Resource(Vec<(Rc<str>, TypeExpr, Mutable)>),
    /// Its cases, and what each holds.
    Enum(Vec<(Rc<str>, Holds<TypeExpr>)>),
    /// `type Port = U16 where self != 0`: the type it is some of the values
    /// of. Its `where` is in the functions that make one (`crate::rules`).
    Refined(TypeExpr),
}

/// What an enum's case holds, by type.
#[derive(Debug, Clone, PartialEq)]
pub enum Holds<T> {
    /// `Empty`.
    Nothing,
    /// `Circle(Float)`.
    One(T),
    /// `Rect { width: Float, height: Float }`: fields of its own, as a
    /// record's.
    Fields(Vec<(Rc<str>, T)>),
}

impl<T> Holds<T> {
    /// The types it holds, in order.
    pub fn types(&self) -> impl Iterator<Item = &T> {
        let (one, fields) = match self {
            Holds::Nothing => (None, &[][..]),
            Holds::One(ty) => (Some(ty), &[][..]),
            Holds::Fields(fields) => (None, &fields[..]),
        };
        one.into_iter().chain(fields.iter().map(|(_, ty)| ty))
    }

    /// The same, each type changed by `f`, which can fail.
    pub fn try_map<U, E>(&self, mut f: impl FnMut(&T) -> Result<U, E>) -> Result<Holds<U>, E> {
        Ok(match self {
            Holds::Nothing => Holds::Nothing,
            Holds::One(ty) => Holds::One(f(ty)?),
            Holds::Fields(fields) => Holds::Fields(
                fields
                    .iter()
                    .map(|(name, ty)| Ok((name.clone(), f(ty)?)))
                    .collect::<Result<_, E>>()?,
            ),
        })
    }

    /// The same, each type changed by `f`.
    pub fn map<U>(&self, mut f: impl FnMut(&T) -> U) -> Holds<U> {
        let Ok(holds) = self.try_map(|ty| Ok::<U, std::convert::Infallible>(f(ty)));
        holds
    }
}

/// A trait: `trait Show { fn show(self) -> Str }`. Its methods are
/// [`FnDef`]s named `Show.show`, whose receiver is `Self`: the first type
/// parameter, bounded by the trait itself.
#[derive(Debug)]
pub struct TraitDef {
    pub name: Rc<str>,
    pub methods: Vec<TraitMethod>,
    pub source: Rc<str>,
    pub pos: Pos,
}

#[derive(Debug)]
pub struct TraitMethod {
    pub def: Rc<FnDef>,
    /// Whether it has a body: a default, for types whose impl leaves the
    /// method out.
    pub default: bool,
}

/// `impl<T: Show> Show for List<T> { fn show(self) -> Str { ... } }`.
/// Its methods are methods of the type, like `fn List<T>.show(self)`,
/// with the impl's type parameters first.
#[derive(Debug)]
pub struct ImplDef {
    pub trait_name: Rc<str>,
    /// The type parameters, and the traits each must have.
    pub generics: Vec<Rc<str>>,
    pub bounds: Vec<Vec<Rc<str>>>,
    /// The type, by name, and its arguments (each one of the impl's
    /// type parameters).
    pub target: Rc<str>,
    pub args: Vec<Rc<str>>,
    pub methods: Vec<Rc<FnDef>>,
    pub source: Rc<str>,
    pub pos: Pos,
}

impl ImplDef {
    /// `Show for List<T>`.
    pub fn title(&self) -> String {
        let mut text = format!("{} for {}", self.trait_name, self.target);
        if !self.args.is_empty() {
            text.push_str(&format!("<{}>", self.args.join(", ")));
        }
        text
    }
}

/// A `requires` or `ensures`, a statement of the body of its function.
#[derive(Debug)]
pub struct Contract {
    /// Whether it is an `ensures`.
    pub ensures: bool,
    /// The function, and what it says: `take requires n > 0`.
    pub title: Rc<str>,
    pub condition: At<Expr>,
    /// What to show the values of if it is false, by how each is written.
    pub shown: Vec<(Rc<str>, At<Expr>)>,
}

/// How much of a value a contract's failure shows, in bytes.
pub const MAX_SHOWN: usize = 200;

impl Contract {
    /// The parts of what its failure says: before each value shown, and
    /// after them all.
    pub fn failure(&self) -> (Vec<String>, &'static str) {
        let before = |(i, (name, _)): (usize, &(Rc<str>, _))| match i {
            0 => format!("{}, but {name} is ", self.title),
            _ => format!(" and {name} is "),
        };
        match self.shown[..] {
            [] => (vec![self.title.to_string()], ", but that is false"),
            _ => (self.shown.iter().enumerate().map(before).collect(), ""),
        }
    }
}

#[derive(Debug)]
pub enum Target {
    Var(Rc<str>),
    Index(At<Expr>, At<Expr>),
    /// `x.field`: a class's `var` field.
    Field(At<Expr>, Rc<str>),
}

/// The static function of an interface that says whether it is there, which
/// `available Clock` calls. No WIT name becomes it.
pub const AVAILABLE: &str = "__available";

/// The static function of an interface that says why it is not there.
pub const WHY_MISSING: &str = "why_missing";

/// A function: named by a `fn` statement, or a value (`fn(x) { ... }`).
#[derive(Debug)]
pub struct FnDef {
    /// Its name; a method's is `Type.name`.
    pub name: Option<Rc<str>>,
    /// A method's receiver, the type of `self`: `List<T>` in
    /// `fn List<T>.first(self) -> T`.
    pub receiver: Option<TypeExpr>,
    /// Type parameters: `fn first<T>(xs: List<T>) -> T`.
    pub generics: Vec<Rc<str>>,
    /// The traits each type parameter must have: `fn f<T: Show + Eq>`.
    pub bounds: Vec<Vec<Rc<str>>>,
    pub params: Vec<Param>,
    pub ret: Option<TypeExpr>,
    /// The parameters it treats alike, `symmetric(a, b)`: a call can give
    /// them in any order, so it need not name them.
    pub symmetric: Vec<Rc<str>>,
    /// The interfaces that have to be there to call it, `requires available Clock`,
    /// each one that a `use optional` line names.
    pub requires: Vec<At<Rc<str>>>,
    pub body: Block,
    /// The function's own source text, for `:show`.
    pub source: Rc<str>,
    /// Where it starts.
    pub pos: Pos,
    /// The built-in it stands for, if it was written as only its name:
    /// `u32` in `xs.iter().map(u32)`.
    pub builtin: Option<Rc<str>>,
    /// Its type, once it is checked.
    pub ty: Option<Ty>,
    /// Its type's byte layout gives it (`lang/parser/layout.sq`): it goes
    /// when the type is defined again.
    pub layout: bool,
    /// Whether it is a method that can change its object, whose class has
    /// `invariant`s: they are checked when it returns. The checker says so.
    pub keeps: Cell<bool>,
}

impl FnDef {
    /// How it prints: `fn add(a, b)`, `fn(x)`, or a built-in's name.
    pub fn shown(&self) -> String {
        if let Some(name) = &self.builtin {
            return name.to_string();
        }
        let params: Vec<&str> = self.params.iter().map(|p| &*p.name).collect();
        let params = params.join(", ");
        match &self.name {
            Some(name) => format!("fn {}({params})", crate::package::own_name(name)),
            None => format!("fn({params})"),
        }
    }

    /// Whether the Iter that a call of this makes only lends its items,
    /// which something else owns: `xs.iter()`, or an Iter made from that
    /// one. `is_resource` says which type parameters stand for resources in
    /// that call, and `lends` which arguments are Iters that lend theirs.
    /// The checker has the same rule (`lang/parser/lending.sq`), and sees to
    /// it that one Iter does not do both.
    pub fn lends(&self, is_resource: impl Fn(u32) -> bool, lends: impl Fn(usize) -> bool) -> bool {
        let Some(Ty::Fn(params, ret, _)) = &self.ty else {
            return false;
        };
        let Ty::Iter(item, _) = &**ret else {
            return false;
        };
        let mut made = Vec::new();
        crate::check::params_in(item, &mut made);
        made.retain(|i| is_resource(*i));
        !made.is_empty()
            && self
                .params
                .iter()
                .zip(params.iter())
                .enumerate()
                .any(|(at, (param, ty))| {
                    let is_lent = match ty {
                        Ty::Iter(..) => lends(at),
                        Ty::Fn(..) => false,
                        _ => !param.own,
                    };
                    let mut given = Vec::new();
                    crate::check::params_in(ty, &mut given);
                    is_lent && given.iter().any(|i| made.contains(i))
                })
    }

    /// Whether a call of this gives back items of the Iter that its
    /// parameter `at` is, as `find` does. If that Iter only lends them, the
    /// code of this has a loan of each, and what it gives is lent too.
    pub fn gives_items(&self, at: usize) -> bool {
        let Some(Ty::Fn(params, ret, _)) = &self.ty else {
            return false;
        };
        let Some(Ty::Iter(item, _)) = params.get(at) else {
            return false;
        };
        let (mut items, mut given) = (Vec::new(), Vec::new());
        crate::check::params_in(item, &mut items);
        crate::check::params_in(ret, &mut given);
        ret.shows_params() && given.iter().any(|i| items.contains(i))
    }

    /// The parameter beside parameter `i` that a call could swap with it
    /// and nothing would tell: another required one of the same type,
    /// unless `symmetric` says that swapping them changes nothing. A call
    /// names both.
    pub fn twin(&self, i: usize) -> Option<&Rc<str>> {
        let required = |p: &Param| p.default.is_none() && &*p.name != "self";
        let param = self.params.get(i).filter(|p| required(p))?;
        let before = i.checked_sub(1).and_then(|before| self.params.get(before));
        [self.params.get(i + 1), before]
            .into_iter()
            .flatten()
            .find(|other| {
                required(other)
                    && other.ty.is_some()
                    && other.ty == param.ty
                    && !(self.symmetric.contains(&other.name) && self.symmetric.contains(&param.name))
            })
            .map(|other| &other.name)
    }

    /// Whether it `requires` something of its arguments: whether some calls
    /// of it are wrong.
    pub fn checks_caller(&self) -> bool {
        self.body
            .stmts
            .iter()
            .map_while(|stmt| match &stmt.kind {
                StmtKind::Contract(contract) => Some(contract),
                _ => None,
            })
            .any(|contract| !contract.ensures)
    }

    /// A method's own name: `show` in `Point.show`.
    pub fn method_name(&self) -> &str {
        let name = self.name.as_deref().unwrap_or("");
        name.rsplit_once('.').map_or(name, |(_, m)| m)
    }

    /// Whether it is what the type `ty` comes with to check its rules
    /// (`crate::rules`).
    pub fn checks(&self, ty: &str) -> bool {
        self.name
            .as_deref()
            .and_then(|name| name.split_once('.'))
            .is_some_and(|(of, name)| of == ty && matches!(name, crate::rules::KEEPER | crate::rules::MAKER))
    }

    /// Whether the checker made it: a copy of a function with a comptime type
    /// parameter, for one type (`show for Point`), whose code is the function's.
    pub fn is_comptime_copy(&self) -> bool {
        self.name.as_deref().is_some_and(|name| name.contains(" for "))
    }

    /// Whether it comes with a type, to check its rules: no one wrote it.
    pub fn is_check(&self) -> bool {
        let unwritten = |p: &Param| p.name.contains(' ');
        self.method_name() == crate::rules::KEEPER || self.params.first().is_some_and(unwritten)
    }
}

#[derive(Debug)]
pub struct Param {
    pub name: Rc<str>,
    pub ty: Option<TypeExpr>,
    /// `own name: T`: the function takes the resource for good, rather
    /// than borrowing it for the call.
    pub own: bool,
    /// `headers: List<Header> = []`: a call can leave it out, and names it
    /// if it does not.
    pub default: Option<At<Expr>>,
    /// The function changes the Bytes it is lent, which so must be ones the
    /// caller can change. Only a layout's `write_to` does
    /// (`lang/parser/layout.sq`).
    pub changes: bool,
}

/// Whether a function's type is written `sync fn(...)`: one that cannot
/// suspend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsSync(pub bool);

/// A type as written: `Int`, `List<Str>`, `fn(Int) -> Bool`.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Named(Rc<str>, Vec<TypeExpr>),
    Fn(Vec<TypeExpr>, Option<Box<TypeExpr>>, IsSync),
    /// `(Int, Str)`.
    Tuple(Vec<TypeExpr>),
    /// `lent File`: a function's result.
    Lent(Box<TypeExpr>),
}

impl Pattern {
    /// The names it binds, in order (of an [`Pattern::Or`], as its first
    /// pattern has them).
    pub fn names(&self) -> Vec<&Rc<str>> {
        let mut out = Vec::new();
        self.collect_names(&mut out);
        out
    }

    fn collect_names<'a>(&'a self, out: &mut Vec<&'a Rc<str>>) {
        match self {
            Pattern::Bind(name) => out.push(name),
            Pattern::Case(_, Some(inner)) => inner.collect_names(out),
            Pattern::Tuple(parts) => parts.iter().for_each(|p| p.collect_names(out)),
            Pattern::Fields(FieldsPattern { fields, .. }) => {
                fields.iter().for_each(|(_, p)| p.collect_names(out));
            }
            Pattern::Or(either) => either[0].collect_names(out),
            _ => {}
        }
    }
}

/// What a `for` loop walks: with `for await`, what the [`Expr::Await`]
/// around it holds.
pub fn loop_head(iter: &At<Expr>) -> &At<Expr> {
    match &iter.node {
        Expr::Await(inner) => inner,
        _ => iter,
    }
}

/// The name, which no program can write, that a loop over a Stream gives
/// the Stream: `for await x in xs { ... }` is
/// `while let Some(x) = await LOOP_STREAM.next() { ... }`.
pub const LOOP_STREAM: &str = "(stream)";

/// The types of the items and of the error of the Stream that the function
/// `def` writes, if it does: its result is one, and it yields.
pub fn writes_stream(def: &FnDef) -> Option<(&TypeExpr, &TypeExpr)> {
    match &def.ret {
        Some(TypeExpr::Named(name, args)) if &**name == "Stream" && yields(&def.body) => match &args[..] {
            [item, error] => Some((item, error)),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `block` yields: has a `yield` of its own (not one in a
/// function inside it).
pub fn yields(block: &Block) -> bool {
    let mut found = false;
    walk(block, false, &mut |node, _| {
        if let Node::Stmt(StmtKind::Yield(_)) = node {
            found = true;
        }
    });
    found
}

/// The global functions `block` calls by name, in functions inside it
/// too, as the checker chose them (a name may also be a local's).
pub fn calls(block: &Block) -> Vec<Rc<str>> {
    let mut out = Vec::new();
    walk(block, true, &mut |node, _| match node {
        Node::Expr(Expr::Call(callee, _, new)) => match (&callee.node, new) {
            (_, Some(f)) => out.push(f.clone()),
            (Expr::Var(name), None) => out.push(name.clone()),
            _ => {}
        },
        Node::Expr(Expr::Method(_, _, _, Callee::Method(f) | Callee::Static(f))) => {
            out.push(f.clone());
        }
        _ => {}
    });
    out
}

/// A statement or an expression, as [`walk`] visits them.
pub enum Node<'a> {
    Stmt(&'a StmtKind),
    Expr(&'a Expr),
}

/// What a [`Node`] is besides its code.
#[derive(Clone, Copy)]
pub struct Seen<'a> {
    pub pos: Pos,
    /// An expression's type, if it is checked.
    pub ty: Option<&'a Ty>,
    /// For a call of a function by name, the type of that at this call.
    pub callee: Option<&'a Ty>,
    /// The number of its note, if it is.
    pub number: Option<u32>,
}

/// Visit every statement and expression in `block`, and (if `into_fns`)
/// in the functions defined in it. A test's code is not the program's: it
/// is left out.
pub fn walk<'a>(block: &'a Block, into_fns: bool, visit: &mut impl FnMut(Node<'a>, Seen<'a>)) {
    for stmt in &block.stmts {
        walk_stmt(stmt, into_fns, visit);
    }
}

/// [`walk`] of one statement.
pub fn walk_stmt<'a>(stmt: &'a Stmt, into_fns: bool, visit: &mut impl FnMut(Node<'a>, Seen<'a>)) {
    visit(
        Node::Stmt(&stmt.kind),
        Seen {
            pos: stmt.pos,
            ty: None,
            callee: None,
            number: None,
        },
    );
    match &stmt.kind {
        StmtKind::Yield(value) | StmtKind::Let(_, _, value, _) | StmtKind::Unpack(_, value) => {
            walk_expr(value, into_fns, visit)
        }
        StmtKind::LetElse(_, value, otherwise) => {
            walk_expr(value, into_fns, visit);
            walk(otherwise, into_fns, visit);
        }
        StmtKind::Assign(target, _, value) => {
            match target {
                Target::Var(_) => {}
                Target::Index(list, index) => {
                    walk_expr(list, into_fns, visit);
                    walk_expr(index, into_fns, visit);
                }
                Target::Field(base, _) => walk_expr(base, into_fns, visit),
            }
            walk_expr(value, into_fns, visit);
        }
        StmtKind::Return(value) => {
            if let Some(value) = value {
                walk_expr(value, into_fns, visit);
            }
        }
        StmtKind::Expr(expr) => walk_expr(expr, into_fns, visit),
        StmtKind::Contract(contract) => walk_expr(&contract.condition, into_fns, visit),
        StmtKind::Fn(def) if into_fns => walk(&def.body, into_fns, visit),
        StmtKind::Type(_)
        | StmtKind::Trait(_)
        | StmtKind::Impl(_)
        | StmtKind::Test(..)
        | StmtKind::Fn(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::ToElse => {}
    }
}

/// Whether a visit by [`walk`], [`walk_stmt`] or [`walk_expr`] (the argument,
/// given what to visit with) finds the variable `name`, used or assigned.
pub fn names<'a>(name: &str, visit: impl FnOnce(&mut dyn FnMut(Node<'a>, Seen<'a>))) -> bool {
    let mut found = false;
    visit(&mut |node, _| {
        found |= match node {
            Node::Expr(Expr::Var(used)) => **used == *name,
            Node::Stmt(StmtKind::Assign(Target::Var(set), ..)) => **set == *name,
            _ => false,
        }
    });
    found
}

/// Visit `expr` and all in it, as [`walk`] does a block.
pub fn walk_expr<'a>(expr: &'a At<Expr>, into_fns: bool, visit: &mut impl FnMut(Node<'a>, Seen<'a>)) {
    visit(
        Node::Expr(expr),
        Seen {
            pos: expr.pos,
            ty: expr.known_ty(),
            callee: expr.callee_ty(),
            number: expr.note.as_ref().map(|note| note.number),
        },
    );
    let go = |e: &'a At<Expr>, visit: &mut _| walk_expr(e, into_fns, visit);
    match &expr.node {
        Expr::Nil
        | Expr::Bool(_)
        | Expr::Int(..)
        | Expr::Float(_)
        | Expr::Char(..)
        | Expr::Str(_)
        | Expr::Var(_)
        | Expr::Case(_) => {}
        Expr::Fn(def) => {
            if into_fns {
                walk(&def.body, into_fns, visit);
            }
        }
        Expr::List(items, _) | Expr::Tuple(items) => {
            for item in items {
                go(item, visit);
            }
        }
        Expr::Unary(_, e) | Expr::Await(e) | Expr::Start(e) | Expr::Field(e, _) | Expr::Try(e) => {
            go(e, visit)
        }
        Expr::Binary(_, a, b)
        | Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Range(a, b)
        | Expr::Index(a, b)
        | Expr::IfAll(a, b) => {
            go(a, visit);
            go(b, visit);
        }
        Expr::Call(f, args, _) => {
            go(f, visit);
            for arg in &args.given {
                go(arg, visit);
            }
        }
        Expr::Method(base, _, args, _) => {
            go(base, visit);
            for arg in &args.given {
                go(arg, visit);
            }
        }
        Expr::Block(block) | Expr::Body(block) => walk(block, into_fns, visit),
        Expr::Defer(body, cleanup) => {
            walk(body, into_fns, visit);
            walk(cleanup, into_fns, visit);
        }
        Expr::If(cond, then, otherwise) => {
            go(cond, visit);
            walk(then, into_fns, visit);
            if let Some(otherwise) = otherwise {
                go(otherwise, visit);
            }
        }
        Expr::While(cond, body) | Expr::WhileLet(_, cond, body) => {
            go(cond, visit);
            walk(body, into_fns, visit);
        }
        Expr::For(_, iter, body, _) => {
            go(iter, visit);
            walk(body, into_fns, visit);
        }
        Expr::Interp(pieces) => {
            for piece in pieces {
                if let Piece::Code(e) = piece {
                    go(e, visit);
                }
            }
        }
        Expr::Record(_, fields, base, _) => {
            for (_, e) in fields {
                go(e, visit);
            }
            if let Some(base) = base {
                go(base, visit);
            }
        }
        Expr::Match(scrutinee, arms, _) => {
            go(scrutinee, visit);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    go(guard, visit);
                }
                go(&arm.body, visit);
            }
        }
    }
}
