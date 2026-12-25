//! Functions, types and variables that only tests use.
//!
//! They are no part of the program, so they go in a file of tests
//! ([`crate::package`]), and one in the program's own code is an error. It is
//! a function that the program never comes to, from what others call and what
//! runs by itself, but some test does; or a type or variable that only such
//! code names. (One that nothing uses at all is not reported here.)
//!
//! Not everything says who calls it: a trait's methods, a `drop`, what reads a
//! data file (`from_sqd`) and the functions that the compiler writes always
//! count as called. So do a library's `pub` items.

use crate::ast::{Block, Callee, Expr, FnDef, Node, Stmt, StmtKind, walk, walk_expr, walk_stmt};
use crate::diag::{Diagnostic, Kind};
use crate::lexer::{Piece, Pos, Tok, lex};
use crate::package::{Source, own_name};
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::rc::Rc;

/// The errors in `program`, the checked code of `source`'s own files with their
/// tests, whose text is `text`. `called` names what other components call, and
/// `fakes` are the lines of the fakes.
pub fn found(
    source: &Source,
    text: &str,
    program: &Block,
    called: &[Rc<str>],
    fakes: &[RangeInclusive<u32>],
) -> Vec<Diagnostic> {
    let for_tests = |stmt: &Stmt| {
        let line = stmt.pos.line;
        matches!(stmt.kind, StmtKind::Test(..))
            || source.is_in_tests(line)
            || fakes.iter().any(|lines| lines.contains(&line))
    };
    let mut functions: HashMap<&str, &FnDef> = HashMap::new();
    let mut own: Vec<&FnDef> = Vec::new();
    let mut roots: HashSet<&str> = called.iter().map(|name| &**name).collect();
    let mut tests: HashSet<&str> = HashSet::new();
    for stmt in &program.stmts {
        let is_test = for_tests(stmt);
        match &stmt.kind {
            StmtKind::Fn(def) => {
                let name = name_of(def);
                functions.insert(name, def);
                let by_itself = def.layout
                    || def.is_check()
                    || [".drop", ".from_sqd"].iter().any(|end| name.ends_with(end));
                match (is_test, by_itself || (source.is_library() && stmt.public)) {
                    (true, _) => _ = tests.insert(name),
                    (false, true) => _ = roots.insert(name),
                    (false, false) => own.push(def),
                }
            }
            StmtKind::Test(_, body) => walk_expr(body, true, &mut |node, _| {
                tests.extend(named(node));
            }),
            _ => {
                let into = if is_test { &mut tests } else { &mut roots };
                match &stmt.kind {
                    StmtKind::Impl(def) => {
                        for method in &def.methods {
                            walk(&method.body, true, &mut |node, _| into.extend(named(node)));
                        }
                    }
                    StmtKind::Trait(def) => {
                        for method in &def.methods {
                            walk(&method.def.body, true, &mut |node, _| into.extend(named(node)));
                        }
                    }
                    _ => walk_stmt(stmt, true, &mut |node, _| into.extend(named(node))),
                }
            }
        }
    }
    // What a function that nothing uses calls cannot go to the tests either.
    let tested = reached(&functions, tests);
    roots.extend(
        own.iter()
            .map(|def| name_of(def))
            .filter(|name| !tested.contains(name)),
    );
    let reached = reached(&functions, roots);
    own.retain(|def| tested.contains(name_of(def)) && !reached.contains(name_of(def)));
    let error = |pos: Pos, name: &str, verb: &str| {
        let name = own_name(name);
        let message = format!(
            "only tests {verb} {name}: move it to {}, with the tests that {verb} it",
            source.tests_for(pos.line)
        );
        Diagnostic::new(Kind::Type, pos, message)
    };
    let functions: HashSet<&str> = own.iter().map(|def| name_of(def)).collect();
    let mut found: Vec<Diagnostic> = own
        .iter()
        .map(|def| error(def.pos, name_of(def), "call"))
        .collect();
    // The rest go by what the code says, and not by what it means: another
    // thing of the same name counts as a use, so it can only miss one.
    let words = Words::new(text);
    let types: HashSet<&str> = program
        .stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Type(def) => Some(&*def.name),
            _ => None,
        })
        .collect();
    let mut unsure: Vec<Unsure> = Vec::new();
    let mut live: Vec<&Stmt> = Vec::new();
    let mut in_tests: HashSet<&str> = HashSet::new();
    for stmt in &program.stmts {
        let name = match &stmt.kind {
            StmtKind::Let(name, ..) if &**name != "_" => Some(name),
            StmtKind::Type(def) => Some(&def.name),
            StmtKind::Trait(def) => Some(&def.name),
            // Code can use one for another's type without naming that.
            StmtKind::Impl(def) if types.contains(&*def.target) => Some(&def.target),
            _ => None,
        };
        let only_tested = matches!(&stmt.kind, StmtKind::Fn(def) if functions.contains(name_of(def)));
        if for_tests(stmt) || only_tested {
            in_tests.extend(words.of(stmt));
        } else if let Some(name) = name
            && !called.contains(name)
            && !(source.is_library() && stmt.public)
        {
            unsure.push(Unsure {
                name: own_name(name),
                stmt,
            });
        } else {
            live.push(stmt);
        }
    }
    while let Some(stmt) = live.pop() {
        let used: HashSet<&str> = words.of(stmt).collect();
        let (now, left) = unsure.into_iter().partition(|one| used.contains(one.name));
        unsure = left;
        let now: Vec<Unsure> = now;
        live.extend(now.iter().map(|one| one.stmt));
    }
    // What is left can use each other.
    loop {
        let before = in_tests.len();
        for one in &unsure {
            if in_tests.contains(one.name) {
                in_tests.extend(words.of(one.stmt));
            }
        }
        if in_tests.len() == before {
            break;
        }
    }
    let defines = |one: &&Unsure| !matches!(one.stmt.kind, StmtKind::Impl(_)) && in_tests.contains(one.name);
    found.extend(
        unsure
            .iter()
            .filter(defines)
            .map(|one| error(one.stmt.pos, one.name, "use")),
    );
    found
}

/// A type, a trait or a variable that the program may not use, or an `impl`
/// for such a type.
struct Unsure<'a> {
    name: &'a str,
    stmt: &'a Stmt,
}

/// The names in the program's text, by line.
struct Words(Vec<(u32, Rc<str>)>);

impl Words {
    fn new(text: &str) -> Words {
        let mut words = Words(Vec::new());
        for token in lex(text).expect("the code was read already") {
            match token.tok {
                Tok::Ident(name) => words.0.push((token.line, name)),
                Tok::Interp(pieces) => {
                    for piece in pieces.iter() {
                        if let Piece::Code(code, _) = piece {
                            let names = code.split(|c: char| !c.is_alphanumeric() && c != '_');
                            words.0.extend(names.map(|name| (token.line, name.into())));
                        }
                    }
                }
                _ => {}
            }
        }
        words
    }

    /// Those in `stmt`. (The tokens are in order.)
    fn of(&self, stmt: &Stmt) -> impl Iterator<Item = &str> {
        let first = self.0.partition_point(|(line, _)| *line < stmt.pos.line);
        let last = self.0.partition_point(|(line, _)| *line <= stmt.end);
        self.0[first..last.max(first)].iter().map(|(_, name)| &**name)
    }
}

/// The functions that the code comes to from `from`.
fn reached<'a>(functions: &HashMap<&'a str, &'a FnDef>, from: HashSet<&'a str>) -> HashSet<&'a str> {
    let mut next: Vec<&str> = from.iter().copied().collect();
    let mut seen = from;
    while let Some(name) = next.pop() {
        if let Some(def) = functions.get(name) {
            walk(&def.body, true, &mut |node, _| {
                if let Some(name) = named(node)
                    && seen.insert(name)
                {
                    next.push(name);
                }
            });
        }
    }
    seen
}

/// What `node` names that can be a function.
fn named<'a>(node: Node<'a>) -> Option<&'a str> {
    match node {
        Node::Expr(
            Expr::Var(name)
            | Expr::Call(_, _, Some(name))
            | Expr::Method(_, _, _, Callee::Method(name) | Callee::Static(name)),
        ) => Some(&**name),
        _ => None,
    }
}

fn name_of(def: &FnDef) -> &str {
    def.name
        .as_deref()
        .expect("a function at the top level has a name")
}
