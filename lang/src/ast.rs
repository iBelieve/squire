//! The syntax tree the parser builds and the interpreter walks.

use std::fmt;
use std::rc::Rc;

#[derive(Debug)]
pub enum Expr {
    Nil,
    Bool(bool),
    Int(i64),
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
    /// `x.f(args)`: calls `f(x, args)`.
    Method(Box<Expr>, Rc<str>, Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Block(Block),
    If(Box<Expr>, Block, Option<Box<Expr>>),
    While(Box<Expr>, Block),
    For(Rc<str>, Box<Expr>, Block),
    Fn(Rc<FnDef>),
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
    Let(Rc<str>, Option<TypeExpr>, Expr),
    /// `fn name(...) { ... }`.
    Fn(Rc<FnDef>),
    /// `target = value`, or `target op= value`.
    Assign(Target, Option<BinOp>, Expr),
    Return(Option<Expr>),
    Break,
    Continue,
    Expr(Expr),
}

#[derive(Debug)]
pub enum Target {
    Var(Rc<str>),
    Index(Expr, Expr),
}

/// A function: named by a `fn` statement, or a value (`fn(x) { ... }`).
#[derive(Debug)]
pub struct FnDef {
    pub name: Option<Rc<str>>,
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
