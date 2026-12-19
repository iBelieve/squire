//! The syntax tree the parser builds and the interpreter walks.

use crate::types::Width;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

#[derive(Debug)]
pub enum Expr {
    Nil,
    Bool(bool),
    /// An integer: `-1`, `0xff`. Its type comes from where it is used, so
    /// the checker notes it (`Int` unless something says otherwise).
    Int(i128, Rc<Cell<Width>>),
    Float(f64),
    /// `'a'`.
    Char(char),
    Str(Rc<str>),
    /// `[a, b]`, and whether its items are resources (the checker says).
    List(Vec<Expr>, Rc<Cell<bool>>),
    Var(Rc<str>),
    Unary(UnOp, Box<Expr>),
    /// `await f(x)`: the calls in it may suspend. The checker requires it
    /// exactly where they can; it changes nothing when the code runs.
    Await(Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Range(Box<Expr>, Box<Expr>),
    /// `f(args)`. Calling a type's name, `Counter(args)`, runs its static
    /// function `new`: the checker notes its global name (`Counter.new`).
    Call(Box<Expr>, Vec<Expr>, RefCell<Option<Rc<str>>>),
    /// `x.f(args)`: the method `f` of `x`'s type (`fn Type.f(self, ...)`),
    /// or else the built-in `f(x, args)`; or `Type.f(args)`, a static
    /// function (`fn Type.f(...)`, no self). The checker notes which, so
    /// that the code runs what it was checked against.
    Method(Box<Expr>, Rc<str>, Vec<Expr>, RefCell<Callee>),
    Index(Box<Expr>, Box<Expr>),
    Block(Block),
    If(Box<Expr>, Block, Option<Box<Expr>>),
    While(Box<Expr>, Block),
    For(Rc<str>, Box<Expr>, Block),
    Fn(Rc<FnDef>),
    /// `"a {x} b"`.
    Interp(Vec<Piece>),
    /// `Name { field: value, ..base }`.
    Record(Rc<str>, Vec<(Rc<str>, Expr)>, Option<Box<Expr>>),
    /// `x.field`.
    Field(Box<Expr>, Rc<str>),
    Match(Box<Expr>, Vec<Arm>),
    /// `x?`: the value in a `Some` or `Ok`, or return the `None` or `Err`.
    Try(Box<Expr>),
    /// `(a, b)`: a tuple, of two or more values.
    Tuple(Vec<Expr>),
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
}

/// A piece of an interpolated string.
#[derive(Debug)]
pub enum Piece {
    Text(Rc<str>),
    Code(Expr),
}

/// `pattern => body`, in a match.
#[derive(Debug)]
pub struct Arm {
    pub pattern: Pattern,
    pub body: Expr,
    pub line: u32,
}

#[derive(Debug)]
pub enum Pattern {
    /// `_`: anything.
    Any,
    /// `name`: anything, named.
    Bind(Rc<str>),
    /// An integer, of whatever integer type is matched.
    Int(i128),
    Char(char),
    Str(Rc<str>),
    Bool(bool),
    /// `Case` or `Case(pattern)`.
    Case(Rc<str>, Option<Box<Pattern>>),
    /// `(a, b)`: a tuple's parts.
    Tuple(Vec<Pattern>),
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
}

impl Expr {
    /// An integer literal, of a type to be inferred.
    pub fn int(n: i128) -> Expr {
        Expr::Int(n, Rc::new(Cell::new(Width::S64)))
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

/// A statement and the line it starts on.
#[derive(Debug)]
pub struct Stmt {
    pub line: u32,
    pub kind: StmtKind,
}

#[derive(Debug)]
pub enum StmtKind {
    /// `let name = value`, or `var name = value` (`mutable`), which can
    /// be assigned again.
    Let(Rc<str>, Option<TypeExpr>, Expr, Mutable),
    /// `let (a, b) = value`: a tuple taken apart. The pattern is a
    /// [`Pattern::Tuple`] of names, `_`s and tuples, so it always fits.
    Unpack(Pattern, Expr),
    /// `record`, `class`, `resource` or `enum`.
    Type(Rc<TypeDef>),
    /// `trait Name { ... }`.
    Trait(Rc<TraitDef>),
    /// `impl Trait for Type { ... }`.
    Impl(Rc<ImplDef>),
    /// `fn name(...) { ... }`.
    Fn(Rc<FnDef>),
    /// `target = value`, or `target op= value`.
    Assign(Target, Option<BinOp>, Expr),
    Return(Option<Expr>),
    Break,
    Continue,
    Expr(Expr),
}

/// Whether a variable can be assigned: defined by `var`, not `let`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mutable(pub bool);

/// A type definition: `record Point { x: Int, y: Int }`,
/// `class Counter { name: Str, var count: Int }`,
/// `resource Log { conn: Conn, var lines: Int }`, or
/// `enum Shape { Circle(Float), Empty }`.
#[derive(Debug)]
pub struct TypeDef {
    pub name: Rc<str>,
    pub body: TypeBody,
    pub source: Rc<str>,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeBody {
    /// Its fields and their types.
    Record(Vec<(Rc<str>, TypeExpr)>),
    /// A class's fields, their types, and whether each is a `var`.
    Class(Vec<(Rc<str>, TypeExpr, Mutable)>),
    /// A resource's fields, as a class's.
    Resource(Vec<(Rc<str>, TypeExpr, Mutable)>),
    /// Its cases, and the type of the value each holds, if any.
    Enum(Vec<(Rc<str>, Option<TypeExpr>)>),
}

/// A trait: `trait Show { fn show(self) -> Str }`. Its methods are
/// [`FnDef`]s named `Show.show`, whose receiver is `Self`: the first type
/// parameter, bounded by the trait itself.
#[derive(Debug)]
pub struct TraitDef {
    pub name: Rc<str>,
    pub methods: Vec<TraitMethod>,
    pub source: Rc<str>,
    pub line: u32,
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
    pub line: u32,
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

#[derive(Debug)]
pub enum Target {
    Var(Rc<str>),
    Index(Expr, Expr),
    /// `x.field`: a class's `var` field.
    Field(Expr, Rc<str>),
}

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
    pub body: Block,
    /// The function's own source text, for `:show`.
    pub source: Rc<str>,
    /// The line it starts on.
    pub line: u32,
}

impl FnDef {
    /// A method's own name: `show` in `Point.show`.
    pub fn method_name(&self) -> &str {
        let name = self.name.as_deref().unwrap_or("");
        name.rsplit_once('.').map_or(name, |(_, m)| m)
    }

    /// Whether it is a static function, `fn Counter.new(name: Str)`: one
    /// named after a type that takes no self.
    pub fn is_static(&self) -> bool {
        self.receiver.is_some() && self.params.first().is_none_or(|p| &*p.name != "self")
    }
}

#[derive(Debug)]
pub struct Param {
    pub name: Rc<str>,
    pub ty: Option<TypeExpr>,
    /// `own name: T`: the function takes the resource for good, rather
    /// than borrowing it for the call.
    pub own: bool,
}

/// A type as written: `Int`, `List<Str>`, `fn(Int) -> Bool`.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Named(Rc<str>, Vec<TypeExpr>),
    Fn(Vec<TypeExpr>, Option<Box<TypeExpr>>),
    /// `(Int, Str)`.
    Tuple(Vec<TypeExpr>),
}

impl Pattern {
    /// The names it binds, in order.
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
            _ => {}
        }
    }
}
