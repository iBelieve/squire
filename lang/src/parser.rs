//! Tokens to a syntax tree.
//!
//! ```text
//! program  = { stmt (NEWLINE | ";") }
//! stmt     = ["pub"] item | ...                       (pub: in a package's modules)
//! item     = ("let" | "var") NAME [":" type] "=" expr
//!          | "let" tuple "=" expr                      (tuple: "(" unpack "," unpack {"," unpack} ")",
//!                                                       unpack: NAME | "_" | tuple)
//!          | "fn" [TYPE [tparams] "."] NAME [tparams]
//!            "(" params ")" ["->" type] [alike] block
//!                                                    (with TYPE: a method if self is
//!                                                     first, else a static function)
//!          | "record" NAME "{" {NAME ":" type ","} "}"
//!          | "record" NAME ("le" | "be") "{" {NAME ":" type "at" INT [".." INT] ","} "}"
//!          | ("class" | "resource") NAME "{" {["let" | "var"] NAME ":" type ","} "}"
//!          | "enum" NAME "{" {NAME ["(" type ")" | "{" {NAME ":" type ","} "}"] ","} "}"
//!          | "trait" NAME "{" {method [block] ","} "}"
//!          | "impl" [tparams] NAME "for" TYPE ["<" NAME {"," NAME} ">"] "{" {method block ","} "}"
//!          | "test" STRING block                      (at the top level; `test` is a name
//!                                                     anywhere else)
//!          | "fake" NAME "{" {stmt} "}"               (at the top level of a file: functions,
//!                                                     types, lets and vars; `fake` is a name
//!                                                     anywhere else)
//!          | "return" [expr] | "yield" expr | "break" | "continue"
//!          | expr [("=" | "+=" | "-=" | "*=" | "/=") expr]
//! expr     = or;  or = and {"||" and};  and = cmp {"&&" cmp}
//! cmp      = range [("==" | "!=" | "<" | "<=" | ">" | ">=") range]
//! range    = sum [(".." | "..=") sum];  sum = product {("+" | "-") product}
//! product  = unary {("*" | "/" | "%") unary};  unary = ("-" | "!") unary | "available" NAME | postfix
//! postfix  = primary {"(" args ")" | "[" expr "]" (a range: a slice) | "." NAME ["(" args ")"] | "." INT | "?"}
//! primary  = INT | FLOAT | STRING | "true" | "false" | "nil" | NAME
//!          | "(" expr ")" | "(" expr "," expr {"," expr} ")" | "[" [expr {"," expr}] "]" | block
//!          | "fn" "(" params ")" ["->" type] block
//!          | "if" expr block ["else" (block | if)] | "while" expr block
//!          | "for" ["await"] (NAME | tuple) ["?"] "in" expr block
//!          | case | (NAME | case) "{" {NAME [":" expr] ","} [".." expr] "}"
//!          | "match" expr "{" {pattern ["if" expr] "=>" expr ","} "}"
//! case     = "." NAME | NAME "." NAME                (or the NAME alone, the prelude's)
//! pattern  = one {"|" one}
//! one      = range | "_" | NAME | ["-"] INT | STRING | "true" | "false" | case ["(" pattern ")"]
//!          | "(" pattern "," pattern {"," pattern} ")"
//!          | (NAME | case) "{" {NAME [":" pattern] ","} [".."] "}"
//! range    = [end] ".." [end] | [end] "..=" end;  end = ["-"] INT | CHAR   (of CHARs: only "..=")
//! tparams  = "<" NAME [":" NAME {"+" NAME}] {"," NAME [":" NAME {"+" NAME}]} ">"
//! method   = "fn" NAME [tparams] "(" "self" {"," param} ")" ["->" type] [alike]
//! params   = [param {"," param}];  param = ["own"] NAME [":" type ["=" expr]]
//! alike    = "symmetric" "(" NAME "," NAME {"," NAME} ")"
//! needs    = "requires" NAME {"," NAME}               (interfaces; `requires` and `available`
//!                                                     are names anywhere else)
//! args     = [arg {"," arg}];  arg = [NAME ":"] expr
//! ```
//!
//! Commas between fields, cases and arms can be newlines instead. A
//! `Name {` after `if`, `while`, `for ... in` or `match` starts the block,
//! not a record (put the record in parentheses), as in Rust. Names of
//! types and cases start with a capital letter, and nothing else after a
//! dot does: `Kind.Folder` is a case, and `.Folder` on a line of its own
//! starts a match's arm, where `.len()` goes on with the line before.
//!
//! The cases of the prelude's enums need no dot: `Some`, `None`, `Ok` and
//! `Err`. It is only that: the parser puts the case in the name's place.
//!
//! ```text
//! type     = NAME ["<" type {"," type} ">"] | "fn" "(" [type {"," type}] ")" ["->" type]
//!          | "(" type "," type {"," type} ")"
//! ```
//!
//! `for (a, b) in xs { ... }` is `for item in xs { let (a, b) = item; ... }`,
//! and `for x? in xs { ... }` is `for item in xs { let x = item?; ... }`.

use crate::ast::{
    AVAILABLE, Args, Arm, At, BinOp, Block, CaseName, Expr, Fake, FieldsPattern, FnDef, Form, Holds, ImplDef,
    Maker, Mutable, Param, Pattern, Piece, RangePattern, Stmt, StmtKind, Target, TraitDef, TraitMethod,
    TypeBody, TypeDef, TypeExpr, UnOp,
};
use crate::layout::{self, Order};
use crate::lexer::{self, Pos, SyntaxError, Tok, Token, lex, lex_from};
use crate::session::PRELUDE;
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// How deeply expressions and blocks may nest, so that parsing (and
/// running) the program stays within the stack.
pub const MAX_NESTING: u32 = 64;

/// Each case of the prelude's enums, which needs no dot, and its enum.
type BareCases = BTreeMap<Rc<str>, Rc<str>>;

fn bare_cases() -> Rc<BareCases> {
    thread_local! {
        static KNOWN: OnceCell<Rc<BareCases>> = const { OnceCell::new() };
    }
    KNOWN.with(|known| {
        let read = || {
            let enums: Vec<&str> = PRELUDE.lines().filter(|l| l.starts_with("enum ")).collect();
            let (block, _) = parse_with(&enums.join("\n"), 1, false, Rc::default())
                .unwrap_or_else(|e| panic!("the prelude's enums do not parse: {e}"));
            let mut out = BareCases::new();
            for stmt in &block.stmts {
                if let StmtKind::Type(def) = &stmt.kind
                    && let TypeBody::Enum(cases) = &def.body
                {
                    out.extend(cases.iter().map(|(case, _)| (case.clone(), def.name.clone())));
                }
            }
            Rc::new(out)
        };
        known.get_or_init(read).clone()
    })
}

/// The prelude, parsed.
pub fn prelude() -> Block {
    parse(PRELUDE).unwrap_or_else(|e| panic!("the prelude does not parse: {e}"))
}

/// The case `case` of the enum `owner`, as code writes it where its type is
/// known: `.Folder`, or `None`.
pub fn case_shown(owner: &str, case: &str) -> String {
    match bare_cases().get(case) {
        Some(known) if **known == *owner => case.into(),
        _ => format!(".{case}"),
    }
}

/// Parse `source` as a program: a block without the braces.
pub fn parse(source: &str) -> Result<Block, SyntaxError> {
    let (block, fakes) = parse_file(source, 1, false)?;
    match fakes.first() {
        Some(fake) => Err(SyntaxError {
            line: fake.pos.line,
            col: fake.pos.col,
            message: NO_FAKES.into(),
            incomplete: false,
        }),
        None => Ok(block),
    }
}

/// Why a program has no fakes.
pub const NO_FAKES: &str = "a fake stands in for an interface the file uses, and this code uses none";

/// The functions in `source`, which [`layout::functions`] wrote for a record
/// on line `line`.
fn layout_functions(source: &str, line: u32) -> Parsed<Vec<Rc<FnDef>>> {
    let (block, _) = parse_file(source, line, false)?;
    let functions = block.stmts.into_iter().filter_map(|stmt| match stmt.kind {
        StmtKind::Fn(def) => Some(def),
        _ => None,
    });
    Ok(functions
        .map(|mut def| {
            let made = Rc::get_mut(&mut def).expect("just made");
            made.layout = true;
            if made.method_name() == "write_to" {
                for param in &mut made.params {
                    param.changes = &*param.name == layout::CHANGED;
                }
            }
            def
        })
        .collect())
}

/// Parse a file of a package, its first line being number `line` in the
/// whole program. If others can use what it defines (`shared`), it marks
/// that `pub`. Its `fake`s come apart from the rest of it.
pub fn parse_file(source: &str, line: u32, shared: bool) -> Result<(Block, Vec<Fake>), SyntaxError> {
    parse_with(source, line, shared, bare_cases())
}

fn parse_with(
    source: &str,
    line: u32,
    shared: bool,
    bare: Rc<BareCases>,
) -> Result<(Block, Vec<Fake>), SyntaxError> {
    let mut parser = Parser {
        source,
        tokens: lex_from(source, line)?,
        at: 0,
        nesting: 0,
        no_record: false,
        locals: Vec::new(),
        tests: Vec::new(),
        fakes: Vec::new(),
        shared,
        made: Vec::new(),
        bare,
    };
    let block = parser.stmts(&Tok::Eof)?;
    parser.expect(&Tok::Eof)?;
    Ok((block, parser.fakes))
}

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    at: usize,
    nesting: u32,
    /// Whether `Name {` starts a block, not a record: in the condition of
    /// an `if` or `while`, what a `for` loops over, what a `match` matches.
    no_record: bool,
    /// The parameters and loop variables whose code this is: the only
    /// names that may hide a built-in function's (see [`builtin_value`]).
    locals: Vec<Rc<str>>,
    /// The names of the file's tests so far.
    tests: Vec<Rc<str>>,
    /// The file's fakes so far.
    fakes: Vec<Fake>,
    /// Whether other files can use what this one marks `pub`.
    shared: bool,
    /// The functions of the byte layout just parsed, to go after its record.
    made: Vec<Rc<FnDef>>,
    /// The cases that need no dot.
    bare: Rc<BareCases>,
}

type Parsed<T> = Result<T, SyntaxError>;

impl Parser<'_> {
    fn peek(&self) -> &Tok {
        &self.tokens[self.at].tok
    }

    fn line(&self) -> u32 {
        self.tokens[self.at].line
    }

    /// Where the current token starts.
    fn pos(&self) -> Pos {
        self.tokens[self.at].at()
    }

    fn next(&mut self) -> Tok {
        let tok = self.tokens[self.at].tok.clone();
        if tok != Tok::Eof {
            self.at += 1;
        }
        tok
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.peek() == tok {
            self.next();
            true
        } else {
            false
        }
    }

    /// How many newlines come next.
    fn newlines(&self) -> usize {
        let rest = self.tokens[self.at..].iter();
        rest.take_while(|t| t.tok == Tok::Newline).count()
    }

    /// The token after any newlines.
    fn peek_past_newlines(&self) -> &Tok {
        &self.tokens[self.at + self.newlines()].tok
    }

    fn skip_newlines(&mut self) {
        while self.eat(&Tok::Newline) {}
    }

    /// An error at the current token. At the end of the input it marks the
    /// source incomplete: more lines could make it right.
    fn error(&self, message: String) -> SyntaxError {
        SyntaxError {
            line: self.line(),
            col: self.tokens[self.at].col,
            message,
            incomplete: *self.peek() == Tok::Eof,
        }
    }

    /// An error that more lines cannot fix.
    fn wrong(&self, message: String) -> SyntaxError {
        SyntaxError {
            incomplete: false,
            ..self.error(message)
        }
    }

    fn unexpected(&self, wanted: &str) -> SyntaxError {
        self.error(format!("expected {wanted}, found {}", self.peek()))
    }

    fn expect(&mut self, tok: &Tok) -> Parsed<()> {
        if self.eat(tok) {
            Ok(())
        } else {
            Err(self.unexpected(&tok.to_string()))
        }
    }

    fn name(&mut self) -> Parsed<Rc<str>> {
        match self.peek() {
            Tok::Ident(name) => {
                let name = name.clone();
                self.next();
                Ok(name)
            }
            _ => Err(self.unexpected("a name")),
        }
    }

    /// The name of a value, which code has to be able to use: before a
    /// colon a keyword reads as a name, but that is for fields.
    fn value_name(&mut self) -> Parsed<Rc<str>> {
        match self.peek() {
            Tok::Ident(name) if lexer::is_keyword(name) => {
                Err(self.error(format!("{name} is a keyword, so only a field can have that name")))
            }
            _ => {
                let name = self.name()?;
                self.not_a_case(&name)?;
                Ok(name)
            }
        }
    }

    fn nest(&mut self) -> Parsed<()> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            return Err(self.wrong(format!("nested more than {MAX_NESTING} deep")));
        }
        Ok(())
    }

    /// Whether the tokens here are a dot and a capital letter: a case.
    fn dotted(&self, at: usize) -> bool {
        matches!(
            self.tokens[at..],
            [Token { tok: Tok::Dot, .. }, Token { tok: Tok::Ident(ref name), .. }, ..] if is_type_name(name)
        )
    }

    /// Whether a case is here: `.Folder`, `Kind.Folder`, or a name that is
    /// one without its dot.
    fn at_case(&self) -> bool {
        match self.peek() {
            Tok::Ident(name) => {
                self.bare.contains_key(name) || is_type_name(name) && self.dotted(self.at + 1)
            }
            _ => self.dotted(self.at),
        }
    }

    /// The case that is here ([`Parser::at_case`]).
    fn case(&mut self) -> Parsed<Box<CaseName>> {
        if self.eat(&Tok::Dot) {
            return Ok(CaseName::implied(self.name()?));
        }
        let name = self.name()?;
        if let Some(owner) = self.bare.get(&name) {
            return Ok(CaseName::of(owner.clone(), name.clone(), name));
        }
        self.expect(&Tok::Dot)?;
        let case = self.name()?;
        let shown = format!("{name}.{case}").into();
        Ok(CaseName::of(name, case, shown))
    }

    /// Fail if `name`, which something defined just before this token has,
    /// stands for a case.
    fn not_a_case(&self, name: &Rc<str>) -> Parsed<()> {
        match self.bare.get(name) {
            Some(owner) => Err(self.wrong(format!("{name} is {owner}.{name}: pick another name"))),
            None => Ok(()),
        }
    }

    /// Statements up to `end`, which is left for the caller.
    fn stmts(&mut self, end: &Tok) -> Parsed<Block> {
        let mut stmts = Vec::new();
        loop {
            while self.eat(&Tok::Newline) || self.eat(&Tok::Semi) {}
            if self.peek() == end || *self.peek() == Tok::Eof {
                return Ok(Block { stmts });
            }
            if self.at_fake() {
                self.fake()?;
            } else {
                let stmt = self.stmt()?;
                let made = self.made.drain(..).map(|def| Stmt {
                    pos: stmt.pos,
                    end: stmt.end,
                    public: stmt.public,
                    kind: StmtKind::Fn(def),
                });
                let made: Vec<Stmt> = made.collect();
                stmts.push(stmt);
                stmts.extend(made);
            }
            if !matches!(self.peek(), Tok::Newline | Tok::Semi) && self.peek() != end {
                return Err(self.unexpected("the end of the line or ;"));
            }
        }
    }

    fn block(&mut self) -> Parsed<Block> {
        self.nest()?;
        self.expect(&Tok::LBrace)?;
        let no_record = std::mem::replace(&mut self.no_record, false);
        let block = self.stmts(&Tok::RBrace)?;
        self.no_record = no_record;
        self.expect(&Tok::RBrace)?;
        self.nesting -= 1;
        Ok(block)
    }

    fn stmt(&mut self) -> Parsed<Stmt> {
        let pos = self.pos();
        let public = *self.peek() == Tok::Pub;
        if public {
            self.public()?;
        }
        let kind = self.stmt_kind()?;
        // The line of its last token.
        let end = self.tokens[self.at.saturating_sub(1)].line.max(pos.line);
        Ok(Stmt {
            pos,
            end,
            public,
            kind,
        })
    }

    /// `pub`, before what a module lets other files use.
    fn public(&mut self) -> Parsed<()> {
        if !self.shared {
            return Err(self.wrong(
                "pub marks what other files can use, and none can use this one's: it is for the modules of a package, and a library's lib.sq".into(),
            ));
        }
        if self.nesting > 0 {
            return Err(self.wrong("pub is for what is defined at the top level".into()));
        }
        self.next();
        match self.peek() {
            Tok::Var => Err(self.wrong(
                "a var is its module's to change: give others a pub function that reads or changes it".into(),
            )),
            Tok::Let if self.takes_apart(self.at + 1) => {
                Err(self.wrong("pub goes with one name: pub let x = ...".into()))
            }
            Tok::Impl => {
                Err(self
                    .wrong("an impl's methods can be called wherever the type is: it takes no pub".into()))
            }
            Tok::Let | Tok::Fn | Tok::Record | Tok::Class | Tok::Resource | Tok::Enum | Tok::Trait => Ok(()),
            _ => Err(self.unexpected("what pub marks: fn, let, record, class, resource, enum or trait")),
        }
    }

    fn stmt_kind(&mut self) -> Parsed<StmtKind> {
        match self.peek() {
            Tok::Let | Tok::Var => {
                let mutable = Mutable(self.next() == Tok::Var);
                let pos = self.pos();
                if self.takes_apart(self.at) {
                    if mutable.0 {
                        return Err(self.error(
                            "var takes nothing apart: let (a, b) = ... or let Point { x, y } = ..., then var c = a".into(),
                        ));
                    }
                    let pattern = self.pattern()?;
                    // With an else, it can be any pattern.
                    let unpacks = self.unpacks(&pattern);
                    self.expect(&Tok::Assign)?;
                    self.skip_newlines();
                    let value = self.expr()?;
                    if *self.peek_past_newlines() == Tok::Else {
                        return self.let_else(At::new(pos, pattern), value);
                    }
                    unpacks?;
                    return Ok(StmtKind::Unpack(pattern, value));
                }
                let name = self.value_name()?;
                let ty = if self.eat(&Tok::Colon) {
                    Some(self.ty()?)
                } else {
                    None
                };
                self.expect(&Tok::Assign)?;
                self.skip_newlines();
                let value = self.expr()?;
                if !mutable.0 && ty.is_none() && *self.peek_past_newlines() == Tok::Else {
                    // The checker says that a name always fits.
                    return self.let_else(At::new(pos, Pattern::Bind(name)), value);
                }
                Ok(StmtKind::Let(name, ty, value, mutable))
            }
            Tok::Record | Tok::Class | Tok::Resource | Tok::Enum => Ok(StmtKind::Type(self.type_def()?)),
            Tok::Trait => Ok(StmtKind::Trait(self.trait_def()?)),
            Tok::Impl => Ok(StmtKind::Impl(self.impl_def()?)),
            Tok::Provide | Tok::Interface if self.shared => Err(self.error(
                "what a package provides is in its main.sq: call this file's functions from a provide block there".into(),
            )),
            Tok::Provide | Tok::Interface => Err(self.error(
                "a provide or interface block goes at the top level of a file that starts with a package line, like `package squire:todo@0.1.0`".into(),
            )),
            Tok::Use => Err(self.error(
                "a use line goes at the top of a file, before any code, and only in a file built as a component (squire-mkimage builds it; the REPL cannot use a service yet)".into(),
            )),
            Tok::Pub => Err(self.wrong("pub is for what is defined at the top level".into())),
            Tok::Fn if matches!(self.tokens[self.at + 1].tok, Tok::Ident(_)) => {
                Ok(StmtKind::Fn(self.function()?))
            }
            Tok::Return => {
                self.next();
                if matches!(self.peek(), Tok::Newline | Tok::Semi | Tok::Comma | Tok::RBrace | Tok::Eof) {
                    Ok(StmtKind::Return(None))
                } else {
                    Ok(StmtKind::Return(Some(self.expr()?)))
                }
            }
            Tok::Yield => {
                self.next();
                Ok(StmtKind::Yield(self.expr()?))
            }
            Tok::Break => {
                self.next();
                Ok(StmtKind::Break)
            }
            Tok::Continue => {
                self.next();
                Ok(StmtKind::Continue)
            }
            Tok::Ident(word)
                if &**word == "test" && matches!(self.tokens[self.at + 1].tok, Tok::Str(_) | Tok::Interp(_)) =>
            {
                self.test()
            }
            _ => {
                let expr = self.expr()?;
                let op = match self.peek() {
                    Tok::Assign => None,
                    Tok::PlusAssign => Some(BinOp::Add),
                    Tok::MinusAssign => Some(BinOp::Sub),
                    Tok::StarAssign => Some(BinOp::Mul),
                    Tok::SlashAssign => Some(BinOp::Div),
                    Tok::AmpAssign => Some(BinOp::BitAnd),
                    Tok::PipeAssign => Some(BinOp::BitOr),
                    Tok::CaretAssign => Some(BinOp::BitXor),
                    Tok::ShlAssign => Some(BinOp::Shl),
                    Tok::ShrAssign => Some(BinOp::Shr),
                    _ => return Ok(StmtKind::Expr(expr)),
                };
                self.next();
                self.skip_newlines();
                let target = match expr.node {
                    Expr::Var(name) => Target::Var(name),
                    Expr::Index(list, index) => Target::Index(*list, *index),
                    Expr::Field(base, field) => Target::Field(*base, field),
                    _ => {
                        return Err(SyntaxError {
                            line: expr.pos.line,
                            col: expr.pos.col,
                            message: "can only assign to a variable, an element or a field, like x, xs[i] or c.count"
                                .into(),
                            incomplete: false,
                        });
                    }
                };
                Ok(StmtKind::Assign(target, op, self.expr()?))
            }
        }
    }

    /// `let pattern = value else { ... }`, before the `else`.
    fn let_else(&mut self, pattern: At<Pattern>, value: At<Expr>) -> Parsed<StmtKind> {
        self.skip_newlines();
        if self.nesting == 0 {
            return Err(self.wrong(
                "let ... else goes in a function or a loop, which its else leaves: at the top level, match on the value".into(),
            ));
        }
        self.expect(&Tok::Else)?;
        Ok(StmtKind::LetElse(pattern, value, self.block()?))
    }

    /// `test "name" { ... }`, at the word `test`.
    fn test(&mut self) -> Parsed<StmtKind> {
        if self.nesting > 0 {
            return Err(self.wrong("tests are defined at the top level, not inside a block".into()));
        }
        self.next();
        let Tok::Str(name) = self.peek().clone() else {
            return Err(self.wrong("a test's name is plain text, with no code in it".into()));
        };
        if self.tests.contains(&name) {
            return Err(self.wrong(format!("the file has two tests named {name:?}")));
        }
        self.tests.push(name.clone());
        self.next();
        let pos = self.pos();
        Ok(StmtKind::Test(name, At::new(pos, Expr::Block(self.block()?))))
    }

    /// `record NAME { ... }`, `class NAME { ... }` or `enum NAME { ... }`,
    /// at the keyword.
    fn type_def(&mut self) -> Parsed<Rc<TypeDef>> {
        let start = self.tokens[self.at].pos;
        let pos = self.pos();
        let keyword = self.next();
        let resource = keyword == Tok::Resource;
        let class = keyword == Tok::Class || resource;
        let record = keyword == Tok::Record || class;
        let name = self.name()?;
        self.not_a_case(&name)?;
        // `record Map<K: Key, V> { ... }`: its type parameters, and the
        // traits each must have.
        let mut generics = Vec::new();
        let mut bounds = Vec::new();
        self.type_params(&mut generics, &mut bounds)?;
        // `record Extent le { ... }`: its fields' places in Bytes.
        let order = match self.peek() {
            Tok::Ident(order) => Order::named(order),
            _ => None,
        };
        if order.is_some() {
            if !record || class || !generics.is_empty() {
                return Err(
                    self.wrong("only a plain record, with no type parameters, has a byte layout".into())
                );
            }
            self.next();
        }
        let mut places = Vec::new();
        self.expect(&Tok::LBrace)?;
        let mut names: Vec<Rc<str>> = Vec::new();
        let mut fields = Vec::new();
        let mut cases = Vec::new();
        let mut defaults = Vec::new();
        self.items(&Tok::RBrace, |p| {
            if record && !class && *p.peek() == Tok::Var {
                return Err(p.error(format!(
                    "a record's fields do not change: make {name} a class to give it var fields"
                )));
            }
            // A class's fields can be `var`, or say `let` to be plain.
            let mutable = class && matches!(p.peek(), Tok::Let | Tok::Var) && p.next() == Tok::Var;
            let item = p.name()?;
            if names.contains(&item) {
                return Err(p.error(format!(
                    "{name} has two {}s named {item}",
                    if record { "field" } else { "case" }
                )));
            }
            names.push(item.clone());
            if record {
                p.expect(&Tok::Colon)?;
                let ty = p.ty()?;
                if order.is_some() {
                    let place = p.place(&item, &ty, &places)?;
                    places.push(place);
                } else if matches!(p.peek(), Tok::Ident(at) if &**at == "at") {
                    return Err(p.wrong(format!(
                        "say the order of the numbers' bytes, for its fields to have places: record {name} le {{ ... }}, or be"
                    )));
                }
                fields.push((item.clone(), ty, Mutable(mutable)));
                if p.eat(&Tok::Assign) {
                    defaults.push((item, p.expr()?));
                }
            } else if p.eat(&Tok::LParen) {
                let ty = p.ty()?;
                if *p.peek() == Tok::Comma {
                    return Err(p.error(format!(
                        "a case holds one value in ( ): name several, like {item} {{ a: Int, b: Str }}"
                    )));
                }
                p.expect(&Tok::RParen)?;
                cases.push((item, Holds::One(ty)));
            } else if p.eat(&Tok::LBrace) {
                let mut fields: Vec<(Rc<str>, TypeExpr)> = Vec::new();
                p.items(&Tok::RBrace, |p| {
                    let field = p.name()?;
                    if fields.iter().any(|(f, _)| *f == field) {
                        return Err(p.error(format!("{item} has two fields named {field}")));
                    }
                    p.expect(&Tok::Colon)?;
                    fields.push((field, p.ty()?));
                    Ok(())
                })?;
                if fields.is_empty() {
                    return Err(p.wrong(format!("{item} has no fields: write just {item}")));
                }
                cases.push((item, Holds::Fields(fields)));
            } else {
                cases.push((item, Holds::Nothing));
            }
            Ok(())
        })?;
        let end = self.tokens[self.at - 1].pos + 1;
        if let Some(order) = order {
            if places.is_empty() {
                return Err(self.wrong(format!("{name} has no fields, so it has no byte layout")));
            }
            self.made = layout_functions(&layout::functions(&name, order, &places), pos.line)?;
        }
        Ok(Rc::new(TypeDef {
            name,
            generics,
            bounds,
            body: if resource {
                TypeBody::Resource(fields)
            } else if class {
                TypeBody::Class(fields)
            } else if record {
                TypeBody::Record(fields.into_iter().map(|(f, ty, _)| (f, ty)).collect())
            } else {
                TypeBody::Enum(cases)
            },
            defaults,
            source: self.source[start..end].into(),
            pos,
        }))
    }

    /// Where the field `name` of a byte layout is, after its type `ty`:
    /// `at 4`, or `at 8..24` for Bytes. `others` are the fields before it.
    fn place(&mut self, name: &Rc<str>, ty: &TypeExpr, others: &[layout::Field]) -> Parsed<layout::Field> {
        let Some(holds) = layout::Holds::of(ty) else {
            return Err(self.wrong(format!(
                "a field of a byte layout is an integer or Bytes: {name} is neither"
            )));
        };
        if !matches!(self.peek(), Tok::Ident(at) if &**at == "at") {
            return Err(self.unexpected(&format!("at, and the byte {name} is at")));
        }
        self.next();
        let start = self.offset()?;
        let end = match holds {
            layout::Holds::Number(width) => start.saturating_add(u64::from(width.bits() / 8)),
            layout::Holds::Bytes => {
                if !self.eat(&Tok::DotDot) {
                    return Err(self.unexpected(&format!(
                        "where {name} ends, like at {start}..{}",
                        start.saturating_add(16)
                    )));
                }
                self.offset()?
            }
        };
        if end > layout::MAX_SIZE {
            return Err(self.wrong(format!(
                "{name} ends past {}, the most Bytes can hold",
                layout::MAX_SIZE
            )));
        }
        if end <= start {
            return Err(self.wrong(format!("{name} has no bytes: its range is empty")));
        }
        if let Some(other) = others.iter().find(|o| start < o.bytes.end && o.bytes.start < end) {
            return Err(self.wrong(format!(
                "{name} (bytes {start}..{end}) overlaps {} (bytes {}..{})",
                other.name, other.bytes.start, other.bytes.end
            )));
        }
        Ok(layout::Field {
            name: name.clone(),
            holds,
            bytes: start..end,
        })
    }

    /// A byte's number in a layout.
    fn offset(&mut self) -> Parsed<u64> {
        let Tok::Int(at) = *self.peek() else {
            return Err(self.unexpected("a byte's number"));
        };
        self.next();
        Ok(at)
    }

    /// Items up to `end`, which this eats, each parsed by `item`, separated
    /// by commas or newlines.
    fn items(&mut self, end: &Tok, mut item: impl FnMut(&mut Self) -> Parsed<()>) -> Parsed<()> {
        self.nest()?;
        let no_record = std::mem::replace(&mut self.no_record, false);
        loop {
            self.skip_newlines();
            if self.eat(end) {
                break;
            }
            item(self)?;
            if !matches!(self.peek(), Tok::Comma | Tok::Newline) && self.peek() != end {
                return Err(self.unexpected(&format!(", or {end}")));
            }
            self.eat(&Tok::Comma);
        }
        self.no_record = no_record;
        self.nesting -= 1;
        Ok(())
    }

    fn ty(&mut self) -> Parsed<TypeExpr> {
        self.nest()?;
        let ty = if self.eat(&Tok::Fn) {
            self.expect(&Tok::LParen)?;
            let mut params = Vec::new();
            while *self.peek() != Tok::RParen {
                params.push(self.ty()?);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
            self.expect(&Tok::RParen)?;
            let ret = if self.eat(&Tok::Arrow) {
                Some(Box::new(self.ty()?))
            } else {
                None
            };
            TypeExpr::Fn(params, ret)
        } else if self.eat(&Tok::LParen) {
            let mut parts = Vec::new();
            self.items(&Tok::RParen, |p| {
                parts.push(p.ty()?);
                Ok(())
            })?;
            if parts.len() < 2 {
                return Err(self.wrong("a tuple type has two or more parts, like (Int, Str)".into()));
            }
            TypeExpr::Tuple(parts)
        } else {
            let name = self.name()?;
            let mut args = Vec::new();
            if self.eat(&Tok::Lt) {
                loop {
                    args.push(self.ty()?);
                    if !self.eat(&Tok::Comma) {
                        break;
                    }
                }
                self.close_angle()?;
            }
            TypeExpr::Named(name, args)
        };
        self.nesting -= 1;
        Ok(ty)
    }

    /// `fn [NAME] (params) [-> type] block`, at `fn`.
    fn function(&mut self) -> Parsed<Rc<FnDef>> {
        let start = self.tokens[self.at].pos;
        let pos = self.pos();
        self.expect(&Tok::Fn)?;
        let mut name = match self.peek() {
            Tok::Ident(_) => Some(self.name()?),
            _ => None,
        };
        let mut generics: Vec<Rc<str>> = Vec::new();
        let mut bounds: Vec<Vec<Rc<str>>> = Vec::new();
        if name.is_some() {
            self.type_params(&mut generics, &mut bounds)?;
        }
        // A method: `fn Type.name(self, ...)`, or `fn List<T>.name(self)`,
        // where the type's parameters are the function's first ones.
        let mut receiver = None;
        if let Some(ty) = &name
            && self.eat(&Tok::Dot)
        {
            let args = generics
                .iter()
                .map(|g| TypeExpr::Named(g.clone(), Vec::new()))
                .collect();
            receiver = Some(TypeExpr::Named(ty.clone(), args));
            let method = self.function_name()?;
            name = Some(format!("{ty}.{method}").into());
            self.type_params(&mut generics, &mut bounds)?;
        } else if let Some(name) = &name {
            self.lowercase(name)?;
        }
        let params = self.params(receiver.is_some(), false, name.is_some())?;
        let ret = self.ret()?;
        let symmetric = self.symmetric(&params)?;
        let requires = self.requires()?;
        let body = self.block_with(params.iter().map(|p| &p.name))?;
        // The closing brace is one byte.
        let end = self.tokens[self.at - 1].pos + 1;
        Ok(Rc::new(FnDef {
            name,
            receiver,
            generics,
            bounds,
            params,
            ret,
            symmetric,
            requires,
            body,
            source: self.source[start..end].into(),
            pos,
            builtin: None,
            layout: false,
        }))
    }

    /// The name of a method or a trait's function.
    fn function_name(&mut self) -> Parsed<Rc<str>> {
        let name = self.name()?;
        self.lowercase(&name)?;
        Ok(name)
    }

    /// Fail if a function's name, just before this token, is like a type's or
    /// a case's: `Kind.Folder(x)` makes a case.
    fn lowercase(&self, name: &str) -> Parsed<()> {
        match is_type_name(name) {
            true => Err(self.wrong(format!(
                "function names start with a lowercase letter, like {}",
                name[..1].to_lowercase() + &name[1..]
            ))),
            false => Ok(()),
        }
    }

    /// `(params)`. `self` may come first if `method`; it must if
    /// `need_self` (a trait's or impl's methods). Only `named` functions
    /// outside traits take `own` parameters.
    fn params(&mut self, method: bool, need_self: bool, named: bool) -> Parsed<Vec<Param>> {
        self.expect(&Tok::LParen)?;
        let mut params: Vec<Param> = Vec::new();
        while *self.peek() != Tok::RParen {
            let own = self.eat(&Tok::Own);
            if own && need_self {
                return Err(
                    self.error("a trait's methods lend their parameters: own is not for them yet".into())
                );
            }
            if own && !named {
                return Err(self.error("only named functions take own parameters".into()));
            }
            let name = self.value_name()?;
            if params.iter().any(|p| p.name == name) {
                return Err(self.error(format!("two parameters named {name}")));
            }
            if &*name == "self" && (!method || !params.is_empty()) {
                return Err(
                    self.error("self is a method's first parameter: fn Point.norm(self) -> Int".into())
                );
            }
            let ty = if self.eat(&Tok::Colon) {
                Some(self.ty()?)
            } else {
                None
            };
            let default = if self.eat(&Tok::Assign) {
                if !named && !need_self {
                    return Err(self.error(format!(
                        "only a named function's parameters can be optional: a call of a function value gives them all, {name} too"
                    )));
                }
                if ty.is_none() {
                    return Err(self.error(format!(
                        "give {name} its type before its default, like {name}: Int = 0"
                    )));
                }
                Some(self.expr()?)
            } else {
                if let Some(optional) = params.last().filter(|p| p.default.is_some()) {
                    return Err(self.error(format!(
                        "{name} is required, so it goes before {}, which has a default",
                        optional.name
                    )));
                }
                None
            };
            params.push(Param {
                name,
                ty,
                own,
                default,
                changes: false,
            });
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(&Tok::RParen)?;
        if need_self && params.first().is_none_or(|p| &*p.name != "self") {
            return Err(self.error("a method's first parameter is self: fn Point.norm(self) -> Int".into()));
        }
        Ok(params)
    }

    /// `symmetric(a, b)`, if there: neighbouring `params` of one type that
    /// the function treats alike.
    fn symmetric(&mut self, params: &[Param]) -> Parsed<Vec<Rc<str>>> {
        if !matches!(self.peek_past_newlines(), Tok::Ident(word) if &**word == "symmetric") {
            return Ok(Vec::new());
        }
        self.skip_newlines();
        self.next();
        self.expect(&Tok::LParen)?;
        let mut names: Vec<Rc<str>> = Vec::new();
        while *self.peek() != Tok::RParen {
            let name = self.name()?;
            let at = params.iter().position(|p| p.name == name);
            let Some(at) = at.filter(|_| &*name != "self") else {
                return Err(self.error(format!("symmetric names parameters, and {name} is not one")));
            };
            let param = &params[at];
            if param.default.is_some() {
                return Err(self.error(format!(
                    "{name} has a default, so a call names it anyway: leave it out of symmetric"
                )));
            }
            if let Some(last) = names.last()
                && (at == 0 || params[at - 1].name != *last || params[at - 1].ty != param.ty)
            {
                return Err(self.error(format!(
                    "symmetric is for parameters of one type side by side, in order: {last} and {name} are not"
                )));
            }
            names.push(name);
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(&Tok::RParen)?;
        if names.len() < 2 {
            return Err(self.wrong(
                "symmetric names two or more parameters that can be swapped, like symmetric(a, b)".into(),
            ));
        }
        Ok(names)
    }

    /// `requires Clock, Rng`, if there: the interfaces that have to be there
    /// to call the function.
    fn requires(&mut self) -> Parsed<Vec<At<Rc<str>>>> {
        if !matches!(self.peek_past_newlines(), Tok::Ident(word) if &**word == "requires") {
            return Ok(Vec::new());
        }
        self.skip_newlines();
        self.next();
        let mut names: Vec<At<Rc<str>>> = Vec::new();
        loop {
            let pos = self.pos();
            let name = match self.peek() {
                Tok::Ident(name) if is_type_name(name) => name.clone(),
                _ => {
                    return Err(self.wrong(
                        "requires names interfaces that a `use optional` line names, like requires Clock"
                            .into(),
                    ));
                }
            };
            if names.iter().any(|n| n.node == name) {
                return Err(self.wrong(format!("requires names {name} twice")));
            }
            self.next();
            names.push(At::new(pos, name));
            if !self.eat(&Tok::Comma) {
                return Ok(names);
            }
            self.skip_newlines();
        }
    }

    /// `-> type`, if there.
    fn ret(&mut self) -> Parsed<Option<TypeExpr>> {
        if self.eat(&Tok::Arrow) {
            Ok(Some(self.ty()?))
        } else {
            Ok(None)
        }
    }

    /// `<T, U: Show + Eq>`, if there, added to `generics` and `bounds`.
    fn type_params(&mut self, generics: &mut Vec<Rc<str>>, bounds: &mut Vec<Vec<Rc<str>>>) -> Parsed<()> {
        if !self.eat(&Tok::Lt) {
            return Ok(());
        }
        loop {
            let name = self.name()?;
            self.not_a_case(&name)?;
            if generics.contains(&name) {
                return Err(self.error(format!("two type parameters named {name}")));
            }
            let mut traits = Vec::new();
            if self.eat(&Tok::Colon) {
                loop {
                    let bound = self.name()?;
                    if !traits.contains(&bound) {
                        traits.push(bound);
                    }
                    if !self.eat(&Tok::Plus) {
                        break;
                    }
                }
            }
            generics.push(name);
            bounds.push(traits);
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.close_angle()
    }

    /// The `>` that closes `<...>` in a type. In `List<List<U8>>` the lexer
    /// saw a `>>`: take its first half and leave the second.
    fn close_angle(&mut self) -> Parsed<()> {
        if *self.peek() == Tok::Shr {
            let token = &mut self.tokens[self.at];
            token.tok = Tok::Gt;
            token.pos += 1;
            return Ok(());
        }
        self.expect(&Tok::Gt)
    }

    /// `trait NAME { fn ... }`, at `trait`.
    fn trait_def(&mut self) -> Parsed<Rc<TraitDef>> {
        let start = self.tokens[self.at].pos;
        let pos = self.pos();
        self.expect(&Tok::Trait)?;
        let name = self.name()?;
        self.not_a_case(&name)?;
        self.expect(&Tok::LBrace)?;
        let mut methods: Vec<TraitMethod> = Vec::new();
        // In a trait, `Self` is the type that has it: a type parameter
        // that has the trait.
        let receiver = TypeExpr::Named("Self".into(), Vec::new());
        let generics = ["Self".into()];
        let bounds = [vec![name.clone()]];
        self.items(&Tok::RBrace, |p| {
            if *p.peek() != Tok::Fn {
                return Err(p.unexpected("fn: a trait holds methods"));
            }
            let (def, default) = p.method(&name, &receiver, &generics, &bounds, false)?;
            if methods.iter().any(|m| m.def.name == def.name) {
                return Err(p.error(format!("{name} has two methods named {}", def.method_name())));
            }
            methods.push(TraitMethod { def, default });
            Ok(())
        })?;
        let end = self.tokens[self.at - 1].pos + 1;
        Ok(Rc::new(TraitDef {
            name,
            methods,
            source: self.source[start..end].into(),
            pos,
        }))
    }

    /// `impl [<T: Trait>] TRAIT for TYPE [<T>] { fn ... }`, at `impl`.
    fn impl_def(&mut self) -> Parsed<Rc<ImplDef>> {
        let start = self.tokens[self.at].pos;
        let pos = self.pos();
        self.expect(&Tok::Impl)?;
        let mut generics = Vec::new();
        let mut bounds = Vec::new();
        self.type_params(&mut generics, &mut bounds)?;
        let trait_name = self.name()?;
        self.expect(&Tok::For)?;
        let target = self.name()?;
        let mut args: Vec<Rc<str>> = Vec::new();
        if self.eat(&Tok::Lt) {
            loop {
                let arg = self.name()?;
                if !generics.contains(&arg) {
                    return Err(self.error(format!(
                        "an impl is for every {target}: write impl<T> {trait_name} for {target}<T> (one for {target}<{arg}> alone is not supported)"
                    )));
                }
                if args.contains(&arg) {
                    return Err(self.error(format!("{arg} is given twice: an impl is for every {target}")));
                }
                args.push(arg);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
            self.expect(&Tok::Gt)?;
        }
        if let Some(unused) = generics.iter().find(|g| !args.contains(g)) {
            return Err(self.error(format!(
                "the type parameter {unused} is not in {target}'s type: give it as {target}<{unused}>"
            )));
        }
        self.expect(&Tok::LBrace)?;
        let receiver = TypeExpr::Named(
            target.clone(),
            args.iter()
                .map(|a| TypeExpr::Named(a.clone(), Vec::new()))
                .collect(),
        );
        let mut methods: Vec<Rc<FnDef>> = Vec::new();
        self.items(&Tok::RBrace, |p| {
            if *p.peek() != Tok::Fn {
                return Err(p.unexpected("fn: an impl holds methods"));
            }
            let (def, _) = p.method(&target, &receiver, &generics, &bounds, true)?;
            if methods.iter().any(|m| m.name == def.name) {
                return Err(p.error(format!("two methods named {}", def.method_name())));
            }
            methods.push(def);
            Ok(())
        })?;
        let end = self.tokens[self.at - 1].pos + 1;
        Ok(Rc::new(ImplDef {
            trait_name,
            generics,
            bounds,
            target,
            args,
            methods,
            source: self.source[start..end].into(),
            pos,
        }))
    }

    /// `fn NAME [<generics>] (self, ...) [-> type] [block]`, at `fn`: a
    /// method of a trait or impl, named `owner.NAME`, whose type
    /// parameters are `generics` and then its own. Whether it has a body
    /// (an impl's methods must).
    fn method(
        &mut self,
        owner: &str,
        receiver: &TypeExpr,
        generics: &[Rc<str>],
        bounds: &[Vec<Rc<str>>],
        need_body: bool,
    ) -> Parsed<(Rc<FnDef>, bool)> {
        let start = self.tokens[self.at].pos;
        let pos = self.pos();
        self.expect(&Tok::Fn)?;
        let name = self.function_name()?;
        let mut generics = generics.to_vec();
        let mut bounds = bounds.to_vec();
        self.type_params(&mut generics, &mut bounds)?;
        let params = self.params(true, true, false)?;
        // A trait's method can't leave its result to inference: no result
        // is Nil.
        let ret = self.ret()?.or(Some(TypeExpr::Named("Nil".into(), Vec::new())));
        let symmetric = self.symmetric(&params)?;
        let requires = self.requires()?;
        if !requires.is_empty() {
            return Err(self.wrong(format!(
                "{owner}.{name} is a trait's method, which any code can call, so it cannot have requires: ask inside it, with if available {} {{ ... }}",
                requires[0].node
            )));
        }
        let body = if need_body || *self.peek() == Tok::LBrace {
            Some(self.block_with(params.iter().map(|p| &p.name))?)
        } else {
            None
        };
        let end = match body {
            Some(_) => self.tokens[self.at - 1].pos + 1,
            None => self.tokens[self.at].pos,
        };
        let has_body = body.is_some();
        Ok((
            Rc::new(FnDef {
                name: Some(format!("{owner}.{name}").into()),
                receiver: Some(receiver.clone()),
                generics,
                bounds,
                params,
                ret,
                symmetric,
                requires,
                body: body.unwrap_or_default(),
                source: self.source[start..end].trim_end().into(),
                pos,
                builtin: None,
                layout: false,
            }),
            has_body,
        ))
    }

    /// Whether a `fake Name {` starts here.
    fn at_fake(&self) -> bool {
        let next = |n: usize| self.tokens.get(self.at + n).map(|t| &t.tok);
        matches!(self.peek(), Tok::Ident(word) if &**word == "fake")
            && matches!(next(1), Some(Tok::Ident(_)))
            && matches!(next(2), Some(Tok::LBrace))
    }

    /// `fake Egress { ... }`, at the word `fake`: its functions come out as
    /// the static functions they stand in for (`fn Egress.connect`).
    fn fake(&mut self) -> Parsed<()> {
        if self.nesting > 0 {
            return Err(self.wrong("fakes are defined at the top level, not inside a block".into()));
        }
        let pos = self.pos();
        self.next();
        let name = self.name()?;
        if let Some(other) = self.fakes.iter().find(|f| f.name == name) {
            return Err(SyntaxError {
                line: pos.line,
                col: pos.col,
                ..self.wrong(format!(
                    "the file has two fakes of {name}: one is on line {}",
                    other.pos.line
                ))
            });
        }
        let mut stmts = self.block()?.stmts;
        for stmt in &mut stmts {
            match &mut stmt.kind {
                StmtKind::Let(..) | StmtKind::Unpack(..) | StmtKind::Type(_) | StmtKind::Impl(_) => {}
                StmtKind::Fn(def) => {
                    let def = Rc::get_mut(def).expect("just parsed");
                    if def.receiver.is_none() {
                        let own = def.name.as_ref().expect("a statement's function has a name");
                        def.name = Some(format!("{name}.{own}").into());
                        def.receiver = Some(TypeExpr::Named(name.clone(), Vec::new()));
                    }
                }
                _ => {
                    return Err(SyntaxError {
                        line: stmt.pos.line,
                        col: stmt.pos.col,
                        message: "a fake holds what stands in for the interface: functions, types, and the lets and vars they use".into(),
                        incomplete: false,
                    });
                }
            }
        }
        let end = self.tokens[self.at - 1].line;
        self.fakes.push(Fake {
            name,
            pos,
            end,
            stmts,
        });
        Ok(())
    }

    fn expr(&mut self) -> Parsed<At<Expr>> {
        self.nest()?;
        let expr = self.or();
        self.nesting -= 1;
        expr
    }

    fn or(&mut self) -> Parsed<At<Expr>> {
        let mut left = self.and()?;
        while *self.peek() == Tok::OrOr {
            let pos = self.pos();
            self.next();
            self.skip_newlines();
            left = At::new(pos, Expr::Or(Box::new(left), Box::new(self.and()?)));
        }
        Ok(left)
    }

    fn and(&mut self) -> Parsed<At<Expr>> {
        let mut left = self.comparison()?;
        while *self.peek() == Tok::AndAnd {
            let pos = self.pos();
            self.next();
            self.skip_newlines();
            left = At::new(pos, Expr::And(Box::new(left), Box::new(self.comparison()?)));
        }
        Ok(left)
    }

    fn comparison(&mut self) -> Parsed<At<Expr>> {
        let left = self.range()?;
        let op = match self.peek() {
            Tok::Eq => BinOp::Eq,
            Tok::Ne => BinOp::Ne,
            Tok::Lt => BinOp::Lt,
            Tok::Le => BinOp::Le,
            Tok::Gt => BinOp::Gt,
            Tok::Ge => BinOp::Ge,
            _ => return Ok(left),
        };
        let pos = self.pos();
        self.next();
        self.skip_newlines();
        let right = self.range()?;
        if matches!(
            self.peek(),
            Tok::Eq | Tok::Ne | Tok::Lt | Tok::Le | Tok::Gt | Tok::Ge
        ) {
            return Err(self.error("comparisons do not chain: use && between them".into()));
        }
        Ok(At::new(pos, Expr::Binary(op, Box::new(left), Box::new(right))))
    }

    fn range(&mut self) -> Parsed<At<Expr>> {
        let left = self.bit_or()?;
        let included = match self.peek() {
            Tok::DotDot => false,
            Tok::DotDotEq => true,
            _ => return Ok(left),
        };
        let pos = self.pos();
        self.next();
        self.skip_newlines();
        let mut right = self.bit_or()?;
        // A Range has no end of its own kind: `a..=b` is `a..b + 1`.
        if included {
            right = match right {
                At {
                    pos,
                    node: Expr::Int(n, _),
                } => At::new(pos, Expr::int(n + 1)),
                right => {
                    let one = At::new(right.pos, Expr::int(1));
                    At::new(pos, Expr::Binary(BinOp::Add, Box::new(right), Box::new(one)))
                }
            };
        }
        Ok(At::new(pos, Expr::Range(Box::new(left), Box::new(right))))
    }

    // Bit operators bind tighter than comparisons, as in Rust:
    // `flags & MASK == 0` is `(flags & MASK) == 0`.

    fn bit_or(&mut self) -> Parsed<At<Expr>> {
        self.binary_level(&[(Tok::Pipe, BinOp::BitOr)], Self::bit_xor)
    }

    fn bit_xor(&mut self) -> Parsed<At<Expr>> {
        self.binary_level(&[(Tok::Caret, BinOp::BitXor)], Self::bit_and)
    }

    fn bit_and(&mut self) -> Parsed<At<Expr>> {
        self.binary_level(&[(Tok::Amp, BinOp::BitAnd)], Self::shift)
    }

    fn shift(&mut self) -> Parsed<At<Expr>> {
        self.binary_level(&[(Tok::Shl, BinOp::Shl), (Tok::Shr, BinOp::Shr)], Self::sum)
    }

    /// Operands from `next`, joined left to right by the operators `ops`.
    fn binary_level(
        &mut self,
        ops: &[(Tok, BinOp)],
        next: fn(&mut Self) -> Parsed<At<Expr>>,
    ) -> Parsed<At<Expr>> {
        let mut left = next(self)?;
        while let Some((_, op)) = ops.iter().find(|(tok, _)| tok == self.peek()) {
            let pos = self.pos();
            self.next();
            self.skip_newlines();
            left = At::new(pos, Expr::Binary(*op, Box::new(left), Box::new(next(self)?)));
        }
        Ok(left)
    }

    fn sum(&mut self) -> Parsed<At<Expr>> {
        let mut left = self.product()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => return Ok(left),
            };
            let pos = self.pos();
            self.next();
            self.skip_newlines();
            left = At::new(pos, Expr::Binary(op, Box::new(left), Box::new(self.product()?)));
        }
    }

    fn product(&mut self) -> Parsed<At<Expr>> {
        let mut left = self.unary()?;
        loop {
            let op = match self.peek() {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::Percent => BinOp::Rem,
                _ => return Ok(left),
            };
            let pos = self.pos();
            self.next();
            self.skip_newlines();
            left = At::new(pos, Expr::Binary(op, Box::new(left), Box::new(self.unary()?)));
        }
    }

    fn unary(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        let op = match self.peek() {
            Tok::Minus => UnOp::Neg,
            Tok::Bang => UnOp::Not,
            Tok::Await => {
                self.next();
                self.nest()?;
                let operand = self.unary()?;
                self.nesting -= 1;
                return Ok(At::new(pos, Expr::Await(Box::new(operand))));
            }
            Tok::Ident(word)
                if &**word == "available"
                    && matches!(&self.tokens[self.at + 1].tok, Tok::Ident(name) if is_type_name(name)) =>
            {
                return self.available();
            }
            _ => return self.postfix(),
        };
        self.next();
        self.nest()?;
        let operand = self.unary()?;
        self.nesting -= 1;
        // `-128` is one number, so it can be an S8.
        if let (UnOp::Neg, Expr::Int(n, _)) = (op, &operand.node) {
            return Ok(At::new(pos, Expr::int(-n)));
        }
        Ok(At::new(pos, Expr::Unary(op, Box::new(operand))))
    }

    /// `available Clock`: a call of what says so. Not a part of `unary`, whose
    /// stack frame each level of nesting takes.
    #[inline(never)]
    fn available(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        self.next();
        let at = self.pos();
        let interface = At::new(at, Expr::Var(self.name()?));
        Ok(At::new(
            pos,
            Expr::Method(
                Box::new(interface),
                AVAILABLE.into(),
                Default::default(),
                Default::default(),
            ),
        ))
    }

    /// A list's items or a call's arguments, up to `end`, which this eats:
    /// each one, after what `before` reads.
    fn args(&mut self, end: &Tok, mut before: impl FnMut(&mut Self) -> Parsed<()>) -> Parsed<Vec<At<Expr>>> {
        let no_record = std::mem::replace(&mut self.no_record, false);
        let mut args = Vec::new();
        while self.peek() != end {
            before(self)?;
            let arg = self.expr()?;
            args.push(match &arg.node {
                Expr::Var(name) if !self.locals.contains(name) => builtin_value(arg),
                _ => arg,
            });
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(end)?;
        self.no_record = no_record;
        Ok(args)
    }

    /// A call's arguments, after its `(`: `url, body, headers: hs)`.
    fn call_args(&mut self) -> Parsed<Box<Args>> {
        let mut names = Vec::new();
        let given = self.args(&Tok::RParen, |p| {
            let pos = p.pos();
            let named = matches!(p.peek(), Tok::Ident(_)) && p.tokens[p.at + 1].tok == Tok::Colon;
            names.push(if named {
                let name = p.name()?;
                p.next();
                Some(At::new(pos, name))
            } else {
                None
            });
            Ok(())
        })?;
        Ok(Args::new(given, names))
    }

    /// A block whose code has the parameters or loop variable `names`.
    fn block_with<'n>(&mut self, names: impl IntoIterator<Item = &'n Rc<str>>) -> Parsed<Block> {
        let outer = self.locals.len();
        self.locals.extend(names.into_iter().cloned());
        let block = self.block();
        self.locals.truncate(outer);
        block
    }

    /// An expression where `Name {` starts a block, not a record.
    fn head(&mut self) -> Parsed<At<Expr>> {
        let no_record = std::mem::replace(&mut self.no_record, true);
        let expr = self.expr();
        self.no_record = no_record;
        expr
    }

    /// Skip the newlines here if a method call starts the next line:
    /// `xs\n  .map(f)`. (`.Red` there is a case, which starts a match's next
    /// arm.)
    fn skip_to_chain(&mut self) {
        let next = self.at + self.newlines();
        if self.tokens[next].tok == Tok::Dot && !self.dotted(next) {
            self.at = next;
        }
    }

    fn postfix(&mut self) -> Parsed<At<Expr>> {
        let mut expr = self.primary()?;
        let mut depth = 0;
        loop {
            self.skip_to_chain();
            let pos = self.pos();
            expr = match self.peek() {
                Tok::LParen => {
                    self.next();
                    // A call is where what it calls is: `f` in `f(x)`.
                    let pos = expr.pos;
                    let args = self.call_args()?;
                    At::new(pos, Expr::Call(Box::new(expr), args, Default::default()))
                }
                Tok::LBracket => {
                    self.next();
                    let index = self.expr()?;
                    self.expect(&Tok::RBracket)?;
                    At::new(pos, indexed(expr, index))
                }
                Tok::Dot => {
                    self.next();
                    // `x.f` and `x.f()` are where `f` is.
                    let pos = self.pos();
                    // `pair.0`: a tuple's part.
                    if let Tok::Int(n) = *self.peek() {
                        self.next();
                        At::new(pos, Expr::Field(Box::new(expr), n.to_string().into()))
                    } else {
                        let name = self.name()?;
                        let node = if self.eat(&Tok::LParen) {
                            Expr::Method(Box::new(expr), name, self.call_args()?, Default::default())
                        } else {
                            Expr::Field(Box::new(expr), name)
                        };
                        At::new(pos, node)
                    }
                }
                Tok::Question => {
                    self.next();
                    At::new(pos, Expr::Try(Box::new(expr)))
                }
                _ => break,
            };
            // Each of these nests the expression before it one deeper.
            depth += 1;
            self.nest()?;
        }
        self.nesting -= depth;
        Ok(expr)
    }

    /// The case that is here, with its named fields.
    fn case_made(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        let case = self.case()?;
        if !self.no_record && self.eat(&Tok::LBrace) {
            return self.record(pos, Maker::Case(case));
        }
        Ok(At::new(pos, Expr::Case(case)))
    }

    fn primary(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        let at = |node| Ok(At::new(pos, node));
        if self.at_case() {
            return self.case_made();
        }
        let expr = match self.peek().clone() {
            Tok::Int(n) => Expr::int(n.into()),
            Tok::Float(x) => Expr::Float(x),
            Tok::Char(c) => Expr::char(c),
            Tok::Str(s) => Expr::Str(s),
            Tok::True => Expr::Bool(true),
            Tok::False => Expr::Bool(false),
            Tok::Nil => Expr::Nil,
            Tok::Interp(pieces) => {
                self.next();
                return self.interpolation(pos, &pieces);
            }
            Tok::Ident(name)
                if !self.no_record && is_type_name(&name) && self.tokens[self.at + 1].tok == Tok::LBrace =>
            {
                self.next();
                self.next();
                return self.record(pos, Maker::Record(name));
            }
            Tok::Ident(name) => Expr::Var(name),
            Tok::LParen => {
                self.next();
                let no_record = std::mem::replace(&mut self.no_record, false);
                self.skip_newlines();
                let expr = self.expr()?;
                self.skip_newlines();
                if *self.peek() != Tok::Comma {
                    self.no_record = no_record;
                    self.expect(&Tok::RParen)?;
                    return Ok(expr);
                }
                // `(a, b)`: a tuple.
                self.nest()?;
                let mut parts = vec![expr];
                while self.eat(&Tok::Comma) {
                    self.skip_newlines();
                    if *self.peek() == Tok::RParen {
                        break;
                    }
                    parts.push(self.expr()?);
                    self.skip_newlines();
                }
                if parts.len() < 2 {
                    return Err(self.wrong("a tuple has two or more parts, like (1, \"a\")".into()));
                }
                self.expect(&Tok::RParen)?;
                self.nesting -= 1;
                self.no_record = no_record;
                return at(Expr::Tuple(parts));
            }
            Tok::LBracket => {
                self.next();
                return at(Expr::List(self.args(&Tok::RBracket, |_| Ok(()))?, Rc::default()));
            }
            Tok::LBrace => return at(Expr::Block(self.block()?)),
            Tok::Fn => return at(Expr::Fn(self.function()?)),
            Tok::If => return self.if_expr(),
            Tok::Match => return self.match_expr(),
            Tok::While => return self.while_expr(),
            Tok::For => return self.for_expr(),
            _ => return Err(self.unexpected("an expression")),
        };
        self.next();
        at(expr)
    }

    /// A record's fields, after `Name {`.
    fn record(&mut self, pos: Pos, name: Maker) -> Parsed<At<Expr>> {
        let mut fields: Vec<(Rc<str>, At<Expr>)> = Vec::new();
        let mut base = None;
        self.items(&Tok::RBrace, |p| {
            if base.is_some() {
                return Err(p.error("..base comes last in a record".into()));
            }
            if p.eat(&Tok::DotDot) {
                base = Some(Box::new(p.expr()?));
                return Ok(());
            }
            let field_pos = p.pos();
            let field = p.name()?;
            if fields.iter().any(|(f, _)| *f == field) {
                return Err(p.error(format!("{field} is given twice")));
            }
            // `Point { x, y }` is `Point { x: x, y: y }`.
            let value = if p.eat(&Tok::Colon) {
                p.skip_newlines();
                p.expr()?
            } else {
                At::new(field_pos, Expr::Var(field.clone()))
            };
            fields.push((field, value));
            Ok(())
        })?;
        Ok(At::new(pos, Expr::Record(name, fields, base, OnceCell::new())))
    }

    /// `while condition { ... }` or `while let pattern = value { ... }`, at
    /// `while`.
    fn while_expr(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        self.expect(&Tok::While)?;
        if !self.eat(&Tok::Let) {
            let cond = self.head()?;
            return Ok(At::new(pos, Expr::While(Box::new(cond), Rc::new(self.block()?))));
        }
        let pattern = Box::new(At::new(self.pos(), self.pattern()?));
        self.expect(&Tok::Assign)?;
        let value = self.head()?;
        let body = self.block_with(pattern.names())?;
        Ok(At::new(
            pos,
            Expr::WhileLet(pattern, Box::new(value), Rc::new(body)),
        ))
    }

    /// `for x in xs { ... }`, at `for`. (On its own, so that `primary`, which
    /// nests, takes less stack.)
    fn for_expr(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        self.next();
        // `for await x in it`: the loop can suspend as it asks
        // for items (and its head, as `for x in await ...`).
        let awaited = *self.peek() == Tok::Await;
        if awaited {
            self.next();
        }
        let unpack = match self.takes_apart(self.at) {
            true => {
                let pattern = self.pattern()?;
                self.unpacks(&pattern)?;
                Some(pattern)
            }
            false => None,
        };
        let name = match unpack {
            Some(_) => None,
            None => Some(self.name()?),
        };
        // `for x? in xs`: each item is a Result, whose Err leaves
        // the function.
        let tried = self.pos();
        let tries = self.eat(&Tok::Question);
        // A name no program can write, if the body starts with what
        // makes the program's names of it.
        let item: Rc<str> = match &name {
            Some(name) if !tries => name.clone(),
            _ => "(item)".into(),
        };
        self.expect(&Tok::In)?;
        let mut iter = self.head()?;
        if awaited {
            iter = At::new(iter.pos, Expr::Await(Box::new(iter)));
        }
        let mut body = self.block_with([name.as_ref().unwrap_or(&item)])?;
        let mut value = At::new(pos, Expr::Var(item.clone()));
        if tries {
            value = At::new(tried, Expr::Try(Box::new(value)));
        }
        let first = match (unpack, name) {
            (Some(pattern), _) => Some(StmtKind::Unpack(pattern, value)),
            (None, Some(name)) if tries => Some(StmtKind::Let(name, None, value, Mutable(false))),
            _ => None,
        };
        if let Some(kind) = first {
            body.stmts.insert(
                0,
                Stmt {
                    pos,
                    end: pos.line,
                    public: false,
                    kind,
                },
            );
        }
        Ok(At::new(
            pos,
            Expr::For(item, Box::new(iter), Rc::new(body), OnceCell::new()),
        ))
    }

    /// `match x { pattern => value, ... }`, at `match`.
    fn match_expr(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        self.expect(&Tok::Match)?;
        let subject = self.head()?;
        self.expect(&Tok::LBrace)?;
        let mut arms = Vec::new();
        self.items(&Tok::RBrace, |p| {
            let pos = p.pos();
            let pattern = p.pattern()?;
            let guard = if p.eat(&Tok::If) { Some(p.expr()?) } else { None };
            p.expect(&Tok::FatArrow)?;
            p.skip_newlines();
            let body = p.arm_body()?;
            arms.push(Arm {
                pattern,
                guard,
                body,
                pos,
            });
            Ok(())
        })?;
        if arms.is_empty() {
            return Err(self.error("a match needs at least one arm: pattern => value".into()));
        }
        Ok(At::new(pos, Expr::Match(Box::new(subject), arms, Form::Match)))
    }

    /// What a match's arm gives: a value, or a `return`, `break` or
    /// `continue`, which is short for a block of just that.
    fn arm_body(&mut self) -> Parsed<At<Expr>> {
        if !matches!(self.peek(), Tok::Return | Tok::Break | Tok::Continue) {
            return self.expr();
        }
        let stmt = self.stmt()?;
        Ok(At::new(stmt.pos, Expr::Block(Block { stmts: vec![stmt] })))
    }

    /// A pattern, or several between `|`s.
    fn pattern(&mut self) -> Parsed<Pattern> {
        let first = self.one_pattern()?;
        if *self.peek() != Tok::Pipe {
            return Ok(first);
        }
        let mut either = vec![first];
        while self.eat(&Tok::Pipe) {
            self.skip_newlines();
            either.push(self.one_pattern()?);
        }
        Ok(Pattern::Or(either))
    }

    fn one_pattern(&mut self) -> Parsed<Pattern> {
        self.nest()?;
        if let Some(range) = self.range_pattern()? {
            self.nesting -= 1;
            return Ok(Pattern::Range(range));
        }
        if self.at_case() {
            let case = self.case()?;
            let pattern = if self.eat(&Tok::LBrace) {
                Pattern::Fields(self.fields_pattern(Maker::Case(case))?)
            } else if self.eat(&Tok::LParen) {
                let inner = self.pattern()?;
                self.expect(&Tok::RParen)?;
                Pattern::Case(case, Some(Box::new(inner)))
            } else {
                Pattern::Case(case, None)
            };
            self.nesting -= 1;
            return Ok(pattern);
        }
        let pattern = match self.next() {
            Tok::Ident(name) if &*name == "_" => Pattern::Any,
            Tok::Ident(name) if is_type_name(&name) => {
                if !self.eat(&Tok::LBrace) {
                    self.at -= 1;
                    return Err(
                        self.wrong(format!("in a pattern, a case has a dot before its name: .{name}"))
                    );
                }
                Pattern::Fields(self.fields_pattern(Maker::Record(name))?)
            }
            Tok::Ident(name) => Pattern::Bind(name),
            Tok::Int(n) => Pattern::Int(n.into()),
            Tok::Minus => match self.next() {
                Tok::Int(n) => Pattern::Int(-i128::from(n)),
                _ => return Err(self.unexpected("a number after -")),
            },
            Tok::Char(c) => Pattern::Char(c),
            Tok::Str(s) => Pattern::Str(s),
            Tok::True => Pattern::Bool(true),
            Tok::False => Pattern::Bool(false),
            Tok::LParen => {
                let mut parts = Vec::new();
                self.items(&Tok::RParen, |p| {
                    parts.push(p.pattern()?);
                    Ok(())
                })?;
                if parts.len() < 2 {
                    return Err(self.wrong("a tuple pattern has two or more parts, like (a, _)".into()));
                }
                Pattern::Tuple(parts)
            }
            tok => {
                if tok != Tok::Eof {
                    self.at -= 1;
                }
                return Err(self.unexpected("a pattern (a case like .Red or Some(x), a record like Point { x, y }, a value, a name, a tuple or _)"));
            }
        };
        self.nesting -= 1;
        Ok(pattern)
    }

    /// A range, if the pattern here is one.
    fn range_pattern(&mut self) -> Parsed<Option<RangePattern>> {
        let dots = match (self.peek(), &self.tokens[self.at..]) {
            (Tok::Minus, [_, _, dots, ..]) => &dots.tok,
            (Tok::Int(_) | Tok::Char(_), [_, dots, ..]) => &dots.tok,
            (tok, _) => tok,
        };
        let included = match dots {
            Tok::DotDot => false,
            Tok::DotDotEq => true,
            _ => return Ok(None),
        };
        let start = self.range_end()?;
        self.next();
        let end = self.range_end()?;
        let ((Some((_, chars)), _) | (None, Some((_, chars)))) = (start, end) else {
            return Err(self.unexpected("where the range starts or ends (.. alone is for a record's fields)"));
        };
        if end.is_none() && included {
            return Err(self.unexpected("the end of the range, after ..="));
        }
        if end.is_some_and(|(_, other)| other != chars) {
            return Err(self.wrong("a range is between two numbers, or between two characters".into()));
        }
        let range = RangePattern {
            chars,
            start: start.map(|(n, _)| n),
            end: end.map(|(n, _)| n),
            included,
        };
        if chars && !included && range.end.is_some() {
            let with = RangePattern {
                included: true,
                ..range
            };
            return Err(self.wrong(format!(
                "{range} leaves out its last character: write {with} (characters take only ..=)"
            )));
        }
        if let (Some(start), Some(last)) = (range.start, range.last())
            && start > last
        {
            return Err(self.wrong(format!("nothing is in {range}: a range goes from low to high")));
        }
        Ok(Some(range))
    }

    /// An end of a range in a pattern, if it has one here, and whether it
    /// is a character.
    fn range_end(&mut self) -> Parsed<Option<(i128, bool)>> {
        let end = match *self.peek() {
            Tok::Int(n) => (n.into(), false),
            Tok::Char(c) => (u32::from(c).into(), true),
            Tok::Minus => {
                self.next();
                match *self.peek() {
                    Tok::Int(n) => (-i128::from(n), false),
                    _ => return Err(self.unexpected("a number after -")),
                }
            }
            _ => return Ok(None),
        };
        self.next();
        Ok(Some(end))
    }

    /// A pattern's fields, after `Name {`.
    fn fields_pattern(&mut self, name: Maker) -> Parsed<FieldsPattern> {
        let mut fields: Vec<(Rc<str>, Pattern)> = Vec::new();
        let mut rest = false;
        self.items(&Tok::RBrace, |p| {
            if rest {
                return Err(p.error(".. comes last in a pattern".into()));
            }
            if p.eat(&Tok::DotDot) {
                rest = true;
                return Ok(());
            }
            let field = p.name()?;
            if fields.iter().any(|(f, _)| *f == field) {
                return Err(p.error(format!("{field} is matched twice")));
            }
            // `Point { x, y }` is `Point { x: x, y: y }`.
            let pattern = if p.eat(&Tok::Colon) {
                p.skip_newlines();
                p.pattern()?
            } else {
                Pattern::Bind(field.clone())
            };
            fields.push((field, pattern));
            Ok(())
        })?;
        Ok(FieldsPattern { name, fields, rest })
    }

    /// Whether the token at `at`, after a `let` or `for`, starts a pattern,
    /// not a name.
    fn takes_apart(&self, at: usize) -> bool {
        match &self.tokens[at].tok {
            Tok::LParen | Tok::Int(_) | Tok::Minus | Tok::Char(_) | Tok::Str(_) | Tok::True | Tok::False => {
                true
            }
            Tok::Dot => self.dotted(at),
            Tok::Ident(name) => match self.tokens[at + 1].tok {
                Tok::Pipe => true,
                Tok::LBrace | Tok::LParen | Tok::Dot => is_type_name(name),
                _ => self.bare.contains_key(name),
            },
            _ => false,
        }
    }

    /// Fail unless `pattern`, just parsed, is what `let` and `for` take a
    /// tuple or a record apart into, like `(a, _, (b, c))` or
    /// `Point { x, y: _ }`. Only names and `_`, so it always fits (the
    /// checker sees that a name with fields is a record's, not a case's).
    fn unpacks(&self, pattern: &Pattern) -> Parsed<()> {
        fn check(p: &Pattern) -> bool {
            match p {
                Pattern::Any | Pattern::Bind(_) => true,
                Pattern::Tuple(parts) => parts.iter().all(check),
                Pattern::Fields(pattern) => pattern.fields.iter().all(|(_, p)| check(p)),
                _ => false,
            }
        }
        let mut names = pattern.names();
        names.sort();
        if let Some(twice) = names.windows(2).find(|w| w[0] == w[1]) {
            return Err(self.wrong(format!("{} is named twice", twice[0])));
        }
        if !check(pattern) {
            return Err(self.wrong(
                "let and for take a tuple or a record apart into names and _, like (a, _) or Point { x, y }: match on it to look at its parts".into(),
            ));
        }
        if names.is_empty() {
            return Err(self.wrong(
                "this takes a value apart into no names: use it as it is (drop(x) ends a resource)".into(),
            ));
        }
        Ok(())
    }

    /// The pieces of an interpolated string: its code parsed.
    fn interpolation(&mut self, pos: Pos, pieces: &[lexer::Piece]) -> Parsed<At<Expr>> {
        let mut out = Vec::new();
        for piece in pieces {
            out.push(match piece {
                lexer::Piece::Text(text) => Piece::Text(text.clone()),
                lexer::Piece::Code(code, at) => {
                    // The code is lexed on its own: its places are
                    // counted from where it is in the string.
                    let shift = at.col - 1;
                    let mut tokens = lex(code).map_err(|e| SyntaxError {
                        line: at.line,
                        col: e.col + shift,
                        ..e
                    })?;
                    for token in &mut tokens {
                        token.line = at.line;
                        token.col += shift;
                        // A string in the code: its code is here too.
                        if let Tok::Interp(pieces) = &token.tok {
                            let placed: Vec<lexer::Piece> = pieces
                                .iter()
                                .map(|piece| match piece {
                                    lexer::Piece::Code(code, inner) => {
                                        lexer::Piece::Code(code.clone(), Pos::new(at.line, inner.col + shift))
                                    }
                                    text => text.clone(),
                                })
                                .collect();
                            token.tok = Tok::Interp(placed.into());
                        }
                    }
                    let mut parser = Parser {
                        source: code,
                        tokens,
                        at: 0,
                        nesting: self.nesting,
                        no_record: false,
                        locals: self.locals.clone(),
                        tests: Vec::new(),
                        fakes: Vec::new(),
                        shared: false,
                        made: Vec::new(),
                        bare: self.bare.clone(),
                    };
                    // The string is closed: more lines cannot finish its code.
                    let complete = |e: SyntaxError| SyntaxError {
                        incomplete: false,
                        ..e
                    };
                    let expr = parser.expr().map_err(complete)?;
                    if *parser.peek() != Tok::Eof {
                        return Err(
                            parser.error(format!("expected }} in the string, found {}", parser.peek()))
                        );
                    }
                    Piece::Code(expr)
                }
            });
        }
        Ok(At::new(pos, Expr::Interp(out)))
    }

    /// `if cond { ... } [else ...]` or `if let pattern = value { ... }
    /// [else ...]`, at `if`.
    fn if_expr(&mut self) -> Parsed<At<Expr>> {
        let pos = self.pos();
        self.expect(&Tok::If)?;
        if self.eat(&Tok::Let) {
            return self.if_let(pos);
        }
        let cond = self.head()?;
        let then = self.block()?;
        let otherwise = self.otherwise()?.map(Box::new);
        Ok(At::new(pos, Expr::If(Box::new(cond), then, otherwise)))
    }

    /// `if let`, after the `let`: a match with an arm for the pattern and
    /// one for the rest.
    fn if_let(&mut self, pos: Pos) -> Parsed<At<Expr>> {
        let at = self.pos();
        let pattern = self.pattern()?;
        self.expect(&Tok::Assign)?;
        let value = self.head()?;
        let then = At::new(self.pos(), Expr::Block(self.block_with(pattern.names())?));
        let (form, otherwise) = match self.otherwise()? {
            Some(otherwise) => (Form::IfLetElse, otherwise),
            None => (Form::IfLet, At::new(pos, Expr::Nil)),
        };
        let rest = Arm {
            guard: None,
            pattern: Pattern::Any,
            pos: otherwise.pos,
            body: otherwise,
        };
        let fits = Arm {
            guard: None,
            pattern,
            pos: at,
            body: then,
        };
        Ok(At::new(pos, Expr::Match(Box::new(value), vec![fits, rest], form)))
    }

    /// What comes after an `if`'s block: `else { ... }` or `else if ...`,
    /// if there is one.
    fn otherwise(&mut self) -> Parsed<Option<At<Expr>>> {
        if *self.peek_past_newlines() != Tok::Else {
            return Ok(None);
        }
        self.skip_newlines();
        self.next();
        self.nest()?;
        let otherwise = match self.peek() {
            Tok::If => self.if_expr()?,
            _ => At::new(self.pos(), Expr::Block(self.block()?)),
        };
        self.nesting -= 1;
        Ok(Some(otherwise))
    }
}

/// The argument `expr`, where the name of a built-in function is a
/// function that calls it: `u32` in `xs.iter().map(u32)` is
/// `fn(x) { u32(x) }`, which the checker, the interpreter and the compiler
/// then take as any other. Only a parameter or a loop's variable can have
/// a built-in function's name too ([`Parser::locals`]), and `expr` is not
/// one.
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
                kind: StmtKind::Expr(At::new(pos, call)),
            }],
        },
        source: name.clone(),
        pos,
        builtin: Some(name),
        layout: false,
    };
    At::new(pos, Expr::Fn(Rc::new(def)))
}

/// `base[index]`: an item, or with a range written there a part, which is
/// short for `base.slice(start: a, end: b)`. On its own, so that nested
/// expressions take less stack.
#[inline(never)]
fn indexed(base: At<Expr>, index: At<Expr>) -> Expr {
    let base = Box::new(base);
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

/// Whether `name` starts as types and interfaces do.
fn is_type_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
