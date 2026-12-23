//! Source text to a syntax tree. The parser itself is written in Squire
//! (`lang/parser/parser.sq`, which has the grammar): this makes the tree that
//! the rest of the compiler, in Rust, walks from the one it gives.
//!
//! What this adds is what the Squire part leaves to the rest of the compiler:
//! which names are built-in functions' ([`builtin_value`]), and what is short
//! for something else: `a..=b`, and `xs[a..b]`.

use crate::ast::{
    AVAILABLE, Args, Arm, At, BinOp, Block, CaseName, Contract, Expr, FieldsPattern, FnDef, Form, Holds,
    ImplDef, Maker, Mutable, Param, Pattern, Piece, RangePattern, Stmt, StmtKind, Target, TraitDef,
    TraitMethod, TypeBody, TypeDef, TypeExpr, UnOp,
};
use crate::export::{Exports, Interface, Kind};
use crate::front::{self, Reader};
use crate::lexer::{Pos, SyntaxError};
use crate::module::{Package, Use, interface_name};
use crate::package::{Faked, FakedType};
use crate::session::PRELUDE;
use std::cell::{Cell, OnceCell};
use std::collections::BTreeMap;
use std::rc::Rc;

/// The prelude, parsed.
pub fn prelude() -> Block {
    parse(PRELUDE).unwrap_or_else(|e| panic!("the prelude does not parse: {e}"))
}

/// Each case of the prelude's enums, which code writes without a dot (the
/// parser's `BARE`), and its enum.
fn bare_cases() -> BTreeMap<Rc<str>, Rc<str>> {
    let mut out = BTreeMap::new();
    for stmt in prelude().stmts {
        if let StmtKind::Type(def) = &stmt.kind
            && let TypeBody::Enum(cases) = &def.body
        {
            out.extend(cases.iter().map(|(case, _)| (case.clone(), def.name.clone())));
        }
    }
    out
}

/// The case `case` of the enum `owner`, as code writes it where its type is
/// known: `.Folder`, or `None`.
pub fn case_shown(owner: &str, case: &str) -> String {
    thread_local! {
        static BARE: BTreeMap<Rc<str>, Rc<str>> = bare_cases();
    }
    match BARE.with(|bare| bare.get(case).is_some_and(|known| **known == *owner)) {
        true => case.into(),
        false => format!(".{case}"),
    }
}

/// Parse `source` as a program: a block without the braces.
pub fn parse(source: &str) -> Result<Block, SyntaxError> {
    parse_at(source, 1)
}

/// Parse code whose first line is number `line`.
pub fn parse_at(source: &str, line: u32) -> Result<Block, SyntaxError> {
    Ok(front::parse(source, line)?.reader(source).block())
}

/// What a program is, apart from its code.
#[derive(Debug, Clone)]
pub struct Outline {
    pub kind: ProgramKind,
    /// What the file's `package` line says, if it has one.
    pub package: Option<Package>,
    /// Every interface its files use, once.
    pub uses: Vec<Use>,
    /// Its root's `provide` and `interface` blocks.
    pub exports: Exports,
    /// Whether its code, and not only that of its tests, calls `print`.
    pub prints: bool,
    pub files: Vec<Asks>,
}

#[derive(Debug, Clone)]
pub enum ProgramKind {
    /// One with no interfaces of its own, such as a library.
    Program,
    World(String),
    /// A package file, or a package that provides something.
    Serves,
    /// One that uses interfaces.
    Uses,
}

/// What a file uses and defines, and what its code asks for.
#[derive(Debug, Clone)]
pub struct Asks {
    pub uses: Vec<Use>,
    /// The names its `use` lines take from modules, as it calls them, and
    /// where.
    pub taken: Vec<(Pos, String)>,
    pub mentions: Vec<Mention>,
    pub defined: Vec<Defined>,
}

/// What a file defines at its top level, or in a fake.
#[derive(Debug, Clone)]
pub struct Defined {
    pub name: Rc<str>,
    /// Whether other files can use it.
    pub public: bool,
    /// Whether it is a type or a trait.
    pub is_type: bool,
}

/// `Clock.now` or `available Clock` in a file's code:
/// `Clock` is an interface, or a type, which looks the same.
#[derive(Debug, Clone)]
pub struct Mention {
    pub line: u32,
    /// `Clock`.
    pub of: Rc<str>,
    /// `now` or `available`.
    pub name: Rc<str>,
    /// Whether it is in a test or a fake, which are not in what the file
    /// builds to.
    pub tested: bool,
}

/// A program's code, as [`crate::package::Read`] has it.
pub struct Program {
    pub block: Block,
    /// The methods only their own file can call, and which file that is.
    pub private: Vec<(Rc<str>, usize)>,
    pub fakes: Vec<Faked>,
    pub has_fakes: bool,
    /// What the root's `pub use` lines pass on: its name there, and in
    /// `block`.
    pub passed_on: Vec<(Rc<str>, Rc<str>)>,
}

/// The kinds of things have the numbers that `lang/parser/wire.sq` gives
/// them.
impl<'a> Reader<'a> {
    pub fn outline(&mut self) -> Outline {
        Outline {
            kind: match self.number() {
                0 => ProgramKind::Program,
                1 => ProgramKind::World(self.string()),
                2 => ProgramKind::Serves,
                3 => ProgramKind::Uses,
                kind => unknown("program", kind),
            },
            package: self.optional(|p| Package {
                line: p.line(),
                name: p.string(),
                version: p.string(),
            }),
            uses: self.list(Self::interface_use),
            exports: Exports {
                interfaces: self.list(Self::interface),
                docs: self.list(|p| (p.string(), p.string())).into_iter().collect(),
            },
            prints: self.flag(),
            files: self.list(|p| Asks {
                uses: p.list(Self::interface_use),
                taken: p.list(|p| (p.pos(), p.string())),
                mentions: p.list(|p| Mention {
                    line: p.pos().line,
                    of: p.text(),
                    name: p.text(),
                    tested: p.flag(),
                }),
                defined: p.list(|p| Defined {
                    name: p.text(),
                    public: p.flag(),
                    is_type: p.flag(),
                }),
            }),
        }
    }

    /// The code of a program whose files' texts are `sources`.
    pub fn program(&mut self, sources: &[&'a str]) -> Program {
        Program {
            block: Block {
                stmts: self.list(|p| {
                    let file = p.count();
                    p.of_source(sources[file]);
                    p.whole_stmt()
                }),
            },
            private: self.list(|p| (p.text(), p.count())),
            fakes: self.list(|p| {
                let (name, pos) = (p.text(), p.pos());
                Faked {
                    name,
                    pos,
                    lines: pos.line..=p.number(),
                    fns: p.list(|p| {
                        let pos = p.pos();
                        (p.text(), pos)
                    }),
                    types: p.list(|p| FakedType {
                        name: p.text(),
                        pos: p.pos(),
                        is_resource: p.flag(),
                    }),
                    says_available: p.flag(),
                }
            }),
            has_fakes: self.flag(),
            // The seed does not write these, and it reads only the parser,
            // which passes nothing on.
            passed_on: match self.at_end() {
                true => Vec::new(),
                false => self.list(|p| (p.text(), p.text())),
            },
        }
    }

    /// A count, or the number of a file.
    fn count(&mut self) -> usize {
        self.number() as usize
    }

    fn string(&mut self) -> String {
        self.text().to_string()
    }

    fn line(&mut self) -> usize {
        self.pos().line as usize
    }

    /// Names, and what each goes by here if not itself.
    fn used(&mut self) -> Vec<(String, Option<String>)> {
        self.list(|p| (p.string(), p.optional(Self::string)))
    }

    fn interface_use(&mut self) -> Use {
        Use {
            line: self.line(),
            optional: self.flag(),
            package: self.string(),
            version: self.optional(Self::string),
            interfaces: self
                .used()
                .into_iter()
                .map(|(name, alias)| (interface_name(&name), alias))
                .collect(),
            external_id: self.optional(Self::string),
        }
    }

    fn interface(&mut self) -> Interface {
        let named = |p: &mut Self| {
            let At { pos, node, .. } = p.named();
            (node.to_string(), pos.line)
        };
        Interface {
            line: self.pos().line,
            name: self.string(),
            kind: match self.number() {
                0 => Kind::Contract,
                1 => Kind::Provide,
                2 => Kind::Serves(self.interface_use()),
                kind => unknown("block", kind),
            },
            fns: self.list(named),
            methods: self
                .list(named)
                .into_iter()
                .map(|(full, line)| {
                    let (of, name) = full.split_once('.').expect("a type's function");
                    (of.to_string(), name.to_string(), line)
                })
                .collect(),
            types: self.list(named),
            waits: self.list(Self::string),
        }
    }

    fn block(&mut self) -> Block {
        Block {
            stmts: self.list(Self::whole_stmt),
        }
    }

    fn whole_stmt(&mut self) -> Stmt {
        let (pos, end, public) = (self.pos(), self.number(), self.flag());
        let (kind, comptime) = self.stmt();
        Stmt {
            pos,
            end,
            public,
            comptime,
            kind,
        }
    }

    /// A statement, and whether it runs as the program is built.
    fn stmt(&mut self) -> (StmtKind, bool) {
        let kind = match self.number() {
            0 => StmtKind::Expr(self.expr()),
            1 => {
                let (name, ty) = (self.text(), self.optional(Self::ty));
                let value = self.expr();
                StmtKind::Let(name, ty, value, Mutable(self.flag()))
            }
            2 => StmtKind::Unpack(self.pattern(), self.expr()),
            3 => {
                let (pattern, value, otherwise) = self.fitting();
                StmtKind::LetElse(pattern, value, otherwise)
            }
            4 => StmtKind::Type(Rc::new(self.type_def())),
            5 => StmtKind::Trait(Rc::new(self.trait_def())),
            6 => StmtKind::Impl(Rc::new(self.impl_def())),
            7 => StmtKind::Fn(Rc::new(self.function())),
            8 => {
                let target = match self.expr().node {
                    Expr::Var(name) => Target::Var(name),
                    Expr::Index(list, index) => Target::Index(*list, *index),
                    Expr::Field(base, field) => Target::Field(*base, field),
                    _ => unreachable!("the parser refuses other targets"),
                };
                let op = self.optional(|p| {
                    let op = p.number();
                    bin_op(op).expect("an assignment's operator is one on two values")
                });
                StmtKind::Assign(target, op, self.expr())
            }
            9 => StmtKind::Return(self.optional(Self::expr)),
            10 => StmtKind::Yield(self.expr()),
            11 => StmtKind::Break,
            12 => StmtKind::Continue,
            13 => {
                let (name, pos) = (self.text(), self.pos());
                StmtKind::Test(name, At::new(pos, Expr::Block(self.block())))
            }
            14 => StmtKind::Contract(Box::new(Contract {
                ensures: self.flag(),
                title: self.text(),
                condition: self.expr(),
                shown: self.values(),
            })),
            15 => {
                let (name, ty) = (self.text(), self.optional(Self::ty));
                return (StmtKind::Let(name, ty, self.expr(), Mutable(false)), true);
            }
            16 => return (StmtKind::Expr(self.expr()), true),
            kind => unknown("statement", kind),
        };
        (kind, false)
    }

    /// A pattern, the value it is for, and the block that goes with them.
    fn fitting(&mut self) -> (At<Pattern>, At<Expr>, Block) {
        let pattern = At::new(self.pos(), self.pattern());
        (pattern, self.expr(), self.block())
    }

    fn names(&mut self) -> Vec<Rc<str>> {
        self.list(Self::text)
    }

    /// Type parameters, and the traits each must have.
    fn generics(&mut self) -> (Vec<Rc<str>>, Vec<Vec<Rc<str>>>) {
        self.list(|p| (p.text(), p.names())).into_iter().unzip()
    }

    fn type_def(&mut self) -> TypeDef {
        let (name, pos, source) = (self.text(), self.pos(), self.span().into());
        let (generics, bounds) = self.generics();
        let body = match self.number() {
            0 => TypeBody::Record(
                self.fields()
                    .into_iter()
                    .map(|(name, ty, _)| (name, ty))
                    .collect(),
            ),
            1 => TypeBody::Class(self.fields()),
            2 => TypeBody::Resource(self.fields()),
            3 => TypeBody::Enum(self.list(|p| {
                let name = p.text();
                let holds = match p.number() {
                    0 => Holds::Nothing,
                    1 => Holds::One(p.ty()),
                    2 => Holds::Fields(p.fields().into_iter().map(|(name, ty, _)| (name, ty)).collect()),
                    kind => unknown("case", kind),
                };
                (name, holds)
            })),
            4 => TypeBody::Refined(self.ty()),
            kind => unknown("type", kind),
        };
        TypeDef {
            name,
            generics,
            bounds,
            body,
            defaults: self.values(),
            source,
            pos,
        }
    }

    fn fields(&mut self) -> Vec<(Rc<str>, TypeExpr, Mutable)> {
        self.list(|p| (p.text(), p.ty(), Mutable(p.flag())))
    }

    fn values(&mut self) -> Vec<(Rc<str>, At<Expr>)> {
        self.list(|p| (p.text(), p.expr()))
    }

    fn trait_def(&mut self) -> TraitDef {
        TraitDef {
            name: self.text(),
            pos: self.pos(),
            source: self.span().into(),
            methods: self.list(|p| TraitMethod {
                def: Rc::new(p.function()),
                default: p.flag(),
            }),
        }
    }

    fn impl_def(&mut self) -> ImplDef {
        let (trait_name, target) = (self.text(), self.text());
        let (pos, source) = (self.pos(), self.span().into());
        let (generics, bounds) = self.generics();
        ImplDef {
            trait_name,
            generics,
            bounds,
            target,
            args: self.names(),
            methods: self.list(|p| Rc::new(p.function())),
            source,
            pos,
        }
    }

    fn function(&mut self) -> FnDef {
        let name = self.optional(Self::text);
        let layout = self.flag();
        // What a byte layout's `write_to` writes to, its caller's changes.
        let writes = layout && name.as_ref().is_some_and(|name| name.ends_with(".write_to"));
        let (pos, source) = (self.pos(), self.span().into());
        let receiver = self.optional(Self::ty);
        let (generics, bounds) = self.generics();
        FnDef {
            name,
            receiver,
            generics,
            bounds,
            params: self.list(|p| {
                let name = p.text();
                Param {
                    changes: writes && &*name == "raw",
                    name,
                    ty: p.optional(Self::ty),
                    own: p.flag(),
                    default: p.optional(Self::expr),
                }
            }),
            ret: self.optional(Self::ty),
            symmetric: self.names(),
            requires: self.list(Self::named),
            body: self.block(),
            source,
            pos,
            builtin: None,
            layout,
            keeps: Cell::default(),
        }
    }

    fn ty(&mut self) -> TypeExpr {
        match self.number() {
            0 => TypeExpr::Named(self.text(), self.list(Self::ty)),
            1 => TypeExpr::Fn(self.list(Self::ty), self.optional(Self::ty).map(Box::new)),
            2 => TypeExpr::Tuple(self.list(Self::ty)),
            kind => unknown("written type", kind),
        }
    }

    fn boxed(&mut self) -> Box<At<Expr>> {
        Box::new(self.expr())
    }

    fn expr(&mut self) -> At<Expr> {
        let pos = self.pos();
        let node = match self.number() {
            0 => Expr::Nil,
            1 => Expr::Bool(self.flag()),
            2 => Expr::int(self.integer()),
            3 => Expr::Float(self.float()),
            4 => Expr::char(self.char()),
            5 => Expr::Str(self.text()),
            6 => Expr::List(self.list(Self::expr), Rc::default()),
            7 => Expr::Var(self.text()),
            8 => {
                let name = self.text();
                return builtin_value(At::new(pos, Expr::Var(name)));
            }
            9 => Expr::Unary(UnOp::Not, self.boxed()),
            10 => Expr::Unary(UnOp::Neg, self.boxed()),
            11 => Expr::Await(self.boxed()),
            12 => {
                let op = self.number();
                let (left, right) = (self.boxed(), self.boxed());
                match (bin_op(op), op) {
                    (Some(op), _) => Expr::Binary(op, left, right),
                    (_, 16) => Expr::And(left, right),
                    (_, 17) => Expr::Or(left, right),
                    (_, 18) => Expr::Range(left, right),
                    (_, 19) => Expr::Range(left, Box::new(after(*right, pos))),
                    _ => unknown("operator", op),
                }
            }
            13 => Expr::Call(self.boxed(), self.args(), Default::default()),
            14 => Expr::Method(self.boxed(), self.text(), self.args(), Default::default()),
            15 => indexed(self.boxed(), self.expr()),
            16 => Expr::Field(self.boxed(), self.text()),
            17 => Expr::Block(self.block()),
            18 => Expr::If(self.boxed(), self.block(), self.optional(Self::boxed)),
            19 => Expr::While(self.boxed(), Rc::new(self.block())),
            20 => {
                let (pattern, value, body) = self.fitting();
                Expr::WhileLet(Box::new(pattern), Box::new(value), Rc::new(body))
            }
            21 => Expr::For(self.text(), self.boxed(), Rc::new(self.block()), OnceCell::new()),
            22 => Expr::Fn(Rc::new(self.function())),
            23 => Expr::Interp(self.list(|p| match p.flag() {
                false => Piece::Text(p.text()),
                true => Piece::Code(p.expr()),
            })),
            24 => {
                let (maker, fields) = (self.maker(), self.values());
                Expr::Record(maker, fields, self.optional(Self::boxed), OnceCell::new())
            }
            25 => self.matching(),
            26 => Expr::Try(self.boxed()),
            27 => Expr::Tuple(self.list(Self::expr)),
            28 => Expr::Case(self.case()),
            29 => {
                let At { pos, node, .. } = self.named();
                let interface = Box::new(At::new(pos, Expr::Var(node)));
                Expr::Method(
                    interface,
                    AVAILABLE.into(),
                    Default::default(),
                    Default::default(),
                )
            }
            30 => Expr::Body(self.block()),
            kind => unknown("expression", kind),
        };
        At::new(pos, node)
    }

    fn case(&mut self) -> Box<CaseName> {
        let (name, bare) = (self.text(), self.flag());
        match self.optional(Self::text) {
            None => CaseName::implied(name),
            Some(owner) => {
                let written = self.text();
                let shown = if bare {
                    name.clone()
                } else {
                    format!("{written}.{name}").into()
                };
                CaseName::of(owner, name, shown)
            }
        }
    }

    fn maker(&mut self) -> Maker {
        match self.flag() {
            false => Maker::Record(self.text()),
            true => Maker::Case(self.case()),
        }
    }

    fn matching(&mut self) -> Expr {
        let form = match self.number() {
            0 => Form::Match,
            1 => Form::IfLet,
            2 => Form::IfLetElse,
            3 => Form::Is,
            4 => Form::Ensures,
            form => unknown("match", form),
        };
        let subject = self.boxed();
        let arms = self.list(|p| Arm {
            pos: p.pos(),
            pattern: p.pattern(),
            guard: p.optional(Self::expr),
            body: p.expr(),
        });
        Expr::Match(subject, arms, form)
    }

    /// A name, and where it is.
    fn named(&mut self) -> At<Rc<str>> {
        At::new(self.pos(), self.text())
    }

    fn args(&mut self) -> Box<Args> {
        let mut args = Args::default();
        for _ in 0..self.number() {
            args.names.push(self.optional(Self::named));
            args.variables.push(self.optional(Self::text));
            args.given.push(self.expr());
        }
        Box::new(args)
    }

    fn pattern(&mut self) -> Pattern {
        match self.number() {
            0 => Pattern::Any,
            1 => Pattern::Bind(self.text()),
            2 => Pattern::Int(self.integer()),
            3 => Pattern::Char(self.char()),
            4 => Pattern::Str(self.text()),
            5 => Pattern::Bool(self.flag()),
            6 => Pattern::Range(RangePattern {
                chars: self.flag(),
                start: self.optional(Self::integer),
                end: self.optional(Self::integer),
                included: self.flag(),
            }),
            7 => Pattern::Case(self.case(), self.optional(Self::pattern).map(Box::new)),
            8 => Pattern::Fields(FieldsPattern {
                name: self.maker(),
                fields: self.list(|p| (p.text(), p.pattern())),
                rest: self.flag(),
            }),
            9 => Pattern::Tuple(self.list(Self::pattern)),
            10 => Pattern::Or(self.list(Self::pattern)),
            kind => unknown("pattern", kind),
        }
    }
}

/// Only a parser newer than this compiler gives others.
fn unknown<T>(what: &str, kind: u32) -> T {
    panic!("the parser gave a {what} of kind {kind}, which this compiler does not know")
}

fn bin_op(op: u32) -> Option<BinOp> {
    Some(match op {
        0 => BinOp::Add,
        1 => BinOp::Sub,
        2 => BinOp::Mul,
        3 => BinOp::Div,
        4 => BinOp::Rem,
        5 => BinOp::Eq,
        6 => BinOp::Ne,
        7 => BinOp::Lt,
        8 => BinOp::Le,
        9 => BinOp::Gt,
        10 => BinOp::Ge,
        11 => BinOp::BitAnd,
        12 => BinOp::BitOr,
        13 => BinOp::BitXor,
        14 => BinOp::Shl,
        15 => BinOp::Shr,
        20 => BinOp::Same,
        21 => BinOp::NotSame,
        _ => return None,
    })
}

/// The end of the range `a..=last`, whose operator is at `pos`: a Range has
/// none of its own kind, so it is `a..last + 1`.
fn after(last: At<Expr>, pos: Pos) -> At<Expr> {
    match last.node {
        Expr::Int(n, _) => At::new(last.pos, Expr::int(n + 1)),
        node => {
            let last = At::new(last.pos, node);
            let one = At::new(last.pos, Expr::int(1));
            At::new(pos, Expr::Binary(BinOp::Add, Box::new(last), Box::new(one)))
        }
    }
}

/// The argument `expr`, where the name of a built-in function is a
/// function that calls it: `u32` in `xs.iter().map(u32)` is
/// `fn(x) { u32(x) }`, which the checker, the interpreter and the compiler
/// then take as any other. Only a parameter or a loop's variable can have
/// a built-in function's name too, and `expr` is not one: the parser says.
fn builtin_value(expr: At<Expr>) -> At<Expr> {
    let Expr::Var(name) = &expr.node else {
        return expr;
    };
    let Some(arity) = crate::builtins::arity_as_value(name) else {
        return expr;
    };
    let (pos, name) = (expr.pos, name.clone());
    // Names no program can write, so they hide none of its own.
    let params: Vec<Rc<str>> = (0..arity).map(|i| format!("{name} {i}").into()).collect();
    let var = |name: &Rc<str>| At::new(pos, Expr::Var(name.clone()));
    let call = Expr::Call(
        Box::new(var(&name)),
        Args::plain(params.iter().map(var).collect()),
        Default::default(),
    );
    let params = params.into_iter().map(|name| Param {
        name,
        ty: None,
        own: false,
        default: None,
        changes: false,
    });
    let def = FnDef {
        name: None,
        receiver: None,
        generics: Vec::new(),
        bounds: Vec::new(),
        params: params.collect(),
        ret: None,
        symmetric: Vec::new(),
        requires: Vec::new(),
        body: Block {
            stmts: vec![Stmt {
                pos,
                end: pos.line,
                public: false,
                comptime: false,
                kind: StmtKind::Expr(At::new(pos, call)),
            }],
        },
        source: name.clone(),
        pos,
        builtin: Some(name),
        layout: false,
        keeps: Cell::default(),
    };
    At::new(pos, Expr::Fn(Rc::new(def)))
}

/// `base[index]`: an item, or with a range written there a part, which is
/// short for `base.slice(start: a, end: b)`. On its own, so that nested
/// expressions take less stack.
#[inline(never)]
fn indexed(base: Box<At<Expr>>, index: At<Expr>) -> Expr {
    match index.node {
        Expr::Range(start, end) => {
            let name = |e: &At<Expr>, name: &str| Some(At::new(e.pos, name.into()));
            let names = vec![name(&start, "start"), name(&end, "end")];
            let args = Args::new(vec![*start, *end], names);
            Expr::Method(base, "slice".into(), args, Default::default())
        }
        _ => Expr::Index(base, Box::new(index)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `lang/parser/parser.sq`'s.
    const MAX_NESTING: u32 = 64;

    fn incomplete(source: &str) -> bool {
        parse(source).is_err_and(|e| e.incomplete)
    }

    #[test]
    fn programs_parse() {
        for source in [
            "1 + 2 * 3",
            "let x: Int = 1; x += 2",
            "fn add(a: Int, b) -> Int { a + b }\nadd(1, 2)",
            "fn map<T, U>(xs: List<T>, f: fn(T) -> U) -> List<List<U>> { [] }",
            "let f: fn() = fn() {}",
            "if x < 1 { 1 } else if x < 2 { 2 }\nelse { 3 }",
            "for i in 0..10 { if i % 2 == 0 { continue }; print(i) }",
            "xs[0] = [1, 2,\n 3].len()",
            "[1, 2]\n  .map(fn(x) { x * 2 })\n  .sum()",
            "while true { break }",
            "fn() {}",
            "var x = 1; x = 2",
            "record Point { x: Int, y: Int }\nlet p = Point { x: 1, y: 2 }\np.x",
            "record Contact {\n  name: Str\n  email: Option<Str>,\n}",
            "enum Shape { Circle(Float), Empty }",
            "match s {\n  .Circle(r) => r * r\n  .Empty => 0.0\n}",
            "match x { Some(Ok(1)) => 1, -2 => 2, \"a\" => 3, true => 4, _ => 5 }",
            "if p == (Point { x, ..q }) { 1 }",
            "for p in points { p.x }",
            "f()?.name",
            "trait Show {\n  fn show(self) -> Str\n  fn loud(self) -> Str { self.show() }\n}",
            "fn post(url: Str, body: Bytes, own tags: List<Str> = [], n: Int = -1) {}\npost(u, b, tags: [\"a\"], n: 2)",
            "fn mid(a: Int, b: Int) -> Int symmetric(a, b) { (a + b) / 2 }",
            "fn mid(a: Int, b: Int) -> Int\n    symmetric(a, b) { (a + b) / 2 }",
            "trait Each { fn each<U: Show>(self, f: fn(Int) -> U), fn none(self) }",
            "impl<T: Show + Eq> Show for List<T> {\n  fn show(self) -> Str { \"\" }\n}",
            "impl Show for Point {}",
            "fn all<T: Show, U>(xs: List<T>) -> Str { xs[0].show() }",
            "fn List<T: Show>.shown(self) -> Str { \"\" }",
            "\"a {x + 1} b\"",
            "",
        ] {
            if let Err(e) = parse(source) {
                panic!("{source:?}: {e}");
            }
        }
    }

    #[test]
    fn functions_keep_their_source() {
        let block = parse("let a = 1\nfn f(x) {\n  x\n}\n").unwrap();
        let StmtKind::Fn(f) = &block.stmts[1].kind else {
            panic!()
        };
        assert_eq!(&*f.source, "fn f(x) {\n  x\n}");
    }

    #[test]
    fn unfinished_source_is_incomplete() {
        for source in ["fn f(x) {", "1 +", "[1, 2", "if x { 1 } else", "f(1,\n2", "f("] {
            assert!(incomplete(source), "{source:?}");
        }
        for source in ["1 + }", "1 2", "\"x", "x.len)"] {
            assert!(!incomplete(source), "{source:?}");
        }
    }

    #[test]
    fn mistakes_are_explained() {
        let error = |source| parse(source).unwrap_err().to_string();
        assert_eq!(
            error("1 < 2 < 3"),
            "line 1: comparisons do not chain: use && between them"
        );
        assert_eq!(
            error("let x\n= 1"),
            "line 1: expected =, found the end of the line"
        );
        assert_eq!(
            error("f(x) = 1"),
            "line 1: can only assign to a variable, an element or a field, like x, xs[i] or c.count"
        );
        assert_eq!(
            error("enum V { A(Int, Int) }"),
            "line 1: a case holds one value in ( ): name several, like A { a: Int, b: Str }"
        );
        assert_eq!(error("\"{1 2}\""), "line 1: expected } in the string, found 2");
    }

    #[test]
    fn nesting_has_a_limit() {
        let deep = |n| format!("{}1{}", "(".repeat(n), ")".repeat(n));
        assert!(parse(&deep(MAX_NESTING as usize - 1)).is_ok());
        assert!(parse(&deep(MAX_NESTING as usize + 1)).is_err());
        assert!(parse(&"-".repeat(1000)).is_err());
        assert!(parse(&format!("x{}", "[0]".repeat(1000))).is_err());
        assert!(parse(&format!("{}1", "{".repeat(1000))).is_err());
    }

    #[test]
    fn the_prelude_s_cases_need_no_dot() {
        for (case, owner) in bare_cases() {
            let block = parse(&case).unwrap();
            let StmtKind::Expr(At {
                node: Expr::Case(found),
                ..
            }) = &block.stmts[0].kind
            else {
                panic!("{case} is no case: add it to BARE in lang/parser/parser.sq");
            };
            assert_eq!(found.owner.as_ref(), Some(&owner));
        }
    }

    #[test]
    fn a_layout_has_a_type_s_name() {
        let e = parse("record header le { a: U8 at 0 }").expect_err("its name is not a type's");
        assert_eq!(
            e.message,
            "type names start with a capital letter: header does not"
        );
    }

    #[test]
    fn a_layout_with_too_many_fields_is_an_error() {
        let name = "long_name_".repeat(6);
        let fields: String = (0..7000).map(|i| format!("{name}{i}: U8 at {i}, ")).collect();
        let e = parse(&format!("record Wide le {{ {fields} }}")).err();
        let e = e.expect("its functions are too much source");
        assert!(
            e.message.ends_with("Wide has too many fields for a byte layout"),
            "{e}"
        );
    }

    #[test]
    fn more_numbers_than_a_list_holds_are_no_problem() {
        let either = vec!["_"; 480_000].join("|");
        parse(&format!("match 1 {{ {either} => 1 }}")).expect("it parses");
        let parts = vec!["A"; 300_000].join(",");
        parse(&format!("fn f(x: ({parts})) {{}}")).expect("it parses");
    }
}
