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
    Str(Rc<str>),
    List(Vec<Expr>),
    Var(Rc<str>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Range(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    /// `x.f(args)`: the method `f` of `x`'s type (`fn Type.f(self, ...)`),
    /// or else the built-in `f(x, args)`. The checker notes which, so that
    /// the code runs what it was checked against: the method's global
    /// name, or none for the built-in.
    Method(Box<Expr>, Rc<str>, Vec<Expr>, RefCell<Option<Rc<str>>>),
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
    Str(Rc<str>),
    Bool(bool),
    /// `Case` or `Case(pattern)`.
    Case(Rc<str>, Option<Box<Pattern>>),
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
    /// `record` or `enum`.
    Type(Rc<TypeDef>),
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

/// A type definition: `record Point { x: Int, y: Int }`, or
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
    /// Its cases, and the type of the value each holds, if any.
    Enum(Vec<(Rc<str>, Option<TypeExpr>)>),
}

#[derive(Debug)]
pub enum Target {
    Var(Rc<str>),
    Index(Expr, Expr),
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
    pub params: Vec<Param>,
    pub ret: Option<TypeExpr>,
    pub body: Block,
    /// The function's own source text, for `:show`.
    pub source: Rc<str>,
    /// The line it starts on.
    pub line: u32,
}

#[derive(Debug)]
pub struct Param {
    pub name: Rc<str>,
    pub ty: Option<TypeExpr>,
}

/// A type as written: `Int`, `List<Str>`, `fn(Int) -> Bool`.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Named(Rc<str>, Vec<TypeExpr>),
    Fn(Vec<TypeExpr>, Option<Box<TypeExpr>>),
}
