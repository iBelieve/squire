//! Diagnostics: an error with a stable code, a place (a line and a
//! column) and a message, for
//! tools and agents that act on them (`squire check --json`), and the
//! explanation of each code (`squire explain CODE`, `:explain CODE` in the
//! REPL).
//!
//! The checker and the parser make errors as messages. The code of a message
//! comes from one table, `lang/parser/codes.sq`, which has the explanations
//! too.

use crate::ast::{Block, StmtKind};
use crate::check::Checker;
use crate::front;
use crate::front::wire::Fix;
use crate::lexer::{Pos, SyntaxError};
use crate::package::{Source, Wrong};
use crate::prove::Proofs;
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
    let blocks = [prelude.block, program];
    let mistakes = match prove {
        true => crate::prove::errors(&source, &checker, &blocks, public(&blocks[1])),
        false => Vec::new(),
    };
    let mut checked = Checked {
        todos: with_todos(Vec::new(), &checker),
        // Those that use a library call what it marks `pub`.
        called: source.is_library().then(Vec::new),
        with_tests: None,
        mistakes,
        checker,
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
pub fn mistakes(proofs: &Proofs) -> Vec<Diagnostic> {
    let error = |(at, what): &(Pos, String)| Diagnostic::new(Kind::Type, *at, what.clone());
    proofs.never().iter().map(error).collect()
}

/// The error that stops the build of code with one, if there is any.
pub fn mistake(proofs: &Proofs) -> Option<String> {
    let (at, what) = proofs.never().first()?;
    Some(format!("type error: line {}: {what}", at.line))
}

/// A file's own code, parsed and checked with no errors.
pub struct Checked {
    /// The `todo()`s in it, which are no error outside CI.
    pub todos: Vec<Diagnostic>,
    /// The contracts that are never true somewhere, if asked for.
    pub mistakes: Vec<Diagnostic>,
    /// What other components call, unless nothing says what is only there for its tests.
    pub called: Option<Vec<String>>,
    /// What checked it, which knows its types.
    pub checker: Checker,
    /// What checked it with its fakes and its files of tests, if it has any.
    pub with_tests: Option<Checker>,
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
    }

    /// Every error in it: its `todo()`s, its [`mistakes`](Self::mistakes), what only its
    /// tests use, and its repeats, in line order.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        let checker = self.with_tests.as_ref().unwrap_or(&self.checker);
        let problems = checker.problems(self.called.as_deref(), true);
        let problems = problems.into_iter().map(Diagnostic::from);
        let mut found: Vec<Diagnostic> = self.todos.iter().chain(&self.mistakes).cloned().collect();
        found.extend(problems);
        found.sort_by_key(|d| (d.line, d.col));
        found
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

    fn code(message: &str) -> &'static str {
        classify(Kind::Type, message).name
    }

    #[test]
    fn messages_get_their_codes() {
        for (message, want) in [
            ("x is never used: use it, delete it, or name it _x", "unused-name"),
            ("n never changes: define it with let n = ...", "var-never-changes"),
            (
                "x is already defined on line 1: pick another name for this one",
                "shadowed-name",
            ),
            (
                "the Int g(...) gives is not used: use it, or drop it on purpose with let _ = ...",
                "unused-value",
            ),
            (
                "this never runs: the code on line 2 leaves the block first",
                "unreachable-code",
            ),
            (
                "xs is not a var, so the list in it cannot change: define it with var xs = ...",
                "frozen-list",
            ),
            (
                "ys could change the list it is given, but xs never changes: give it a copy: list(xs)",
                "list-stays",
            ),
            ("x should be Int, not Str", "type-mismatch"),
            (
                "const A is worked out as the program is built, so it only works with values, but calls f, which prints",
                "comptime",
            ),
            (
                "const A reads L, through g, which is set as the program starts, after the build: make it a const too, or work it out inside the const",
                "comptime",
            ),
            (
                "const F goes into the program as a value, so it holds only data, not a function",
                "comptime",
            ),
            (
                "const B cannot be worked out as the program is built: reading x.bin: No such file or directory",
                "comptime",
            ),
            ("comptime assert failed: one is two", "comptime"),
            (
                "f has a copy for each type that it is called with, so code can only call it: write fn(x) { f(x) } for a function that does",
                "comptime-type",
            ),
            (
                "nothing calls f, and its code is checked for each type that it is called with: call it, or remove it",
                "comptime-type",
            ),
            (
                "a field that comptime for gives has g.name, not g.size",
                "comptime-type",
            ),
            (
                "SIZE is data fixed before the program runs, so it is a const: const SIZE = ...",
                "use-const",
            ),
            (
                "embed_bytes: embed_bytes reads a file as the program is built, so it goes in a const: const DATA = embed_bytes(\"data.bin\")",
                "comptime",
            ),
            ("nope is not defined", "undefined"),
            (
                "_ is no name: it drops a value on purpose, so give the value a name to use it",
                "undefined",
            ),
            (
                "List<Int> has no method map: map is a method of Iter, so write xs.iter().map(...)",
                "undefined",
            ),
            ("Iter.sum works on Iter<Int>, not Iter<Str>", "type-mismatch"),
            (
                "it is an Iter, used once, so it cannot be a var: let it = ...",
                "iter-rules",
            ),
            (
                "f was moved on line 1, so it cannot be used after that",
                "resource-moved",
            ),
            (
                "xs was moved on line 1, so it cannot be used after that: to keep using it, move a copy there: list(xs)",
                "list-moved",
            ),
            (
                "k.xs is a var field, so what it holds stays in it: keep a copy: list(k.xs)",
                "list-stays",
            ),
            (
                "xs is lent to this function, so the list cannot go where it could change: take it with own xs, or give a copy: list(xs)",
                "list-lent",
            ),
            (
                "row is an item of a list, so it cannot go where it could change: give a copy: list(row)",
                "list-lent",
            ),
            (
                "only some of the patterns between | name x: name it in each, or write _ for it",
                "either-pattern",
            ),
            (
                "x is a different type in the patterns between |, Int and Str: use another name in an arm of its own",
                "either-pattern",
            ),
            (
                "'é' is more than one byte, so it is not a U8: only an ASCII character can be one",
                "type-mismatch",
            ),
            (
                "this match does not cover None: add an arm for it",
                "not-exhaustive",
            ),
            (
                "? returns early, so it works only inside a function",
                "control-flow",
            ),
            ("print is built in: pick another name", "reserved-name"),
            (
                "lines 9-14 repeat lines 2-7 (6 code lines; a repeat may have at most 4): move them into a function and call it from both places",
                "duplicate-code",
            ),
            (
                "parse has a CRAP score of 42.0, and it must be below 30: its complexity is 6, and tests take 0 of the 10 ways it can go: test more of it",
                "risky-code",
            ),
            (
                "no test calls Todos.add, which other components can call: write a test that does",
                "untested-export",
            ),
            (
                "Clock.now needs Clock, which may be missing (its use line says optional): put this in if available Clock { ... }, or in a function with requires available Clock",
                "optional-interface",
            ),
            ("anything new", "type"),
        ] {
            assert_eq!(code(message), want, "{message}");
        }
        assert_eq!(classify(Kind::Syntax, "x is never used").name, "syntax");
    }

    #[test]
    fn every_code_has_a_name_of_its_own_and_an_explanation() {
        let mut names: Vec<&str> = all().map(|c| c.name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
        for code in all() {
            assert!(
                !code.explain.is_empty() && !code.title.is_empty(),
                "{}",
                code.name
            );
            assert!(find(code.name).is_some());
        }
    }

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
