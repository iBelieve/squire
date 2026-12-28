//! Diagnostics: an error with a stable code, a place (a line and a
//! column) and a message, for
//! tools and agents that act on them (`squire check --json`), and the
//! explanation of each code (`squire explain CODE`, `:explain CODE` in the
//! REPL).
//!
//! The checker and the parser make errors as messages. The code of a message
//! comes from one table, `lang/parser/codes.sq`, which has the explanations
//! too.

use crate::ast::{Block, FnDef, Node, StmtKind};
use crate::check::Checker;
use crate::front;
use crate::front::wire::{Findings, Fix, Mistake};
use crate::lexer::{Pos, SyntaxError};
use crate::package::{Source, Wrong};
use crate::testing::{Suite, TestCode};
use std::collections::HashSet;
use std::fmt::Write;
use std::rc::Rc;
use std::sync::OnceLock;

/// Whether an error is in the text (syntax) or in what it means (type).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Syntax,
    Type,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Syntax => "syntax",
            Kind::Type => "type",
        }
    }
}

/// One error: where it is, its code and what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: Kind,
    pub code: &'static str,
    pub line: u32,
    /// The column, in characters, from 1: where on the line the code the
    /// error is about starts (an operator's own place, for one; the
    /// name, for `x.f`). 1 for an error about a whole line.
    pub col: u32,
    pub message: String,
}

impl Diagnostic {
    pub fn new(kind: Kind, pos: Pos, message: String) -> Diagnostic {
        Diagnostic {
            kind,
            code: classify(kind, &message),
            line: pos.line,
            col: pos.col,
            message,
        }
    }

    /// An error whose code does not come from its message.
    pub fn coded(kind: Kind, code: &'static str, pos: Pos, message: String) -> Diagnostic {
        Diagnostic {
            kind,
            code,
            line: pos.line,
            col: pos.col,
            message,
        }
    }

    /// An error that came as text: `type error: line 3: ...`, `syntax
    /// error: ...` or any other (a type error on line 1, where a
    /// component's file names what it is).
    pub fn from_message(text: &str) -> Diagnostic {
        let (kind, rest) = match text.strip_prefix("syntax error: ") {
            Some(rest) => (Kind::Syntax, rest),
            None => (Kind::Type, text.strip_prefix("type error: ").unwrap_or(text)),
        };
        let numbered = rest
            .strip_prefix("line ")
            .and_then(|r| r.split_once(": "))
            .and_then(|(n, message)| Some((n.parse().ok()?, message)));
        match numbered {
            Some((line, message)) => Diagnostic::new(kind, Pos::line(line), message.to_string()),
            None => Diagnostic::new(kind, Pos::line(1), rest.to_string()),
        }
    }

    pub fn syntax(error: &SyntaxError) -> Diagnostic {
        Diagnostic::new(Kind::Syntax, error.at(), error.message.clone())
    }

    /// As text, without a file: `type error: line 3: ...`.
    pub fn text(&self) -> String {
        format!("{} error: line {}: {}", self.kind.name(), self.line, self.message)
    }

    /// As a person reads it: `file:3:7: type error[unused-name]: ...`.
    pub fn show(&self, file: &str) -> String {
        format!(
            "{file}:{}:{}: {} error[{}]: {}",
            self.line,
            self.col,
            self.kind.name(),
            self.code,
            self.message
        )
    }

    /// As one JSON object, for tools, with the edits of its fix if it has
    /// one: each says what to write instead of the text from `line` and `col`
    /// to `end_line` and `end_col`.
    pub fn json(&self, file: &str, fix: Option<&Fix>) -> String {
        let fix = fix.map_or(String::new(), |fix| {
            let edits: Vec<String> = fix
                .edits
                .iter()
                .map(|e| {
                    format!(
                        "{{\"line\":{},\"col\":{},\"end_line\":{},\"end_col\":{},\"text\":{}}}",
                        e.start.line,
                        e.start.col,
                        e.end.line,
                        e.end.col,
                        json_str(&e.text)
                    )
                })
                .collect();
            format!(
                ",\"fix\":{{\"title\":{},\"edits\":[{}]}}",
                json_str(&fix.title),
                edits.join(",")
            )
        });
        format!(
            "{{\"file\":{},\"line\":{},\"col\":{},\"kind\":\"{}\",\"code\":\"{}\",\"message\":{}{fix}}}",
            json_str(file),
            self.line,
            self.col,
            self.kind.name(),
            self.code,
            json_str(&self.message)
        )
    }
}

/// `text` as a JSON string.
pub fn json_str(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Every error in `source`, a program (top-level code, no world line):
/// a syntax error alone, or every type error, in line order.
/// Then, once it has no other errors, every repeat of
/// 5 code lines or more (`lang/parser/dupes.sq`).
pub fn check_program(source: impl Into<Source>) -> Vec<Diagnostic> {
    match checked_program(source, true) {
        Ok(checked) => checked.diagnostics(),
        Err(errors) => errors,
    }
}

/// `source`, a program (or a library), parsed and checked; or its errors (a syntax
/// error alone, or every type error and `todo()`, in line order). With
/// `prove`, the contracts that are never true somewhere are errors too: that
/// takes longer.
pub fn checked_program(source: impl Into<Source>, prove: bool) -> Result<Checked, Vec<Diagnostic>> {
    let source = source.into();
    let (mut checker, prelude) = Checker::new();
    (source.read_for(&mut checker, &HashSet::new())).map_err(Wrong::diagnostics)?;
    let program = match source.check(&mut checker, None, true) {
        Ok(checked) => checked.block,
        Err(refusal) => {
            let found = refusal.problems.into_iter().map(Diagnostic::from);
            return Err(with_todos(found.collect(), &checker));
        }
    };
    if let Err(problem) =
        crate::comptime::build(&mut checker, &[&prelude.block, &program], Some(source.embed()))
    {
        return Err(with_todos(vec![Diagnostic::from(problem)], &checker));
    }
    let blocks = vec![prelude.block, program];
    let mistakes = match prove {
        true => errors_of_contracts(&source, &checker, &blocks[1], public(&blocks[1])),
        false => Vec::new(),
    };
    let mut checked = Checked {
        todos: with_todos(Vec::new(), &checker),
        // Those that use a library call what it marks `pub`.
        called: source.is_library().then(Vec::new),
        with_tests: None,
        tests: source.is_for_tests().then(|| TestCode {
            source: source.clone(),
            blocks,
            world: None,
        }),
        mistakes,
        checker: Rc::new(checker),
    };
    if source.leaves_out_tests() {
        checked.add_tests(checked_program(source.for_tests(), prove)?);
    }
    Ok(checked)
}

/// The names of the functions that a program, or a library, marks `pub`.
pub fn public(program: &Block) -> Vec<Rc<str>> {
    let public = program.stmts.iter().filter(|stmt| stmt.public);
    public
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Fn(def) => def.name.clone(),
            _ => None,
        })
        .collect()
}

/// An error for each contract that is never true somewhere.
pub fn mistakes(findings: &Findings) -> Vec<Diagnostic> {
    let error = |one: &Mistake| {
        let at = Pos {
            line: one.at.line,
            col: one.at.col,
        };
        Diagnostic::new(Kind::Type, at, one.what.clone())
    };
    findings.never.iter().map(error).collect()
}

/// An error for each contract in `program`, the code of `source`, which
/// `checker` checked last, that is never true somewhere. `roots` are the
/// functions that other code calls. With its tests, the code is only proved if
/// their files have functions with contracts, as that takes long and it is
/// proved without them too.
pub(crate) fn errors_of_contracts(
    source: &Source,
    checker: &Checker,
    program: &Block,
    mut roots: Vec<Rc<str>>,
) -> Vec<Diagnostic> {
    if source.is_for_tests() {
        // Nothing but the tests may call these.
        let more = program.stmts.iter().filter_map(|stmt| match &stmt.kind {
            StmtKind::Fn(def) if source.is_in_tests(stmt.pos.line) && has_contracts(def) => def.name.clone(),
            _ => None,
        });
        let before = roots.len();
        roots.extend(more);
        if roots.len() == before {
            return Vec::new();
        }
    }
    // The build of its consts worked, so they are what a program can be built with.
    crate::compile::prove(checker, &roots, false).map_or_else(|_| Vec::new(), |found| mistakes(&found))
}

fn has_contracts(def: &FnDef) -> bool {
    let mut found = false;
    crate::ast::walk(&def.body, true, &mut |node, _| {
        found |= matches!(node, Node::Stmt(StmtKind::Contract(_)));
    });
    found
}

/// The error that stops the build of code with one, if there is any.
pub fn mistake(findings: &Findings) -> Option<String> {
    let Mistake { at, what } = findings.never.first()?;
    Some(format!("type error: line {}: {what}", at.line))
}

/// A file's own code, parsed and checked with no errors.
pub struct Checked {
    /// The `todo()`s in it, which are no error outside CI.
    pub todos: Vec<Diagnostic>,
    /// The contracts that are never true somewhere, if asked for.
    pub mistakes: Vec<Diagnostic>,
    /// What other components call, unless nothing says what it has to use: a program of one
    /// file can have more, as code at the prompt does.
    pub called: Option<Vec<String>>,
    /// What checked it, which knows its types.
    pub checker: Rc<Checker>,
    /// What checked it with its fakes and its files of tests, if it has any.
    pub with_tests: Option<Rc<Checker>>,
    /// The code that it checked then.
    pub(crate) tests: Option<TestCode>,
}

impl Checked {
    /// Add what checking the same code with its tests found.
    pub(crate) fn add_tests(&mut self, tests: Checked) {
        self.todos = tests.todos;
        for one in tests.mistakes {
            if !self.mistakes.contains(&one) {
                self.mistakes.push(one);
            }
        }
        self.called = tests.called;
        self.with_tests = Some(tests.checker);
        self.tests = tests.tests;
    }

    /// Its tests, to run, if it was checked with fakes or files of tests. Only once:
    /// from then on, what checked it is what checked it with them.
    pub fn suite(&mut self) -> Option<Suite> {
        let checker = self.with_tests.clone()?;
        // All that checked it without them can go: whatever is kept as tests run is gone
        // through each time that their memory is collected.
        self.checker = checker.clone();
        Some(self.tests.take()?.suite(checker))
    }

    /// Every error in it: its `todo()`s, its [`mistakes`](Self::mistakes), what it does
    /// not use, arms that should be one, and its repeats, in line order.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut found: Vec<Diagnostic> = self.todos.iter().chain(&self.mistakes).cloned().collect();
        found.extend(self.problems(true));
        found.sort_by_key(|d| (d.line, d.col));
        found
    }

    /// What it does not use, or only its tests do, and arms that should be one.
    pub fn unused(&self) -> Vec<Diagnostic> {
        self.problems(false)
    }

    /// That, and its repeats if asked for.
    fn problems(&self, repeated: bool) -> Vec<Diagnostic> {
        let checker = self.with_tests.as_ref().unwrap_or(&self.checker);
        let found = checker.problems(self.called.as_deref(), repeated);
        found.into_iter().map(Diagnostic::from).collect()
    }
}

/// What a `todo()` left in says.
pub const TODO_MESSAGE: &str = "todo() marks code not written yet: write it, then delete the todo()";

/// `found` with an error for each `todo()` the checker saw in the last
/// input, in line order.
pub fn with_todos(mut found: Vec<Diagnostic>, checker: &Checker) -> Vec<Diagnostic> {
    for &pos in checker.todos() {
        found.push(Diagnostic::new(Kind::Type, pos, TODO_MESSAGE.into()));
    }
    found.sort_by_key(|d| (d.line, d.col));
    found
}

/// The error that stops a build in CI of code with a `todo()` in it, if
/// the checker saw one in the last input.
pub fn todo_error(checker: &Checker) -> Option<String> {
    let line = checker.todos().first()?.line;
    Some(format!("type error: line {line}: {TODO_MESSAGE} (CI refuses it)"))
}

/// Whether this runs in CI (`CI` is set, as GitHub Actions and most CI
/// services set it, and is not `false` or `0`): there a `todo()` is an
/// error that fails `squire check` and the build (squire-mkimage, and
/// `squire build` on the host), so none ships. Elsewhere (on your
/// machine, in the REPL, on the device) it builds and runs, and
/// `squire check` lists it without failing.
pub fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "false" && v != "0")
}

/// The code a message of `kind` has.
pub fn classify(kind: Kind, message: &str) -> &'static str {
    if kind == Kind::Syntax {
        return SYNTAX;
    }
    let code = front::classify(message);
    let (name, _) = codes().iter().find(|(name, _)| *name == code).expect("it is one");
    name
}

/// The name and the title of each code (`lang/parser/codes.sq`).
pub fn codes() -> &'static [(String, String)] {
    static CODES: OnceLock<Vec<(String, String)>> = OnceLock::new();
    CODES.get_or_init(front::codes)
}

/// The code of an error in the text.
const SYNTAX: &str = "syntax";
/// That of the errors in data files, which [`crate::data`] finds.
pub const DATA_FILE: &str = "data-file";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_show_and_print_as_json() {
        let d = Diagnostic::new(Kind::Type, Pos::new(3, 7), "say \"hi\"\n\tand go".into());
        assert_eq!(d.code, "type");
        assert_eq!(d.show("a.sq"), "a.sq:3:7: type error[type]: say \"hi\"\n\tand go");
        assert_eq!(
            d.json("a.sq", None),
            r#"{"file":"a.sq","line":3,"col":7,"kind":"type","code":"type","message":"say \"hi\"\n\tand go"}"#
        );
        let source = Source::from("fn f() -> Int { var x = 1; x }");
        let found = check_program(&source);
        assert_eq!(
            found[0].json("a.sq", source.fix(&found[0]).as_ref()),
            r#"{"file":"a.sq","line":1,"col":17,"kind":"type","code":"var-never-changes","message":"x never changes: define it with let x = ...","fix":{"title":"make it a let","edits":[{"line":1,"col":17,"end_line":1,"end_col":20,"text":"let"}]}}"#
        );
        assert_eq!(json_str("\u{1}é"), "\"\\u0001é\"");
        let d = Diagnostic::from_message("type error: line 4: x is never used: use it");
        assert_eq!((d.kind, d.line, d.col, d.code), (Kind::Type, 4, 1, "unused-name"));
        let d = Diagnostic::from_message("syntax error: line 2: expected )");
        assert_eq!(
            (d.kind, d.line, d.code, d.message.as_str()),
            (Kind::Syntax, 2, "syntax", "expected )")
        );
        let d = Diagnostic::from_message("the world exports run, so the file needs a function run");
        assert_eq!((d.line, d.code), (1, "world-export"));
    }

    #[test]
    fn each_todo_is_an_error_of_its_own() {
        let source = "fn f(a: Int) -> Int {\n  todo()\n}\nlet x: Str = 1\nfn g() { todo(\"later\") }\n";
        let found: Vec<(u32, &str)> = check_program(source).iter().map(|d| (d.line, d.code)).collect();
        assert_eq!(found, [(2, "todo"), (4, "type-mismatch"), (5, "todo")]);
        // A build in CI refuses it, so none ships; elsewhere it builds.
        let unfinished = source.split("let x").next().unwrap();
        let err = crate::compile::build(unfinished, true, false).unwrap_err();
        assert_eq!(err, format!("type error: line 2: {TODO_MESSAGE} (CI refuses it)"));
        assert_eq!(Diagnostic::from_message(&err).code, "todo");
        assert!(crate::compile::build(unfinished, false, false).is_ok());
    }

    #[test]
    fn a_program_reports_every_error() {
        let source = "fn a() -> Int { let x = 1; 2 }\n\
                      fn b() -> Int { \"s\" }\n\
                      let y = nope\n\
                      fn c() -> Int { y + 1 }\n\
                      fn d() -> Int { var n = 1; n }\n";
        let found: Vec<(u32, u32, &str)> = check_program(source)
            .iter()
            .map(|d| (d.line, d.col, d.code))
            .collect();
        // y fits anything once its line fails: c has no error of its own.
        assert_eq!(
            found,
            [
                (1, 17, "unused-name"),
                (2, 17, "type-mismatch"),
                (3, 9, "undefined"),
                (5, 17, "var-never-changes")
            ]
        );
        // Each use of it, whatever its type.
        let source = "let y = nope\nfn c() -> Int { y + 1 }\nfn d() -> Str { y }\n";
        let found: Vec<(u32, &str)> = check_program(source).iter().map(|d| (d.line, d.code)).collect();
        assert_eq!(found, [(1, "undefined")]);
        // An error found in a function before the one that ends its check.
        let source =
            "fn f() -> Int {\n  fn g() -> Int {\n    let x = 1\n    2\n  }\n  let _ = g()\n  \"s\"\n}\n";
        let found: Vec<(u32, &str)> = check_program(source).iter().map(|d| (d.line, d.code)).collect();
        assert_eq!(found, [(3, "unused-name"), (7, "type-mismatch")]);
        let syntax = check_program("fn f( {");
        assert_eq!(
            (syntax.len(), syntax[0].kind, syntax[0].code, syntax[0].col),
            (1, Kind::Syntax, "syntax", 7)
        );
        assert!(check_program("print(1)").is_empty());
    }

    #[test]
    fn errors_point_at_the_code_they_are_about() {
        let at = |source: &str| -> Vec<(u32, u32, &'static str)> {
            check_program(source)
                .iter()
                .map(|d| (d.line, d.col, d.code))
                .collect()
        };
        // An operator: where it is.
        assert_eq!(at("let s = 1 + \"a\"\nprint(s)"), [(1, 11, "type-mismatch")]);
        // A name, deep in an expression.
        assert_eq!(at("print([1, 2, nope].len())"), [(1, 14, "undefined")]);
        // A method: its name.
        assert_eq!(at("let n = \"abc\"\n  .nope()\nprint(n)"), [(2, 4, "undefined")]);
        // An argument of the wrong type.
        assert_eq!(
            at("fn f(a: Int) -> Int { a }\nprint(f(\"x\"))"),
            [(2, 9, "type-mismatch")]
        );
        // In a string's code, with characters (not bytes) counted.
        assert_eq!(at("print(\"é {nope}\")"), [(1, 11, "undefined")]);
        // In a string inside a string's code.
        assert_eq!(
            at("fn f(s: Str) -> Str { s }\nprint(\"ab {f(\"{nope}\")}\")"),
            [(2, 16, "undefined")]
        );
        // Syntax errors too.
        let syntax = check_program("let x = (1 +\n  ]");
        assert_eq!((syntax[0].line, syntax[0].col), (2, 3));
    }
}
