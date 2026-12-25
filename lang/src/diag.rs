//! Diagnostics: an error with a stable code, a place (a line and a
//! column) and a message, for
//! tools and agents that act on them (`squire check --json`), and the
//! explanation of each code (`squire explain CODE`, `:explain CODE` in the
//! REPL).
//!
//! The checker and the parser still make errors as messages. The code of
//! a message comes from [`classify`], one table here, so the code of an
//! error and its explanation sit side by side. Every error the tests make
//! must have a code of its own: `tests.rs` fails on [`OTHER`].

use crate::ast::{Block, StmtKind};
use crate::check::Checker;
use crate::dupes;
use crate::fix::Fix;
use crate::lexer::{Pos, SyntaxError};
use crate::package::{Source, Wrong};
use crate::prove::Proofs;
use std::collections::HashSet;
use std::fmt::Write;
use std::rc::Rc;

/// A kind of error, named so that it never changes.
pub struct Code {
    /// The stable name, like `unused-name`.
    pub name: &'static str,
    /// What it is, in a few words.
    pub title: &'static str,
    /// Why it is an error, and how to fix it, with an example.
    pub explain: &'static str,
    /// Parts of messages of this kind (any one matches).
    patterns: &'static [&'static str],
}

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
            code: classify(kind, &message).name,
            line: pos.line,
            col: pos.col,
            message,
        }
    }

    /// An error whose code does not come from its message.
    pub fn coded(kind: Kind, code: &Code, pos: Pos, message: String) -> Diagnostic {
        Diagnostic {
            kind,
            code: code.name,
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
/// [`dupes::LIMIT`] code lines or more ([`dupes`]).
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
    let read = (source.read_for(&mut checker, &HashSet::new())).map_err(Wrong::diagnostics)?;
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
    let mut blocks = vec![prelude.block, program];
    let mistakes = match prove {
        true => crate::prove::errors(&source, &checker, &blocks, public(&blocks[1])),
        false => Vec::new(),
    };
    let program = source.own_code(blocks.pop().expect("the program"));
    let mut checked = Checked {
        todos: with_todos(Vec::new(), &checker),
        source: read.text,
        program,
        with_tests: None,
        mistakes,
        checker,
    };
    if source.leaves_out_tests() {
        checked.add_tests(checked_program(source.for_tests(), prove)?);
    } else if source.is_library() {
        let found = crate::only_tests::found(&source, &checked.source, &checked.program, &[], &[]);
        checked.mistakes.extend(found);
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

/// A file's own code, parsed and checked with no errors: what the checks
/// over the code as written (duplicate code) take.
pub struct Checked {
    /// The text the code was parsed from.
    pub source: String,
    pub program: Block,
    /// Both with its fakes and its files of tests, if it has any.
    pub with_tests: Option<(String, Block)>,
    /// The `todo()`s in it, which are no error outside CI.
    pub todos: Vec<Diagnostic>,
    /// What is in it that only tests use, and the contracts that are never
    /// true somewhere, if asked for.
    pub mistakes: Vec<Diagnostic>,
    /// What checked it, which knows its types.
    pub checker: Checker,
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
        self.with_tests = Some((tests.source, tests.program));
    }

    /// Every error in it: its `todo()`s, its [`mistakes`](Self::mistakes) and
    /// its repeats, in line order.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut found = self.todos.clone();
        found.extend(self.mistakes.clone());
        let (source, program) = match &self.with_tests {
            Some((source, program)) => (source, program),
            None => (&self.source, &self.program),
        };
        found.extend(dupes::diagnostics(source, program));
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
pub fn classify(kind: Kind, message: &str) -> &'static Code {
    if kind == Kind::Syntax {
        return &SYNTAX;
    }
    CODES
        .iter()
        .find(|code| code.patterns.iter().any(|p| contains_words(message, p)))
        .unwrap_or(&OTHER)
}

/// Whether `message` has `pattern` in it, and not as part of a longer
/// name: `resource` is in "a resource cannot", not in "resource_count is
/// not defined". A message holds the program's names, so a code must
/// not depend on them.
fn contains_words(message: &str, pattern: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let starts_word = pattern.starts_with(word);
    let ends_word = pattern.ends_with(word);
    message.match_indices(pattern).any(|(at, _)| {
        let before = message[..at].chars().next_back();
        let after = message[at + pattern.len()..].chars().next();
        !(starts_word && before.is_some_and(word)) && !(ends_word && after.is_some_and(word))
    })
}

/// The code named `name`.
pub fn find(name: &str) -> Option<&'static Code> {
    std::iter::once(&SYNTAX)
        .chain(CODES.iter())
        .chain(std::iter::once(&DATA_FILE))
        .chain(std::iter::once(&OTHER))
        .find(|code| code.name == name)
}

/// Every code, for a list of them.
pub fn all() -> impl Iterator<Item = &'static Code> {
    std::iter::once(&SYNTAX)
        .chain(CODES.iter())
        .chain(std::iter::once(&DATA_FILE))
        .chain(std::iter::once(&OTHER))
}

/// The text `squire explain` shows for `code`.
pub fn explain(code: &Code) -> String {
    format!("{}: {}\n\n{}\n", code.name, code.title, code.explain)
}

pub static SYNTAX: Code = Code {
    name: "syntax",
    title: "the text is not Squire",
    explain: "The parser could not read this. The message says what it expected and what it found.\n\
              Squire's syntax is close to Kotlin and Rust: fn f(x: Int) -> Int { x + 1 }, let, var, if, while,\n\
              for x in xs, match, records, enums, \"strings with {code}\".",
    patterns: &[],
};

/// A type error no code covers yet. The tests fail when one turns up.
pub static OTHER: Code = Code {
    name: "type",
    title: "a type error without a code of its own",
    explain: "This error has no code of its own yet. The message says what is wrong and how to fix it.",
    patterns: &[],
};

/// The code of the errors in data files, which [`crate::data`] finds.
pub static DATA_FILE: Code = Code {
    name: "data-file",
    title: "a data file (.sqd) that is not what its schema says",
    explain: "A data file holds one record, its schema: each line sets a field, as `field: value`, or\n\
              adds an item to one that is a List, as `field value`. If the items are records, that value is\n\
              the field called name, and the others go in braces. A field without a default must be set,\n\
              once, to a value of its type.\n\n\
              description: \"Files on the disk\"\n\
              provide Files\n\
              provide Zones { restricted: true }",
    patterns: &[],
};

/// The codes of type errors, most specific first: the first whose pattern
/// a message contains is its code.
static CODES: &[Code] = &[
    Code {
        name: "default-value",
        title: "a default that cannot be one",
        explain: "The default of a field or a parameter is a constant of its type: a literal, an enum's case, or\n\
                  a list, tuple or record of them. Each record made without the field, and each call without\n\
                  the argument, gets one of its own.\n\n\
                  record Style { size: Int = 12, tags: List<Str> = [] }\n\
                  Style {}   // Style { size: 12, tags: [] }",
        patterns: &[
            "the default of",
            "is made with that default again",
            "has no default",
        ],
    },
    Code {
        name: "optional-interface",
        title: "an interface that may be missing, used where nothing says it is there",
        explain: "What a use optional line names may be missing where the program runs, so the code asks\n\
                  before it calls it. It is there in an if available, after an if !available that leaves,\n\
                  and in a function that requires it, which only such code can call. The answer stays the\n\
                  same while the program runs. What another component calls (run, an export) cannot have\n\
                  requires, nor can a trait's methods: ask inside those.\n\n\
                  use optional squire:clock/Clock\n\
                  fn stamp() -> Str requires available Clock { \"at {Clock.now()}\" }\n\
                  fn show() { if available Clock { print(stamp()) } else { print(Clock.why_missing().message()) } }",
        patterns: &[
            "which may be missing",
            "which it requires and which may be missing",
            "a use optional line names",
            "cannot have requires: ask inside",
            "have requires:",
            "but nothing in it needs that: leave requires available",
            "so it is for where that is known",
        ],
    },
    Code {
        name: "contract",
        title: "a requires or an ensures that cannot be checked",
        explain: "requires says what is true whenever a function is called, and ensures what is true\n\
                  whenever it returns: result is what it gives, and old(x) is what x was when it was\n\
                  called. Both are checked each time it runs. Their conditions only look at values: what\n\
                  they call changes nothing, prints nothing and does not wait (the REPL shows whether\n\
                  a function is pure: type its name). An\n\
                  ensures can be of one kind of result: ensures Some(i) => i < xs.len() says nothing of None. An\n\
                  old value is a plain one, not an object, which is the same one at the end. What anyone\n\
                  can call (an export, a trait's method) and what runs by itself (drop) cannot have\n\
                  requires: those check what they get, and give an Err or a None.\n\n\
                  fn Account.take(self, n: Int) -> Int\n    \
                  requires n > 0 && n <= self.balance\n    \
                  ensures self.balance == old(self.balance) - n\n\
                  { ... }",
        patterns: &[
            "a contract only looks at values",
            "at the end, with its changes: take the old value",
            "so it cannot use",
            "cannot have ensures",
            "cannot have requires: check inside",
            "cannot have requires: no call",
            "a contract's condition",
        ],
    },
    Code {
        name: "never-true",
        title: "a contract that is false whenever the program comes there",
        explain: "What the code says before this makes the condition false each time: the call, or the record\n\
                  made here, would stop the program. Ask first, as any other value could come, or change what\n\
                  is passed or what the contract says. For an ensures, there is a way through the function\n\
                  that gives what it says it never gives.\n\n\
                  fn half(n: Int) -> Int requires n > 1 { n / 2 }\n\
                  half(1)                          // never true\n\
                  if n < 0 { half(n) }             // never true\n\
                  if n > 1 { half(n) } else { 0 }",
        patterns: &[
            ", which is never true here",
            ", but there is a way through it that never makes that so",
        ],
    },
    Code {
        name: "use-const",
        title: "a let of data that is fixed before the program runs",
        explain: "Data that is the same every time the program runs is a const: numbers, text, lists,\n\
                  records, tuples and cases made of those, the operators on them and number\n\
                  conversions. Its value goes into the program as it is built, and other consts and\n\
                  comptime asserts can use it. A let is for what the program works out as it starts:\n\
                  one that calls a function, reads a let or uses another component. (In the REPL, a\n\
                  let of data is fine.) squire fix makes the let a const.\n\n\
                  const SIZE = 4 * 1024\n\
                  const NAMES = [\"a\", \"b\"]\n\
                  let TABLE = tables()",
        patterns: &["is data fixed before the program runs, so it is a const"],
    },
    Code {
        name: "comptime",
        title: "a const or a comptime assert that cannot be worked out as the program is built",
        explain: "A const is worked out once, as the program is built, and goes into it as data: no code\n\
                  runs for it when the program starts, and compiled code holds a list of numbers or\n\
                  a file's bytes as they are. So it only works with values: what it calls changes\n\
                  nothing, prints nothing and does not wait, and the only globals it reads are other\n\
                  consts (a let is set as the program starts, after the build). What it holds is data:\n\
                  numbers, text, Bytes, lists, records, enums and tuples of those; not a function, an\n\
                  Iter, a range or a class's object. embed_bytes and embed_text read a file beside the\n\
                  const's own file, and only a const can call them. A comptime assert is checked as\n\
                  the program is built: if it fails, so does the build.\n\n\
                  fn entry(n: U32) -> U32 { ... }\n\
                  const TABLE: List<U32> = (0..256).iter().map(fn(n) { entry(u32(n)) }).to_list()\n\
                  comptime assert(TABLE[1] == 0x7707_3096, \"the standard's table\")\n\
                  const LOGO = embed_bytes(\"logo.bin\")",
        patterns: &[
            "is worked out as the program is built",
            "cannot be worked out as the program is built",
            "which is set as the program starts, after the build",
            "goes into the program as a value",
            "comptime assert failed",
            "reads a file as the program is built",
        ],
    },
    Code {
        name: "comptime-type",
        title: "a function with a comptime type parameter, used as it cannot be",
        explain: "A function with a comptime type parameter has a copy for each type it is called with,\n\
                  and each copy is checked as a function of its own. In it, T.name is the type's name,\n\
                  comptime for f in T.fields goes over the fields of a record or a class, f.name is a\n\
                  field's name, and x.field(f) is that field of x. So T has to be known at each call,\n\
                  the function can only be called (it is no one value), and something has to call it.\n\n\
                  fn names<comptime T>(_x: T) -> List<Str> { var all: List<Str> = []; comptime for f in T.fields { all.push(f.name) }; all }\n\
                  print(names(Point { x: 1, y: 2 }))",
        patterns: &[
            "has a copy for each type that",
            "its code is checked for each type that it is called with",
            "fields in a comptime for",
            "fields are for a comptime for",
            "as comptime for gives it",
            "a field that comptime for gives",
            "a comptime for goes over",
            "which has no fields: only a record's",
            "is the field that comptime for gives here",
            "is a number known as the program is built here",
            "inside a comptime for is not of a loop",
            "so its calls here were checked as",
            "is comptime, so each call of",
            "is comptime, so it is a number",
            "is comptime, and only a function at the top level",
            "has a copy for each set of comptime values",
            "copies, one for each set of comptime types",
            "a match on a type's kind takes its kinds",
            ".kind takes only",
            ".kind has no guard",
            "names 1 type that it holds",
            "names 2 types that it holds",
            "takes the name of each field and what to make it",
            "which is made of no fields: only a record",
            "goes inside if ",
            "a case that comptime for gives has",
            "which has no cases: only an enum's",
            "which is no integer type, so it has no",
            "is a field without a default: ask",
            "a comptime assert's condition is known as the program is built",
            "has no function from: only a named type's",
            "is a type: what code can use of it is",
            "cases are for a comptime for",
            ".kind is for a match",
            "a type gives",
            "comptime assert takes a condition and a message",
        ],
    },
    Code {
        name: "where",
        title: "a type's where or invariant that is not kept, or cannot be checked",
        explain: "A type can say what is true of every value of it, which is checked when one is made:\n\n\
                  type Port = U16 where self != 0\n\
                  record Span { lo: Int, hi: Int } where lo <= hi\n\
                  class Account { var balance: Int, invariant balance >= 0 }\n\n\
                  A Port goes wherever a U16 does. A literal is checked before the program runs, and any\n\
                  other U16 with Port(x), which fails if it is not one, or Port.from(x), which gives an\n\
                  Option<Port>. A sum of Ports is a U16. A class's invariants are checked again whenever\n\
                  one of its methods that changes the object returns, and when other code sets a field: so\n\
                  only its methods change a list in it. None can be about an object the value holds, such as a\n\
                  Map: that can change by itself.",
        patterns: &[
            " is not a value of ",
            "is known only when the program runs",
            "has an invariant, so only its own methods",
            "has an invariant, which its methods check",
            "that can change with nothing to check this",
            "a type with a where is made of",
            "has the traits that",
            "and the invariant could not be checked after them",
        ],
    },
    Code {
        name: "argument-names",
        title: "an argument that has to have a name, or has a wrong one",
        explain: "Two required parameters side by side of one type could be swapped and nothing would tell, so\n\
                  a call names them. It names an optional one (which has a default) too, and may name any\n\
                  other. Arguments go in the order of the parameters. A variable with the parameter's own\n\
                  name is name enough. If swapping them changes nothing, say so where the function is defined,\n\
                  with symmetric. Function values, and most built-ins, have no names for their arguments.\n\n\
                  fn copy(from: Str, to: Str, retries: Int = 3) { ... }\n\
                  copy(from: \"a\", to: \"b\")\n\
                  copy(from, to, retries: 5)   // with variables from and to\n\
                  fn gcd(a: Int, b: Int) -> Int symmetric(a, b) { ... }\n\
                  gcd(12, 18)",
        patterns: &[
            "name this argument of",
            "has no names for its arguments",
            "so name it:",
            "arguments are in the order of",
            "has no parameter",
            "gets its argument",
            "needs its argument",
            "calls go by the",
        ],
    },
    Code {
        name: "duplicate-code",
        title: "the same code in two places",
        explain: "Two runs of statements that do the same thing, 5 code lines or more, are an error: a fix made\n\
                  to one copy is missed in the other. Copies match with their local names renamed and their\n\
                  literals changed (1 and 2 are both an Int), so the fix is a function that both places\n\
                  call, taking what differs as parameters; the message lists what differs. Blank lines and\n\
                  comments do not count. The limit is fixed: squire health shows the repeats below it.\n\n\
                  fn total(xs: List<Int>) -> Int { var n = 0; for x in xs { n += x }; n }\n\
                  let a = total(prices)   // not the same loop written out twice\n\
                  let b = total(taxes)",
        patterns: &["code lines; a repeat may have at most"],
    },
    Code {
        name: "risky-code",
        title: "a complex function with too few tests",
        explain: "squire test gives each function a CRAP score, from how complex it is and how much of it the\n\
                  tests reach: complexity² × (1 − coverage)³ + complexity. 30 or more is an error. The\n\
                  complexity is 1, and 1 more for each if, while, for, if let and let ... else, each arm and\n\
                  guard of a match, and each &&, || and ?. The coverage is the part of the ways these can go\n\
                  that some test takes. So with no tests a function may have a complexity of 4, and with\n\
                  every way tested, 29. Test the ways the message names, or split the function. The limit\n\
                  is fixed: squire health shows the scores below it.\n\n\
                  test \"a sign is no digit\" { assert_eq(parse(\"-\"), Err(\"no digits\")) }",
        patterns: &["has a CRAP score of"],
    },
    Code {
        name: "untested-export",
        title: "a function other components can call, but no test does",
        explain: "Every function that a component offers others, in a provide block or for its world (run), has\n\
                  to be called by a test of the file or package, itself or through another function: its\n\
                  callers cannot see its code, so what it promises them must be checked. If it calls other\n\
                  components, a fake stands in for them.\n\n\
                  provide Todos { fn all() -> Result<List<Item>, Str> { Ok(list(items)) } }\n\
                  test \"there is nothing to do at first\" { assert_eq(Todos.all()?, []) }",
        patterns: &["which other components can call: write a test"],
    },
    Code {
        name: "private-item",
        title: "a name another file keeps to itself",
        explain: "What a package's file defines is its own, unless it is marked pub: then the package's other\n\
                  files can use it, by a use line (use @/url/Url), and call its pub methods. A library offers\n\
                  only what its lib.sq marks pub or passes on (pub use @/url/Url).\n\n\
                  pub record Url { host: Str }\n\
                  pub fn Url.parse(text: Str) -> Url { ... }",
        patterns: &["is private to", "mark it pub", "nothing in it is pub"],
    },
    Code {
        name: "module-use",
        title: "a use line that names nothing usable, or a name no use line brings",
        explain: "In a package (a folder with a package.sqd), a file names what it takes from another:\n\
                  use @/commands/ls/run takes the item run of commands/ls.sq: @ is the package's folder. use http/Url\n\
                  takes what a library offers, by the name the manifest gives it. main.sq (lib.sq in a library) is the root: it uses the others, and none\n\
                  uses it. A line naming something the file never uses is an error.",
        patterns: &[
            "there is no module",
            "there is no library ",
            "names no module",
            "a use line",
            "the use line",
            "this line out",
            "has no item",
            "is already a name in this file",
            "is a case of both",
            "which brings its cases along",
            "the root, which",
            "is an interface this file does not use",
            "a package calls an interface the same",
            "a package uses one",
            "only a library's lib.sq passes on",
            "and only what its lib.sq offers",
        ],
    },
    Code {
        name: "contract-types",
        title: "a type that a provide or interface block does not have",
        explain: "What others can call says all of its types, so each one is in a provide or interface block.\n\
                  In a package, a block can take a record or an enum from a module or a library, with a use\n\
                  line at its top; the rest of the file then knows the type too. What the type holds is in a\n\
                  block as well. A class or a resource is defined in its block.\n\n\
                  provide Syntax {\n\
                  \u{20}   use @/package/{Problem, Sources}\n\
                  \u{20}   fn check(sources: Sources) -> List<Problem> { ... }\n\
                  }",
        patterns: &[
            "a contract's types",
            "a type a contract uses",
            "a block takes only records and enums",
            "types come with its contract",
        ],
    },
    Code {
        name: "package-rules",
        title: "something a package's file cannot do",
        explain: "Only main.sq has code that runs by itself: the other files define things. A library's files\n\
                  work with what they are passed, naming no interface of their own. A package gives methods to\n\
                  its own types (a program's, to built-in ones too), and a trait to a type when one of the two\n\
                  is its own, so two packages never do the same thing to one type.",
        patterns: &[
            "a module's top level only defines",
            "a library uses no interfaces",
            "a library cannot name",
            "only a package's main.sq names a world",
            "is not this package's",
            "neither is this package's",
        ],
    },
    Code {
        name: "set-later",
        title: "a let that needs a later one",
        explain: "A module's lets and vars are set in order, and those of the modules a module\n\
                  uses are set before its own. One whose value calls a function that reads a later one would\n\
                  find nothing there: define that one first. If two modules use each other, move what both\n\
                  need as they start to a third.",
        patterns: &["is set before ", "is not set yet when"],
    },
    Code {
        name: "two-locks",
        title: "code that has a lock takes another",
        explain: "While a task runs what it gave to a Lock's hold, it cannot take a lock, that one or another: two\n\
                  tasks that each have one and wait for the other's would wait forever. End the first hold before the\n\
                  second, and pass on what it gave; or put what both locks protect in one Lock:\n\n\
                  let price = await prices.hold(fn(all) { all.of(item) })\n\
                  await account.hold(fn(a) { a.balance -= price })",
        patterns: &[" has a lock and takes another"],
    },
    Code {
        name: "defer",
        title: "a defer where it cannot be",
        explain: "defer { ... } runs that code as its function ends, however it does: at its end, by a return or\n\
                  a ?, or because the task it runs in was stopped at an await. Only an error that ends the\n\
                  program leaves it out. It goes directly in the function's block, before the code that it\n\
                  cleans up after, and several run the last one first. It cannot leave the function itself,\n\
                  and it can only use what the function still has whenever it ends.\n\n\
                  fn save(folder: Folder, data: Bytes) -> Result<Nil, Str> {\n    \
                  let draft = folder.draft()?\n    \
                  defer { folder.clear_drafts() }\n    \
                  await draft.write(data)?\n    \
                  await draft.publish()\n\
                  }",
        patterns: &[
            "a defer goes directly in",
            "a defer goes before",
            "a defer runs as its function ends",
            "only a function has a defer",
            " cannot have a defer: ",
        ],
    },
    Code {
        name: "time-limit",
        title: "a time limit with no timer",
        explain: "within(limit, work) stops the work once its time is over, so it needs something that waits that\n\
                  long: the clock's timer, which a file asks for with a use line. When work is stopped, what its\n\
                  defers do has a limit too, so a defer that waits needs the timer if anything stops work: first_of,\n\
                  or a task that start gave.\n\n\
                  use squire:clock/Timer\n\n\
                  let page = await within(5_000_000_000, fn() { await get(url) })",
        patterns: &[
            "within waits for a time limit",
            "this defer waits, and work can be stopped here",
        ],
    },
    Code {
        name: "start",
        title: "a task started where it cannot be",
        explain: "start f(x) runs f(x) as a task beside the code that starts it, and gives a Task: keep that\n\
                  as long as the task should run, as dropping it stops the task. The task can go on after the\n\
                  code that started it, so what it is passed moves into it or is copied: nothing is lent to it,\n\
                  and an Iter ends too soon for it. A module's top-level code and a drop cannot start one.\n\n\
                  let task = start copy_all(from: old, to: new)\n\
                  print(\"copying\")\n\
                  let count = await task.result()",
        patterns: &[
            "dropping a task stops it",
            "start takes a call",
            "start does not wait for the call",
            "a task goes on after the code that starts it",
            "a task cannot give an Iter",
            "tasks run only while",
            " starts a task, and what drops ",
        ],
    },
    Code {
        name: "todo",
        title: "code not written yet",
        explain: "todo() stands for code not written yet: it fits any type, so the code around it checks,\n\
                  and it fails when it runs (todo(\"parse the header\") says what is missing). The REPL runs\n\
                  it, and so does a local build; squire check lists each one. In CI (CI set) each is an error:\n\
                  squire check fails and builds refuse them, so none ships.\n\n\
                  fn parse(text: Str) -> Doc { todo(\"parse the header\") }",
        patterns: &["marks code not written yet"],
    },
    Code {
        name: "world-export",
        title: "a world's export missing, or of the wrong type",
        explain: "A file that names a world (world squire:console/app) defines each function the world\n\
                  exports, with the WIT type the world gives it; only an async func export can suspend.",
        patterns: &["the world exports", "the world gives", "the world lends"],
    },
    Code {
        name: "fake",
        title: "a fake that is not what it stands in for",
        explain: "fake Clock { fn now() -> U64 { u64(0) } } stands in for an interface of a use line in the\n\
                  file's tests. Its functions have the types the interface gives them (it can leave some out,\n\
                  and add helpers of its own for the tests), and it defines a resource for each one it hands\n\
                  out: resource Connection { ... }, with the fields it wants. The interface's records and\n\
                  enums are there already. Its variables are set before the file's lets, which can call it:\n\
                  they can use the file's consts, and consts of its own, but not those lets.",
        patterns: &[
            "a fake stands in for",
            "two fakes of",
            "is a resource of the interface",
            "and its fake uses that",
            "so it also needs the resource",
            "the interface has",
            "the interface gives",
            "the interface lends",
            "but the interface has it as",
        ],
    },
    Code {
        name: "test-only",
        title: "a function only tests call, in the program's code",
        explain: "What only tests need is no part of the program. The tests of url.sq can be in url_test.sq\n\
                  beside it (main_test.sq for main.sq, lib_test.sq for lib.sq), which has every name that\n\
                  url.sq has, and is left out of builds: functions, types and lets that tests share go\n\
                  there, and can call what a fake has. Only other files of tests can use what is in one,\n\
                  such as a setup_test.sq that several of them share. So a function elsewhere that tests\n\
                  call and nothing else does is an error: move it, with the tests that call it. (Not a\n\
                  library's pub functions: they are for who uses it.)\n\n\
                  use @/setup_test/evening          // in main_test.sq\n\
                  test \"it is late\" { evening(); assert(is_late(), \"late\") }",
        patterns: &[
            "only tests call",
            "is only for tests, so",
            "so only tests can call it",
            "only tests use",
        ],
    },
    Code {
        name: "unused-name",
        title: "a local name (or type parameter) nothing uses",
        explain: "A local variable, parameter or nested function that nothing reads is an error: the code\n\
                  meant to use it is missing, or the name is left over. Use it, delete it, or start its name\n\
                  with _ to say it is unused on purpose.\n\n\
                  fn f(a: Int, _b: Int) -> Int { a }   // _b is unused on purpose",
        patterns: &[
            "never uses its type parameter",
            "is never used",
            "is never called",
        ],
    },
    Code {
        name: "var-never-changes",
        title: "a var that never changes",
        explain: "A var says the name will change. If it never does, it is a let: readers (and the checker)\n\
                  then know its value is fixed.\n\n\
                  let n = 1        // not: var n = 1, if n never changes",
        patterns: &["never changes: define it with let"],
    },
    Code {
        name: "shadowed-name",
        title: "a name that hides another",
        explain: "One name means one thing in a function: a local cannot hide a parameter or a local of a\n\
                  block around it, so code never reads the wrong one. Pick another name.\n\n\
                  fn f(x: Int) -> Int { let y = x + 1; y }   // not: let x = x + 1",
        patterns: &["is already defined on line"],
    },
    Code {
        name: "unused-value",
        title: "a value nothing takes",
        explain: "A statement whose value is not Nil, and that nothing uses, is a mistake: a Result with an\n\
                  error in it, say. Use the value, or drop it on purpose with let _ = ...\n\n\
                  let _ = save(doc)   // drops the Result on purpose; better: save(doc)?",
        patterns: &["gives is not used"],
    },
    Code {
        name: "unreachable-code",
        title: "code that never runs",
        explain: "Code after return, break or continue in the same block never runs. Delete it, or move it\n\
                  before the line that leaves.",
        patterns: &["this never runs"],
    },
    Code {
        name: "frozen-list",
        title: "a list changed through a name that cannot change it",
        explain: "A list (or Bytes) held by let, by a parameter that is lent, by a field that is not var or by\n\
                  a record or tuple never changes: push, pop, set_be and xs[i] = v need a var, an own\n\
                  parameter or a class's var field. Or change a copy.\n\n\
                  var xs = [1]; xs.push(2)\n\
                  fn add(own xs: List<Int>) -> List<Int> { xs.push(1); xs }\n\
                  var copy = list(xs); copy.push(2)",
        patterns: &["in it cannot change", "so neither does the"],
    },
    Code {
        name: "list-moved",
        title: "a list used after it moved to a name that can change it",
        explain: "Any number of names can read a list (or Bytes, a Map, a Set), but only one can change it.\n\
                  Giving the list in a var or an own parameter to another name that can change it (a var, a\n\
                  push, an own argument, a class's var field) moves it: the old name cannot be used until\n\
                  it is assigned again. Move a copy to keep using it.\n\n\
                  out.push(row)\n\
                  row = []                 // a new list for row\n\
                  out.push(list(row))      // row stays usable",
        patterns: &["move a copy there"],
    },
    Code {
        name: "list-stays",
        title: "a list given a second name that could change it",
        explain: "A second name for a list (or Bytes, a Map, a Set) that only reads it is free: a let, a\n\
                  result, a record's field. One that can change it (a var, a push, an own argument, a\n\
                  class's var field) would change a list of its own, not the one where it is. So write the\n\
                  copy, change the list in place, or take it, which leaves an empty one. A list in a let\n\
                  never changes, so it can be pushed without one. A var that the code never changes the\n\
                  list of needs no copy either: assigning it another list is no change.\n\n\
                  let row = grid[0]           // reads it\n\
                  grid[0].push(1)             // changes it in grid\n\
                  var row = list(grid[0])     // a copy, to change on its own\n\
                  var best = grid[0]          // no copy, with only best = grid[i] after it\n\
                  var items = take(self.items)",
        patterns: &[
            "so what it holds stays in it",
            "so it stays there: keep a copy",
            "stays in it: keep a copy",
            "stays in its object: keep a copy",
            "which could still change it, so the",
            "never changes: give it a copy",
        ],
    },
    Code {
        name: "list-lent",
        title: "a lent list given to something that could change it",
        explain: "A plain parameter's list (or Bytes, a Map, a Set) is lent for the call, and so is an item\n\
                  in a loop over a list of lists. The code can read it, keep it (in a record, say) and give\n\
                  it back, but not hand it to a name that could change it (a var, a push, an own argument):\n\
                  take it with own, or give a copy.\n\n\
                  fn wrap(xs: List<Int>) -> Foo { Foo { items: xs } }\n\
                  fn add(own xs: List<Int>) -> List<Int> { xs.push(1); xs }\n\
                  fn add(xs: List<Int>) -> List<Int> { var out = list(xs); out.push(1); out }",
        patterns: &[
            "cannot go where it could change",
            "a list lent to the function around it",
        ],
    },
    Code {
        name: "list-outdated",
        title: "a second name for a list that changed since",
        explain: "A second name that reads a list (or Bytes, a Map, a Set) has it as it was then: it does not\n\
                  follow later changes. Code that changes the list and then expects the second name to\n\
                  follow is an error. Use the list where it is, or write a copy if the old one is wanted.\n\n\
                  let old = list(k.items)     // not: let old = k.items\n\
                  k.items.push(1)\n\
                  print(old, k.items)",
        patterns: &["has the old one: use", "would not change with it"],
    },
    Code {
        name: "change-lost",
        title: "a change to a list that nothing reads",
        explain: "This changes a list (or Bytes, a Map, a Set) that only this code has, and that it never\n\
                  reads, so the change does nothing. A function gives back a list of its own: change the\n\
                  list where it is kept.\n\n\
                  k.items.push(1)             // not: k.all_items().push(1)",
        patterns: &["so the change is lost", "so its changes are lost"],
    },
    Code {
        name: "loop-walk",
        title: "a list changed while a loop walks it",
        explain: "A loop walks a list where it is, so the loop's body cannot change that list. Collect the\n\
                  changes in another list and apply them after the loop. Another task can change the list\n\
                  while the loop waits: the loop goes on with the items as they were.",
        patterns: &[
            "cannot change inside a loop that walks it",
            "cannot change while a loop walks it",
        ],
    },
    Code {
        name: "cannot-change",
        title: "a change to something that does not change",
        explain: "let names a value, var a variable; record fields do not change (make a new record with\n\
                  ..base); a class's fields change only if declared var; strings never change.\n\n\
                  var n = 0; n += 1\n\
                  let q = Point { x: 3, ..p }",
        patterns: &[
            "cannot change: define it with var",
            "so define it with var",
            "a record's fields do not change",
            "does not change: declare it var",
            "only a class's var fields can change",
            "strings cannot change",
            "a tuple's parts do not change",
            "is a function: redefine it with fn",
            "cannot assign into",
            "changes a variable, a field or an item of a list",
            "changes no value of a Map",
        ],
    },
    Code {
        name: "duplicate-name",
        title: "one name defined twice in one place",
        explain: "A block, a parameter list, a record or an impl defines each name once. Assign the first\n\
                  one again (if it is a var), or pick another name.",
        patterns: &[
            "is defined twice here",
            "is already defined here",
            "is here twice",
            "has two parameters named",
            "is already a case of",
            "is already defined: pick",
        ],
    },
    Code {
        name: "reserved-name",
        title: "a name that is taken",
        explain: "Built-in names, types, traits and enum cases cannot be reused for something else, and\n\
                  types, traits and cases start with a capital letter.",
        patterns: &[
            "is built in: pick another name",
            "pick another name",
            "start with a capital letter",
            "would hide the built-in",
            "take a built-in method's name",
        ],
    },
    Code {
        name: "live-redefinition",
        title: "a redefinition that would break code using it",
        explain: "In a session, a global may change type only with the code that uses it: define the users\n\
                  again in the same input, after it.",
        patterns: &[
            "parameters differently",
            "would change type from",
            "would change the names or defaults",
            "would change, but",
            "would go, its trait no longer having it",
            "would go, its type no longer giving it",
            "would change the Bytes it is given",
            "would have another value, but",
        ],
    },
    Code {
        name: "needs-await",
        title: "a call that can suspend without await, or await on one that cannot",
        explain: "A call that can suspend (it waits, so other tasks run) is marked with await, so readers\n\
                  see where the world may change. await before a call that cannot suspend is an error too.\n\n\
                  let body = await fetch(url)\n\n\
                  A function can be passed one that suspends, and calls it with await: it then suspends\n\
                  if that one does. If it should not, say so in the type, and call it without await:\n\n\
                  fn until(is_ready: sync fn() -> Bool) { while !is_ready() { await yield_now() } }",
        patterns: &[
            "the loop needs `await`",
            "so it needs `await`",
            "needs `await` before it",
            "nothing after this `await` can suspend",
        ],
    },
    Code {
        name: "cannot-suspend",
        title: "code that can suspend where nothing may",
        explain: "Some places run without waiting: a trait's methods, a record's function fields, a\n\
                  module's top-level code. A function that can suspend cannot go there (not yet). Nor can it\n\
                  go to a parameter whose type is sync fn(...): its function calls it without waiting.",
        patterns: &[
            "cannot suspend",
            "a function that can suspend cannot go",
            "so it cannot suspend",
        ],
    },
    Code {
        name: "resource-moved",
        title: "a resource used after it moved",
        explain: "A resource has one owner. let, a return, a field or an own parameter moves it, and the old\n\
                  name cannot be used after that. Lend it (a plain parameter) to keep it. A resource also\n\
                  moves out of a field of a record you own, which moves the record: read its other fields\n\
                  first.\n\n\
                  let n = used.written; let back = used.buffers",
        patterns: &[
            "was moved on line",
            "is moved inside a loop",
            "is given away to",
            "so it cannot move it",
            "cannot be moved out of",
            "moved into a place inside itself",
            "a resource is in one place at a time",
        ],
    },
    Code {
        name: "resource-lent",
        title: "a lent resource kept, given away or lent twice",
        explain: "A resource lent to a function or a match arm stays its owner's: the borrower cannot keep\n\
                  it, give it away, change it under the owner, or get it twice in one call. So does one\n\
                  that a loop over a list, or over xs.iter(), gives its body. A function whose result is\n\
                  lent gives a part of what it was lent, which stays where it is. What its caller passed\n\
                  it cannot change, or go to another function, until the statement that uses the result\n\
                  ends, or the block of a let that names it.\n\n\
                  for f in files.iter().filter(fn(f) { f.is_open() }) { print(f.name) }\n\
                  fn Folder.find(self, name: Str) -> lent Option<File> {\n\
                  \u{20}   self.files.iter().find(fn(f) { f.name == name })\n\
                  }",
        patterns: &[
            "is lent to",
            "is being given a value, so",
            "a resource is lent to one parameter at a time",
            "which cannot keep it or give it away",
            "only lends them",
            "that uses resources lent to it",
            "uses resources that could end first",
            "Iter lends its items",
            "and an Iter gives it others for good",
            "a resource that it is only lent",
            "is lent from",
            "is lent, so",
            "is never lent",
            "is lent a resource here",
            "is lent one resource here",
            "would keep what it is lent",
            "lends what it gives",
            "would lend",
            "would only lend",
            "cannot lend it",
            "cannot lend what it gives",
            "another branch gives something lent",
            "nothing to lend",
        ],
    },
    Code {
        name: "resource-rules",
        title: "a resource where one cannot go",
        explain: "Resources are dropped by their owner, so they cannot be copied, compared, captured by a\n\
                  closure, held by a class, kept in a global by a function, or left without an owner.",
        patterns: &[
            "resource",
            "resources",
            "is a global, which the session keeps",
            "would end with",
            "is made just for this",
            "a global, which the session keeps",
        ],
    },
    Code {
        name: "iter-rules",
        title: "an Iter used where it cannot be",
        explain: "An Iter is used once, where it is made: xs.iter().map(f).sum(). It cannot be kept in a\n\
                  variable for later, a list, a record or a global, or walked twice.",
        patterns: &[
            "an Iter",
            "Iter is used",
            "global Iter",
            "Iter, used once",
            "is an Iter, and line",
            "the Iter on its last line",
            "capture the Iter",
            "takes or makes an Iter",
            "yields its items",
            "yield is for a function",
            "only a call makes an Iter",
        ],
    },
    Code {
        name: "not-exhaustive",
        title: "a match that misses a case",
        explain: "A match covers every value: name each enum case (no _ for an enum's cases), so adding a\n\
                  case makes every match on it an error until it handles the new one. A pattern of a\n\
                  record or a case names every field, or ends with .. to ignore the rest. let and for\n\
                  have no other arms, so they take apart only tuples and records.\n\n\
                  match c { '+' | '-' => \"sign\", _ => \"other\" }",
        patterns: &[
            "does not cover",
            "add an arm",
            "this pattern leaves out",
            "ignores nothing",
            "and no arm has it",
            "only what always fits",
        ],
    },
    Code {
        name: "const-pattern",
        title: "a name in a pattern that is not a const it can match",
        explain: "In a pattern, a name that starts with a capital is a const, and the pattern fits its\n\
                  value. A name that starts with a small letter is new: it fits anything, and names it.\n\
                  A match has to say what its arms leave out, so the const is a number, a character, a\n\
                  Str or a Bool, worked out with no function and no shift, though u8(1) is fine.\n\
                  Any other value goes in a condition.\n\n\
                  const OFFER: U8 = 2\n\
                  const ACK: U8 = 5\n\
                  match kind { OFFER => \"offer\", ACK => \"ack\", _ => \"other\" }\n\
                  match kind { k if k == last() => \"last\", _ => \"other\" }",
        patterns: &[
            "a name with a capital is a const",
            "so a const in a pattern is",
            "is a type, not a const",
            "which of its values to fit",
        ],
    },
    Code {
        name: "either-pattern",
        title: "patterns between | that name different things",
        explain: "a | b fits what either pattern fits, and the code after => cannot tell which it was, so\n\
                  each names the same things, of the same types. Write _ for what only one has, or give\n\
                  each an arm of its own.\n\n\
                  match shape { Circle(n) | Square(n) => n, Rect { w, .. } => w }",
        patterns: &["of the patterns between |", "in the patterns between |"],
    },
    Code {
        name: "endless-while-let",
        title: "a while let whose pattern always fits",
        explain: "while let ends the first time its value does not fit the pattern, so a pattern that fits\n\
                  every value never ends it. Match a case, or use while true.\n\n\
                  while let Some(part) = body.read()? { print(part) }",
        patterns: &["so the while let would never end"],
    },
    Code {
        name: "pattern-always-fits",
        title: "an if let, a let ... else or an is whose pattern always fits",
        explain: "if let, let ... else and is are for a pattern that some values do not fit. A name, or a\n\
                  tuple or a record of names, fits them all: use a plain let, or leave the is out. It can\n\
                  still name a value for a condition after it: if let n = f() and n > 3 { ... }.\n\n\
                  let Some(port) = parse_port(text) else { return Err(\"a bad port\") }",
        patterns: &["so there is no else to go to", "so this is always true"],
    },
    Code {
        name: "control-flow",
        title: "return, break or continue in the wrong place",
        explain: "return is for functions, break and continue for loops. The else of a let ... else\n\
                  leaves the block by one of them.",
        patterns: &[
            "works only inside a function",
            "outside a function",
            "outside a loop",
            "cannot return early",
            "the else of this let goes on",
            "which its else leaves",
        ],
    },
    Code {
        name: "top-level-only",
        title: "something defined inside a block that belongs at the top",
        explain: "Types, traits, impls and methods are defined at the top level; only top-level functions\n\
                  can be generic or take own parameters.",
        patterns: &[
            "defined at the top level",
            "only top-level functions",
            "defined inside a block",
        ],
    },
    Code {
        name: "auto-trait",
        title: "a type that cannot be compared, ordered or used as a key",
        explain: "Eq (a == b), Hash (a Map's keys, a Set's items) and Ord (a < b, sort) are built in. A type\n\
                  has Eq or Hash when everything it holds does, so the two always agree. Functions have\n\
                  neither, and Floats, classes, Maps and Sets are no keys. Integers, Floats, Chars, Strs and\n\
                  Bytes have Ord, and so do lists, tuples, records and Options of them: the first item, part\n\
                  or field that differs decides (a list that ends there is first), and None comes before\n\
                  Some. The cases of an enum go in the order they are declared, if none of them holds a\n\
                  value: for other enums, sort by a key that says what comes first. For a Bool, say which\n\
                  comes first: x.sort_true_first() or x.sort_false_first().\n\
                  A generic function asks for the one it uses.\n\n\
                  fn same<T: Eq>(a: T, b: T) -> Bool { a == b }\n\n\
                  Only a class says itself when two are equal, by looking at them (a === b asks whether\n\
                  they are the same object, of classes only):\n\n\
                  class Name { text: Str, var uses: Int }\n\
                  impl Eq for Name { fn eq(self, other: Name) -> Bool { self.text == other.text } }",
        patterns: &[
            "does not implement Eq",
            "does not implement Hash",
            "does not implement Ord",
            "is not implemented by hand",
            "is only for a class",
            "so it can only look at them",
            "the same object of a class",
        ],
    },
    Code {
        name: "trait-rules",
        title: "a trait, an impl or a bound that does not fit",
        explain: "A type has a trait's methods once an impl gives them; a generic function asks for the\n\
                  traits it uses with bounds, like fn show_all<T: Show>(xs: List<T>) -> Str.",
        patterns: &[
            "does not implement",
            "cannot implement",
            "needs it, for",
            "as trait",
            "already has a method",
            "default would replace",
            "is a type, not a trait",
            "is a trait, not a type",
            "an impl is for a type",
            "a trait holds methods",
            "is not a trait",
            "trait's method",
            "impl ",
            "unknown trait",
        ],
    },
    Code {
        name: "type-recursion",
        title: "a type that holds itself with other type arguments",
        explain: "A generic type that holds itself passes its type parameters on as they are (Tree<T>\n\
                  holds Tree<T>, not Tree<List<T>>), so every use of it has a type of known size.",
        patterns: &["passes its type parameters on"],
    },
    Code {
        name: "int-range",
        title: "an integer that does not fit its type",
        explain: "Each integer type has a range (U8 is 0 to 255); a literal must fit, and unsigned types\n\
                  have no negatives. Convert with u8(x), int(x) and the like (they check at run time).",
        patterns: &["does not fit in", "cannot negate", "has no sign"],
    },
    Code {
        name: "string-units",
        title: "a string length or index without saying bytes or characters",
        explain: "A Str is UTF-8. Say which unit: s.byte_len() or s.char_len(), s.byte_at(i) or\n\
                  s.char_at(i), s.byte_slice(start: a, end: b) or s.substring(start: a, end: b).",
        patterns: &["a string counts in bytes or in characters"],
    },
    Code {
        name: "needs-type",
        title: "a type the checker cannot work out",
        explain: "Add a type where the checker cannot tell one: let xs: List<Int> = [], a parameter's type,\n\
                  or a generic function's result type.",
        patterns: &[
            "write its result type",
            "cannot tell",
            "give the parameter",
            "need a result type",
            "give the value a type",
            "type is too big",
        ],
    },
    Code {
        name: "undefined",
        title: "a name, type, field or method that does not exist",
        explain: "The name is not defined where it is used (or is spelled differently). Methods are looked\n\
                  up by the receiver's type: fn Point.norm(self) defines p.norm(). An enum's case has a dot\n\
                  before it: .Red where its type is known, Color.Red where it is not.",
        patterns: &[
            "is a method of Iter",
            "there is no record named",
            "has no part",
            "is not defined",
            "_ is no name",
            "nothing here says which enum",
            "no function named",
            "unknown type",
            "has no method",
            "has no field",
            "has no case",
            "has no static function",
            "has no function",
            "holds no value",
            "unknown",
        ],
    },
    Code {
        name: "wrong-use",
        title: "a function, method, type or case used the wrong way",
        explain: "Built-ins are either functions or methods, never both; types are made with Name { ... };\n\
                  cases that hold a value are called with it. The message names the right form. A function\n\
                  defined on a type is a value by its whole name: ps.iter().map(Point.norm).",
        patterns: &[
            "is a static function",
            "runs by itself",
            "is a built-in method",
            "is built in: call it",
            "is a method",
            "is a function",
            "is a type",
            "is a trait",
            "holds a value",
            "a pattern looks into records",
            "is a case, not a record",
            "is not a function",
            "is static",
            "calls the function",
            "is its own",
            "fields are its own",
            "is an enum, not a record",
            "is an enum: match on it",
            "takes own parameters, so it is only called",
            "changes what it is given, so it is only called",
            "Self is the type",
            "first parameter is self",
        ],
    },
    Code {
        name: "type-mismatch",
        title: "a value of the wrong type",
        explain: "A value's type is not the one this place needs. The message says which type was expected\n\
                  and which was found; convert with str(x), int(x), float(x) and the like.",
        patterns: &[
            "cannot index a",
            "cannot match",
            "cannot loop over",
            "but this function returns",
            "give different types",
            "but this matches",
            "should be",
            "should return",
            "works on",
            "cannot use",
            "so it is not a U8",
            "takes ",
            "cannot be compared",
            "cannot take",
            "not a ",
            "type argument",
            "expects",
            "needs ",
        ],
    },
];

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
                "a match on a type's kind takes its kinds, like .Int, .List(A) or .Record: .Lsit is none of .Nil, .Bool",
                "comptime-type",
            ),
            (
                "T is Int here, and this match on T.kind takes only .Str, .Bool: it has no code for .Int",
                "comptime-type",
            ),
            (
                "an arm of a match on T.kind has no guard: its pattern is all it takes",
                "comptime-type",
            ),
            (
                "the pattern of .List names 1 type that it holds, like .List(A)",
                "comptime-type",
            ),
            (
                "the pattern of .Map names 2 types that it holds, like .Map(K, V)",
                "comptime-type",
            ),
            (
                "T.make(f, value) takes the name of each field and what to make it, like T.make(f, default_of(f))",
                "comptime-type",
            ),
            (
                "T is Int here, which is made of no fields: only a record, an object or a tuple is made with T.make",
                "comptime-type",
            ),
            (
                "T is Int here, which has no fields: only a record's, a class's or a tuple's are known",
                "comptime-type",
            ),
            (
                "g is a field of the case c, so x.field(g) goes inside if x.is(c) { ... }, with x a variable",
                "comptime-type",
            ),
            (
                "a case that comptime for gives has c.name, c.holds, and c.fields in a comptime for, not c.size",
                "comptime-type",
            ),
            (
                "c is a case, as comptime for gives it: use c.name, x.is(c), c.make(f, value), or c.fields in a comptime for",
                "comptime-type",
            ),
            (
                "T is Int here, which has no cases: only an enum's are known",
                "comptime-type",
            ),
            (
                "T is Str here, which is no integer type, so it has no min",
                "comptime-type",
            ),
            (
                "x is a field without a default: ask g.has_default first",
                "comptime-type",
            ),
            (
                "a comptime assert's condition is known as the program is built: of comptime parameters and what a type gives, like T.has_rules",
                "comptime-type",
            ),
            (
                "(Int, Int) has no function from: only a named type's are known",
                "comptime-type",
            ),
            (
                "T is a type: what code can use of it is T.name, T.kind in a match, T.make(f, value), its functions, and T.fields and T.cases in a comptime for",
                "comptime-type",
            ),
            (
                "T.cases are for a comptime for: comptime for f in T.cases { ... }",
                "comptime-type",
            ),
            (
                "T.kind is for a match: match T.kind { .Int => ..., _ => ... }",
                "comptime-type",
            ),
            (
                "a type gives T.name, T.kind, T.has_rules, T.min and T.max, not T.size",
                "comptime-type",
            ),
            (
                "comptime assert takes a condition and a message: comptime assert(x > 0, \"x is positive\")",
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
