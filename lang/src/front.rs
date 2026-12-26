//! The part of the compiler that is written in Squire (`lang/parser`): its
//! lexer, its parser, packages, its type checker and its code generator. This
//! is how the rest, in Rust, calls it, and reads what it gives: `lexer.rs` its
//! tokens, `parser.rs` its syntax tree, `check.rs` what a checked program
//! defines.
//!
//! It is a component. On a computer Wasmtime runs it in this process
//! (`front/host.rs`); in the language's own component
//! (`services/language/lang.wasm` and the web REPL) it is an import that the
//! build joins it to (`front/guest.rs`).
//!
//! What compiles it, when the compiler needs it to read any source? A copy
//! compiled earlier and checked in: the seed (see `front/host.rs`).

#[cfg(target_arch = "wasm32")]
mod guest;
#[cfg(not(target_arch = "wasm32"))]
mod host;
pub(crate) mod values;

#[cfg(target_arch = "wasm32")]
use guest as part;
#[cfg(not(target_arch = "wasm32"))]
use host as part;

#[cfg(not(target_arch = "wasm32"))]
pub use host::{component, component_for_browsers};

/// The types of what it is given and gives, where this module has none of its own.
pub use part::wire;

use crate::check::Facts;
use crate::lexer::{Pos, SyntaxError};
use crate::value::Value;
use std::fmt;
use std::rc::Rc;

/// The most source text of a program that it takes, in bytes. The trees of the
/// densest, a statement for every two bytes, fill its heap at twice this.
const LONGEST: usize = 4 << 20;

/// What it gave for some source: `lang/parser/wire.sq` says how it is
/// written.
#[derive(Debug, Clone)]
pub struct Encoded {
    numbers: Vec<u32>,
    texts: Vec<String>,
    floats: Vec<f64>,
}

impl Encoded {
    fn new(numbers: Vec<u32>, texts: Vec<String>, floats: Vec<f64>) -> Encoded {
        Encoded {
            numbers,
            texts,
            floats,
        }
    }

    /// It, to read from the start. `source` is what it was given for (or
    /// see [`Reader::of_source`]).
    pub fn reader<'a>(&'a self, source: &'a str) -> Reader<'a> {
        Reader {
            source,
            numbers: self.numbers.iter(),
            texts: &self.texts,
            read: vec![None; self.texts.len()],
            floats: &self.floats,
            facts: None,
            notes: 0,
        }
    }

    /// It, if it is a program that is checked: `facts` is what the checker says of
    /// the types so far.
    pub fn checked<'a>(&'a self, facts: Rc<Facts>) -> Reader<'a> {
        Reader {
            facts: Some(facts),
            ..self.reader("")
        }
    }
}

/// An [`Encoded`] being read.
pub struct Reader<'a> {
    source: &'a str,
    numbers: std::slice::Iter<'a, u32>,
    texts: &'a [String],
    /// Those already read, which share their text.
    read: Vec<Option<Rc<str>>>,
    floats: &'a [f64],
    /// For a tree that is checked, whose expressions have what the checker found:
    /// what is known of their types.
    pub(crate) facts: Option<Rc<Facts>>,
    /// How many expressions were read, in this input and those before it.
    pub(crate) notes: u32,
}

/// A file, or the files of a package and of the libraries it uses.
pub struct Sources<'a> {
    /// The root first.
    pub files: Vec<SourceFile<'a>>,
    /// The program's own package first; none for a file on its own.
    pub packages: Vec<SourcePackage<'a>>,
    /// Whether the program's own package is a library.
    pub library: bool,
}

pub struct SourceFile<'a> {
    /// Where it is, as the person knows it.
    pub path: &'a str,
    /// Which of the packages it is in.
    pub package: usize,
    /// Its path in the module tree, `commands/ls`; empty for the root.
    pub module: &'a str,
    /// The number of its first line in the whole program.
    pub line: u32,
    pub text: &'a str,
}

pub struct SourcePackage<'a> {
    pub name: &'a str,
    /// What it calls each of its libraries, and which of the packages that
    /// is.
    pub libraries: Vec<(&'a str, usize)>,
}

/// What is wrong with a program: with its syntax, or what its files ask of
/// each other.
#[derive(Debug, Clone)]
pub struct Problem {
    pub pos: Pos,
    pub message: String,
    pub is_syntax: bool,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.pos.line, self.message)
    }
}

impl From<SyntaxError> for Problem {
    fn from(e: SyntaxError) -> Problem {
        Problem {
            pos: e.at(),
            message: e.message,
            is_syntax: true,
        }
    }
}

/// Why code does not check.
#[derive(Debug)]
pub struct Refusal {
    pub problems: Vec<Problem>,
    /// Where it calls `todo()`, which marks code not written yet.
    pub todos: Vec<Pos>,
    /// Whether the source just stopped too soon: more lines could finish it.
    pub incomplete: bool,
}

impl Refusal {
    /// The first problem, as a message: `type error: line 3: ...`.
    pub fn message(&self) -> String {
        let problem = self.problems.first().expect("something is wrong with it");
        match problem.is_syntax {
            true => format!("syntax error: {problem}"),
            false => format!("type error: {problem}"),
        }
    }
}

/// What a file that is a component imports.
pub struct World {
    /// The code made for its imports, if that is checked with the file's: they use
    /// each other's types.
    pub preamble: String,
    /// The number of its first line.
    pub line: u32,
    /// Whether each import waits.
    pub waits: Vec<bool>,
    /// The functions of interfaces that may be missing, each with its interface, and
    /// whether that has to be there to call it, or to be missing.
    pub optional: Vec<(String, String, bool)>,
    pub imports: Vec<Import>,
}

/// A function that a world imports, as calls of it go.
pub struct Import {
    pub name: String,
    pub params: Vec<ImportParam>,
    /// Whether it can wait.
    pub is_async: bool,
}

pub struct ImportParam {
    pub name: String,
    /// Whether a call has to name it.
    pub is_named: bool,
    /// What it is if a call leaves it out, if one can: a constant, as code.
    pub default: Option<String>,
    /// Whether a call can swap it with those beside it.
    pub is_symmetric: bool,
}

/// What is known of a function.
#[derive(Debug, Clone, PartialEq)]
pub enum Purity {
    Pure,
    /// It is if the functions and Iters it is passed are, and the `drop` of
    /// what it is given for good.
    IfPassed,
    /// It is not, and why: what comes after "it".
    Not(String),
}

impl Purity {
    /// What most functions are.
    pub const NOT: &str = "not pure";

    /// As the REPL shows it after a function's type.
    pub fn brief(&self) -> &'static str {
        match self {
            Purity::Pure => "pure",
            Purity::IfPassed => "pure if its arguments are",
            Purity::Not(_) => Purity::NOT,
        }
    }
}

/// Checks one input after another, each with what those before it define: the
/// prelude first.
pub struct Checker(part::Checker);

impl Default for Checker {
    fn default() -> Checker {
        Checker(part::Checker::new())
    }
}

impl Checker {
    /// Parse and check code that is no file, whose first line is number `line`. If
    /// it is the code made for a world's imports, `waits` says whether each of them
    /// waits.
    pub fn code(&mut self, source: &str, line: u32, waits: Option<&[bool]>) -> Result<Encoded, Refusal> {
        fits(source, line).map_err(|e| Refusal {
            problems: vec![e.into()],
            todos: Vec::new(),
            incomplete: false,
        })?;
        self.0.code(source, line, waits)
    }

    /// Read a program's files, to check them next. Gives what [`program`] does after
    /// its code. `reader` is `sqd.sq`.
    pub fn read(
        &mut self,
        sources: &Sources,
        world: &[&str],
        tests: bool,
        reader: &str,
    ) -> Result<Encoded, Vec<Problem>> {
        self.0.read(sources, world, tests, reader)
    }

    /// Check them, for all that is wrong with them or only the first thing found.
    pub fn files(&mut self, world: Option<&World>, all: bool) -> Result<Encoded, Refusal> {
        self.0.files(world, all)
    }

    /// Another that knows what this one does.
    pub fn fork(&self) -> Checker {
        Checker(self.0.fork())
    }

    /// Whether it can still run.
    pub fn works(&self) -> bool {
        self.0.works()
    }

    /// Forget what the last input defined.
    pub fn undo(&mut self) {
        self.0.undo();
    }

    /// Whether the global function `name` is pure.
    pub fn purity(&self, name: &str) -> Purity {
        self.0.purity(name)
    }

    /// Whether the global function `name` does nothing outside its arguments, which
    /// it can change, and calls no function they hold.
    pub fn stays_inside(&self, name: &str) -> bool {
        self.0.stays_inside(name)
    }

    /// The type of the expression `source`, without running it.
    pub fn type_of(&mut self, source: &str) -> Result<String, Problem> {
        fits(source, 1)?;
        self.0.type_of(source)
    }

    /// Run the last input at a prompt: gives the lines to show, and whether it
    /// failed, which forgets what it defined. If it `is_long`, errors say on
    /// which line.
    pub fn run(&self, is_long: bool) -> (Vec<String>, bool) {
        self.0.run_input(is_long)
    }

    /// Drop all that the inputs defined: gives the lines to show.
    pub fn reset(&self) -> Vec<String> {
        self.0.reset()
    }

    /// How the value of a global shows.
    pub fn shown(&self, name: &str) -> Option<String> {
        self.0.shown(name)
    }

    /// Work out the consts of the program last checked, with the files that
    /// they embed: if one is missing, call this again with it. If
    /// `notes_ways`, it is for tests, and `went` is to say which ways the
    /// code goes.
    pub fn build(&self, files: &[wire::Embedded], notes_ways: bool) -> Result<(), wire::Unbuilt> {
        self.0.build(files, notes_ways)
    }

    /// The value of a global, if it is data: a const, or any once
    /// `get_ready` ran.
    pub fn value(&self, name: &str) -> Option<Value> {
        self.0.value(name).map(|given| values::read(&given))
    }

    /// Run the program last checked, in up to so many steps.
    pub fn whole(&self, most_steps: i64) -> wire::Ran {
        self.0.whole(most_steps)
    }

    /// Run the test at `place` among its statements. Each import of its
    /// world is the error in `imports` to call.
    pub fn test(&self, place: u32, imports: &[String]) -> wire::Ran {
        self.0.test(place, imports)
    }

    /// Which ways the code went in the tests that ran.
    pub fn went(&self) -> wire::Went {
        self.0.went()
    }

    /// Set the program's globals, to call its functions in up to so many
    /// steps each.
    pub fn get_ready(&self, imports: &[String], most_steps: i64) -> Result<(), String> {
        self.0.get_ready(imports, most_steps)
    }

    /// Call the function `name`.
    pub fn call(&self, name: &str, args: &wire::Values) -> wire::Called {
        self.0.call(name, args)
    }

    /// How what the last call gave shows, or the one before it.
    pub fn last(&self, is_before: bool) -> String {
        self.0.last(is_before)
    }

    /// Whether the last two calls gave the same.
    pub fn are_equal(&self) -> bool {
        self.0.are_equal()
    }
}

/// The tokens of `source`, whose first line is number `line`.
pub fn lex(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    fits(source, line)?;
    part::lex(source, line)
}

/// The code of a program that is no component, whose first line is number
/// `line`.
pub fn parse(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    fits(source, line)?;
    part::parse(source, line)
}

/// What the program in `sources` is, apart from its code.
pub fn outline(sources: &Sources) -> Result<Encoded, Problem> {
    let mut len = 0;
    for file in &sources.files {
        len += file.text.len();
        if len > LONGEST {
            return Err(too_long(file.line).into());
        }
    }
    part::outline(sources)
}

/// The code of the program in `sources`, once there is an [`outline`] of it:
/// for its `tests`, with its fakes, or without them. `world` names what its
/// imports define.
pub fn program(sources: &Sources, world: &[&str], tests: bool) -> Result<Encoded, Vec<Problem>> {
    part::program(sources, world, tests)
}

/// What a program that does not check offers other code, or only its file `module`, by
/// its path. `package` is the name and version in its manifest, if it has one.
pub fn api_of(
    sources: &Sources,
    module: Option<&str>,
    package: Option<&str>,
) -> Result<wire::Api, Vec<Problem>> {
    part::api_of(sources, module, package)
}

/// It as Squire code without the functions' bodies.
pub fn api_text(api: &wire::Api) -> String {
    part::api_text(api)
}

/// It as one JSON object: `name` is what was asked about, and `errors` how many the code
/// has.
pub fn api_json(api: &wire::Api, name: &str, errors: usize) -> String {
    part::api_json(api, name, i64::try_from(errors).expect("far fewer than that"))
}

/// The edits that do what the type error `code` at `at` asks, if it has some: `text` is
/// its file's.
pub fn fix(code: &str, message: &str, at: Pos, text: &str) -> Option<wire::Fix> {
    part::fix_for(code, message, at, text)
}

/// `text` with the edits of `fixes` made, and which of the fixes those are. One that
/// touches what an earlier one changes is left out: it may be wrong by then, so check the
/// new text for what is still to fix.
pub fn apply(text: &str, fixes: &[wire::Fix]) -> (String, Vec<usize>) {
    let (text, made) = part::apply(text, fixes);
    (text, made.into_iter().map(|i| i as usize).collect())
}

/// The code of the type error that says `message`: `unused-name`.
pub fn classify(message: &str) -> String {
    part::classify(message)
}

/// The name and the title of each code (`lang/parser/codes.sq`).
pub fn codes() -> Vec<(String, String)> {
    part::codes()
}

/// What each error with the code is, why, and how to fix it.
pub fn explain(code: &str) -> Option<String> {
    part::explain(code)
}

impl Checker {
    /// What the prover says of the program last checked.
    pub fn prove(&self, asked: &wire::Asked) -> Result<wire::Findings, String> {
        self.0.prove(asked)
    }

    /// The code found more than once in the program's own files, as last checked, that is
    /// `lines` code lines or longer, the longest first.
    pub fn repeats(&self, lines: u32) -> Vec<wire::Repeat> {
        self.0.repeats(lines)
    }

    /// What is wrong with those files besides what the checker finds: what only tests use,
    /// if `called` says what other components call, and repeats that are too long, if
    /// `repeated`.
    pub fn problems(&self, called: Option<&[String]>, repeated: bool) -> Vec<Problem> {
        self.0.problems(called, repeated)
    }

    /// What comptime made of those files. `values` has the value of each const as code, or
    /// why it has none.
    pub fn expanded(&self, values: &[(String, Result<String, String>)]) -> Vec<wire::Expanded> {
        self.0.expanded(values)
    }

    /// What the program last checked offers other code, as [`api_of`] has it, with what
    /// its functions do.
    pub fn api(&self, module: Option<&str>, package: Option<&str>) -> Result<wire::Api, Vec<Problem>> {
        self.0.api(module, package)
    }

    /// The WebAssembly module of the program last checked.
    pub fn module(&self, given: &wire::Given) -> Result<Vec<u8>, String> {
        self.0.module(given)
    }
}

fn fits(source: &str, line: u32) -> Result<(), SyntaxError> {
    match source.len() > LONGEST {
        true => Err(too_long(line)),
        false => Ok(()),
    }
}

fn too_long(line: u32) -> SyntaxError {
    SyntaxError {
        line,
        col: 1,
        message: format!("a program's source text can be at most {} MiB", LONGEST >> 20),
        incomplete: false,
    }
}

impl<'a> Reader<'a> {
    pub fn number(&mut self) -> u32 {
        *self.numbers.next().expect("all that was written is there")
    }

    pub fn flag(&mut self) -> bool {
        self.number() != 0
    }

    pub fn u64(&mut self) -> u64 {
        let low = u64::from(self.number());
        low | u64::from(self.number()) << 32
    }

    /// An integer's sign and its size.
    pub fn integer(&mut self) -> i128 {
        let negative = self.flag();
        let size = i128::from(self.u64());
        if negative { -size } else { size }
    }

    pub fn char(&mut self) -> char {
        char::from_u32(self.number()).expect("it was a character")
    }

    pub fn float(&mut self) -> f64 {
        let n = self.number();
        self.floats[n as usize]
    }

    pub fn text(&mut self) -> Rc<str> {
        let n = self.number() as usize;
        self.read[n]
            .get_or_insert_with(|| self.texts[n].as_str().into())
            .clone()
    }

    pub fn pos(&mut self) -> Pos {
        let line = self.number();
        Pos::new(line, self.number())
    }

    /// Read on what was given for `source`.
    pub fn of_source(&mut self, source: &'a str) {
        self.source = source;
    }

    /// A piece of the source, by where it starts and ends.
    pub fn span(&mut self) -> &'a str {
        let start = self.number() as usize;
        &self.source[start..self.number() as usize]
    }

    pub fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> T) -> Vec<T> {
        (0..self.number()).map(|_| item(self)).collect()
    }

    pub fn optional<T>(&mut self, item: impl FnOnce(&mut Self) -> T) -> Option<T> {
        self.flag().then(|| item(self))
    }
}

/// The functions that make what `squire:parser/syntax` gave, whose generated
/// types the module `$wire` holds, into this module's types, and back: the
/// host and the guest generate those types each for itself.
macro_rules! from_wire {
    ($wire:ident) => {
        fn from_wire(
            given: Result<$wire::Encoded, $wire::SyntaxError>,
        ) -> Result<super::Encoded, crate::lexer::SyntaxError> {
            match given {
                Ok(given) => Ok(encoded(given)),
                Err(e) => Err(crate::lexer::SyntaxError {
                    line: e.at.line,
                    col: e.at.col,
                    message: e.message,
                    incomplete: e.incomplete,
                }),
            }
        }

        fn encoded(given: $wire::Encoded) -> super::Encoded {
            super::Encoded::new(given.numbers, given.texts, given.floats)
        }

        fn problem(e: $wire::Problem) -> super::Problem {
            super::Problem {
                pos: crate::lexer::Pos::new(e.at.line, e.at.col),
                message: e.message,
                is_syntax: e.is_syntax,
            }
        }

        fn problems(all: Vec<$wire::Problem>) -> Vec<super::Problem> {
            all.into_iter().map(problem).collect()
        }

        fn refusal(e: $wire::Refusal) -> super::Refusal {
            super::Refusal {
                problems: problems(e.problems),
                todos: (e.todos.iter())
                    .map(|at| crate::lexer::Pos::new(at.line, at.col))
                    .collect(),
                incomplete: e.incomplete,
            }
        }

        fn purity(known: $wire::Pure) -> super::Purity {
            match known {
                $wire::Pure::Yes => super::Purity::Pure,
                $wire::Pure::IfPassed => super::Purity::IfPassed,
                $wire::Pure::No(why) => super::Purity::Not(why),
            }
        }

        fn world_to_wire(world: &super::World) -> $wire::World {
            let param = |p: &super::ImportParam| $wire::ImportParam {
                name: p.name.clone(),
                is_named: p.is_named,
                default: p.default.clone(),
                is_symmetric: p.is_symmetric,
            };
            $wire::World {
                preamble: world.preamble.clone(),
                line: world.line,
                waits: world.waits.clone(),
                optional: world.optional.clone(),
                imports: (world.imports.iter())
                    .map(|f| $wire::Import {
                        name: f.name.clone(),
                        params: f.params.iter().map(param).collect(),
                        is_async: f.is_async,
                    })
                    .collect(),
            }
        }

        fn to_wire(sources: &super::Sources) -> $wire::Sources {
            let number = |n: usize| i64::try_from(n).expect("far fewer packages than that");
            $wire::Sources {
                files: (sources.files.iter())
                    .map(|file| $wire::Source {
                        path: file.path.into(),
                        package: number(file.package),
                        module: file.module.into(),
                        line: file.line,
                        text: file.text.into(),
                    })
                    .collect(),
                packages: (sources.packages.iter())
                    .map(|package| $wire::Package {
                        name: package.name.into(),
                        libraries: (package.libraries.iter())
                            .map(|(name, package)| $wire::Library {
                                name: (*name).into(),
                                package: number(*package),
                            })
                            .collect(),
                    })
                    .collect(),
                library: sources.library,
            }
        }
    };
}
use from_wire;
