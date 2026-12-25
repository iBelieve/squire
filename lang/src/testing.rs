//! Unit tests: `test "name" { ... }` blocks, at the top level of any file,
//! beside the code they test.
//!
//! ```text
//! fn gcd(a: Int, b: Int) -> Int symmetric(a, b) { if b == 0 { a } else { gcd(b, a % b) } }
//!
//! test "gcd of a multiple is the smaller number" {
//!     for n in [1, 7, 12] { assert_eq(gcd(n, n * 3), n) }
//! }
//! ```
//!
//! A test passes if its body runs to the end. It fails if anything in it
//! does: an `assert` or `assert_eq`, an index out of range, or `?` on an
//! `Err`. It can call everything its file can, private or not, and can
//! `await`. Tests are checked with the file (`squire check` too), but are
//! no part of what it builds to, and do not count as uses of an interface
//! its `use` lines name. `squire test` runs them; in the REPL, one runs as
//! it is entered.
//!
//! Each test starts anew: the file's top-level `let`s and `var`s are set
//! (and its modules'), then the test runs, so no test sees what another
//! changed. The file's other top-level code, what a program does, does not
//! run.
//!
//! A test has no other components: calling an imported interface fails it.
//! But a driver's `let registers = Device.mmio()` must not fail every test
//! of the functions beside it, so a top-level `let` that calls one only
//! stays unset, as does one that reads that `let`, and a test fails if it
//! uses it.
//!
//! A `fake` block stands in for an imported interface in the file's tests,
//! named as the file calls it:
//!
//! ```text
//! use squire:clock/Clock
//!
//! fake Clock {
//!     var time = u64(0)
//!     fn now() -> U64 { time }
//! }
//!
//! test "an hour is long enough" {
//!     let start = Clock.now()
//!     time += u64(3_600_000_000_000)
//!     assert(is_over(start), "it is over")
//! }
//! ```
//!
//! It has what a `provide` block for the interface would: its functions,
//! and a `resource` of its own for each one the interface hands out, or
//! that comes along with it (`Buffer`, with a device whose queues take
//! them). Each function must be as the interface has it, with the names
//! calls give; the interface's defaults are its own. It can leave
//! some out, and calling one of those fails the test. Its `const`s, `let`s
//! and `var`s are the file's, for tests to set and look at, and start anew
//! for each test, before the file's own `let`s, which can call the fake. So
//! what they start as can use the file's `const`s, but none of its `let`s. A
//! function the interface does not have (`fn answer`) is a helper for the
//! tests, `Clock.answer(...)`. An async function's fake lets other tasks run
//! before it starts, as a call to another component does.
//!
//! Fakes are no part of what a file builds to, and no code outside tests can
//! use what is in one: a file with fakes is checked without them and its
//! tests, and then with them. A package has one fake of an interface, in any
//! of its files that use it, for the tests of them all.
//!
//! What tests share, and any tests that use it, go in a file of their own
//! beside the one they are of: `clock_test.sq` for `clock.sq`
//! ([`crate::package`]). Its functions can call a fake's helpers, as a test
//! can, and a fake can be in one.
//!
//! Functions with contracts are tried without tests of theirs
//! ([`crate::property`]).
//!
//! Tests also have to reach enough of the code. `squire test` notes which
//! ways they make it go, and a function that is both complex and little
//! tested is an error ([`crate::risk`]). So is one that no test calls,
//! itself or through another, if other components can call it: one of a
//! world's exports, or of a `provide` block. One that is only an
//! `assert(false, ...)` needs none: it ends the program, so a test that called
//! it would fail.
//!
//! A [`Suite`] is a file's or package's tests. It runs each in the
//! interpreter ([`Suite::interpret`]) and compiles them
//! ([`Suite::compile`]) for the caller to run in a WebAssembly engine:
//! both must do the same.

use crate::ast::{At, Block, Expr, FnDef, Stmt, StmtKind};
use crate::check::Checker;
use crate::compile::let_names;
use crate::diag::{Diagnostic, Kind};
use crate::front::wire::Making;
use crate::interp::{self, Frame, Host, Interp};
use crate::lexer::Pos;
use crate::module::{Descriptor, FuncKind, IMPORTS_LINE, type_name};
use crate::package::{Source, own_name};
use crate::prove::{Proofs, Which};
use crate::risk::{Risk, Taken};
use crate::value::Value;
use std::cell::Cell;
use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::rc::Rc;

/// The tests of a file or a package (not its libraries', which are run
/// with the library), checked.
pub struct Suite {
    source: Source,
    checker: Checker,
    /// The prelude, the code for a world's imports if it has one, and the
    /// file.
    blocks: Vec<Block>,
    /// For each import of its world, the error that calling it is.
    unavailable: Vec<String>,
    /// What the code generator is told of its tests and its world.
    making: Making,
    /// Which statements of the file are its tests, by line.
    tests: Vec<usize>,
    /// The functions its world exports, by global name.
    exports: Vec<String>,
    /// The lines of its fakes.
    faked: Vec<RangeInclusive<u32>>,
    /// The ways its code went in the tests that ran.
    taken: Rc<Taken>,
}

/// What a test did.
#[derive(Debug, Clone, PartialEq)]
pub struct Ran {
    /// The lines it printed.
    pub printed: Vec<String>,
    pub failure: Option<Failure>,
}

/// Why a test failed.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    /// The error, which the compiled test must fail with too.
    pub message: String,
    /// The line in the test (or in the `let`, if one failed before it).
    pub line: u32,
    /// The functions it happened in, the innermost first, each with the
    /// line it was on, unless it is the prelude's.
    pub within: Vec<(String, Option<u32>)>,
    /// Why a variable it used is not set.
    pub note: Option<String>,
    /// Whether it ran into one of the interpreter's limits, which compiled
    /// code does not have.
    pub limit: bool,
}

/// The statements of `file` that set its globals.
/// The consts come first: they have their values before any code runs.
pub(crate) fn lets(file: &Block) -> Vec<&Stmt> {
    let is_let = |s: &&Stmt| matches!(s.kind, StmtKind::Let(..) | StmtKind::Unpack(..));
    let mut lets: Vec<&Stmt> = file.stmts.iter().filter(is_let).collect();
    lets.sort_by_key(|s| !s.comptime);
    lets
}

/// Whether all that `def` does is fail: it is `assert(false, ...)`.
fn only_fails(def: &FnDef) -> bool {
    let [stmt] = def.body.stmts.as_slice() else {
        return false;
    };
    let StmtKind::Expr(e) = &stmt.kind else {
        return false;
    };
    let Expr::Call(callee, args, _) = &e.node else {
        return false;
    };
    matches!(&callee.node, Expr::Var(name) if &**name == "assert")
        && matches!(args.given.first(), Some(ok) if matches!(ok.node, Expr::Bool(false)))
}

/// If `message` is the error of reading a global in `unset`, why that is
/// unset.
fn why_unset(unset: &[(Rc<str>, String)], message: &str) -> Option<String> {
    let name = message.split_once(" has no value yet")?.0;
    let (_, why) = unset.iter().find(|(n, _)| **n == *name)?;
    Some(why.clone())
}

/// A program or a library, checked: the prelude and its code.
fn program(source: &Source) -> Result<(Checker, Vec<Block>), String> {
    let (mut checker, prelude) = Checker::new();
    source
        .read_for(&mut checker, &HashSet::new())
        .map_err(|wrong| source.locate(wrong.message()))?;
    let checked = source
        .check(&mut checker, None, false)
        .map_err(|refusal| source.locate(refusal.message()))?;
    crate::comptime::build(
        &mut checker,
        &[&prelude.block, &checked.block],
        Some(source.embed()),
    )
    .map_err(|e| source.locate(format!("type error: {e}")))?;
    Ok((checker, vec![prelude.block, checked.block]))
}

/// The contracts of a program or a library, and which of them compiled code
/// does not check. A program that uses a library calls what it has marked
/// `pub`; tests are left out.
pub fn proofs(source: &Source) -> Result<Proofs, String> {
    let (checker, blocks) = program(source)?;
    Ok(crate::compile::proofs(
        &checker,
        &blocks,
        &crate::diag::public(&blocks[1]),
        Which::All,
    ))
}

/// What comptime made of a program or a library: its consts' values and
/// the copies of its functions with comptime parameters (`squire expand`).
pub fn expanded(source: &Source) -> Result<Vec<crate::expand::Expanded>, String> {
    let (checker, blocks) = program(source)?;
    Ok(crate::expand::expand(&checker, &blocks[1..]))
}

/// The same of a world's file.
pub fn world_expanded(desc: &Descriptor) -> Result<Vec<crate::expand::Expanded>, String> {
    let checked = crate::module::check_world(desc).map_err(|e| desc.source.locate(e))?;
    let own: Vec<&Block> = checked.blocks.iter().skip(1).collect();
    Ok(crate::expand::expand_all(&checked.checker, &own))
}

/// A program on its own, checked and built, and its blocks: the prelude's,
/// then its own.
#[cfg(test)]
pub(crate) fn checked_program(text: &str) -> Result<(Checker, Vec<Block>), String> {
    program(&Source::from(text.to_string()))
}

/// The same of a world's file.
pub fn world_proofs(desc: &Descriptor) -> Result<Proofs, String> {
    let checked = crate::module::check_world(desc).map_err(|e| desc.source.locate(e))?;
    Ok(crate::compile::proofs(
        &checked.checker,
        &checked.blocks,
        &desc.called_by_glue(),
        Which::All,
    ))
}

impl Suite {
    /// The tests of a program or a library.
    pub fn of_program(source: &Source) -> Result<Suite, String> {
        let source = source.for_tests();
        let (checker, blocks) = program(&source)?;
        Ok(Suite::new(&source, checker, blocks))
    }

    /// The tests of a world's file.
    pub fn of_world(mut desc: Descriptor) -> Result<Suite, String> {
        desc.source = desc.source.for_tests();
        let checked = crate::module::check_world(&desc).map_err(|e| desc.source.locate(e))?;
        let fakes = &checked.read.faked.fakes;
        let errors: Vec<String> = desc
            .imports
            .iter()
            .map(|func| {
                let name = desc.import_name(func);
                let why = match &func.interface {
                    _ if desc.has_fake(func, fakes) => "its fake does not have it".into(),
                    Some(interface) => {
                        let ty = type_name(interface);
                        format!("it is another component's (fake {ty} {{ ... }} can stand in for it)")
                    }
                    None => "it is another component's".to_string(),
                };
                format!("a test cannot call {name}: {why}")
            })
            .collect();
        // A resource's `drop` runs when a value ends, not when called.
        let exports = desc
            .exports
            .iter()
            .filter(|f| !matches!(f.kind, FuncKind::Drop(_)));
        let suite = Suite::new(&desc.source, checked.checker, checked.blocks);
        Ok(Suite {
            making: crate::compile::given::tests(&suite.tests, Some(&desc), &errors),
            unavailable: errors,
            exports: exports.map(|f| desc.export_name(f)).collect(),
            faked: fakes.iter().map(|f| f.lines.clone()).collect(),
            ..suite
        })
    }

    fn new(source: &Source, checker: Checker, blocks: Vec<Block>) -> Suite {
        let file = blocks.last().expect("the file");
        let mut tests: Vec<usize> = (0..file.stmts.len())
            .filter(|&i| {
                let stmt = &file.stmts[i];
                matches!(stmt.kind, StmtKind::Test(..)) && source.is_own(stmt.pos.line)
            })
            .collect();
        tests.sort_by_key(|&i| file.stmts[i].pos.line);
        // What the constants run counts as tested: it runs at each build.
        let taken: Rc<Taken> = Rc::default();
        let all: Vec<&Block> = blocks.iter().collect();
        // It worked as the file was checked.
        let _ = crate::comptime::run(&all, Some(source.embed()), Some(taken.clone()));
        Suite {
            source: source.clone(),
            checker,
            blocks,
            unavailable: Vec::new(),
            making: crate::compile::given::tests(&tests, None, &[]),
            tests,
            exports: Vec::new(),
            faked: Vec::new(),
            taken,
        }
    }

    pub fn checker(&self) -> &Checker {
        &self.checker
    }

    pub fn file(&self) -> &Block {
        self.blocks.last().expect("the file")
    }

    /// Its tests, in order: each one's name, and its line in the source
    /// (see [`Source::place_line`]).
    pub fn tests(&self) -> impl Iterator<Item = (&str, u32)> {
        self.bodies().map(|(stmt, name, _)| (name, stmt.pos.line))
    }

    fn bodies(&self) -> impl Iterator<Item = (&Stmt, &str, &At<Expr>)> {
        self.tests.iter().map(|&i| {
            let stmt = &self.file().stmts[i];
            match &stmt.kind {
                StmtKind::Test(name, body) => (stmt, &**name, body),
                _ => unreachable!("only tests are listed"),
            }
        })
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    /// Its tests, compiled to one core module, which imports the console's
    /// `print` and exports a function for each
    /// ([`crate::compile::test_export`]), to call in an instance of its
    /// own.
    pub fn compile(&self) -> Result<Vec<u8>, String> {
        self.module(false)
    }

    /// [`Suite::compile`], with every secret passed through an import as it
    /// is made and as it is revealed ([`crate::compile::MARKS`]), for a
    /// caller who watches what the code does with them.
    pub fn compile_marked(&self) -> Result<Vec<u8>, String> {
        self.module(true)
    }

    fn module(&self, marked: bool) -> Result<Vec<u8>, String> {
        let mut making = self.making.clone();
        if let Making::Tests(tests) = &mut making {
            tests.marked = marked;
        }
        crate::compile::test_module(&self.checker, &self.blocks, making)
    }

    /// Run test `i` in the interpreter. It recurses deeply: call this on a
    /// thread with a large stack.
    pub fn interpret(&self, i: usize) -> Ran {
        let (_, _, body) = self.bodies().nth(i).expect("a test");
        let (mut interp, missing) = self.with_host();
        interp.taken = Some(self.taken.clone());
        let mut unset = Vec::new();
        let result = self.run(&mut interp, body, &missing, &mut unset);
        let failure = result.err().map(|e| Failure {
            within: self.within(&e.frames),
            note: why_unset(&unset, &e.message)
                .map(|why| format!("the let that sets it could not run: {why}")),
            line: e.line,
            limit: interp::is_limit(&e.message),
            message: e.message,
        });
        Ran {
            printed: interp.output.take(),
            failure,
        }
    }

    /// An interpreter with no other components, and whether the code it ran
    /// called one.
    fn with_host(&self) -> (Interp, Rc<Cell<bool>>) {
        let mut interp = Interp::default();
        interp.set_constants(self.checker.built.clone());
        let missing = Rc::new(Cell::new(false));
        let errors = self.unavailable.clone();
        let host: Rc<dyn Host> = {
            let missing = missing.clone();
            Rc::new(move |import: u32, _: Vec<Value>| {
                missing.set(true);
                Err(errors[import as usize].clone())
            })
        };
        interp.host = Some(host);
        interp.start();
        (interp, missing)
    }

    /// An interpreter with the globals set, but for those that call another
    /// component.
    pub fn interp(&self) -> Result<Interp, String> {
        let (mut interp, missing) = self.with_host();
        self.set_globals(&mut interp, &missing, &mut Vec::new())
            .map_err(|e| e.message)?;
        Ok(interp)
    }

    /// The functions of the file or package, in order: not its libraries',
    /// its fakes', those in files of tests, nor those that the compiler writes: a record's layout's, and
    /// what passes a world's streams on.
    fn functions(&self) -> Vec<&FnDef> {
        let mut out: Vec<&FnDef> = Vec::new();
        for stmt in &self.file().stmts {
            let line = stmt.pos.line;
            if line >= IMPORTS_LINE
                || self.source.is_in_tests(line)
                || self.faked.iter().any(|lines| lines.contains(&line))
            {
                continue;
            }
            match &stmt.kind {
                StmtKind::Fn(def) => out.push(def),
                StmtKind::Impl(imp) => out.extend(imp.methods.iter().map(|m| &**m)),
                StmtKind::Trait(def) => {
                    out.extend(def.methods.iter().filter(|m| m.default).map(|m| &*m.def));
                }
                _ => {}
            }
        }
        out.retain(|def| {
            !def.layout && !def.is_check() && !def.is_comptime_copy() && self.source.is_own(def.pos.line)
        });
        out.sort_by_key(|def| def.pos);
        out
    }

    /// How risky each function is, in order, after the tests that ran
    /// ([`Suite::interpret`]).
    pub fn risks(&self) -> Vec<Risk> {
        let name = |def: &FnDef| own_name(def.name.as_deref().expect("named")).to_string();
        let functions = self.functions().into_iter();
        functions
            .map(|def| Risk::of(def, &name(def), &self.taken))
            .collect()
    }

    /// What the tests leave out, once they all ran: each function that is
    /// too risky ([`crate::risk`]), and each that other components can call
    /// but no test does. In line order.
    pub fn untested(&self) -> Vec<Diagnostic> {
        let at = |pos: Pos, message: String| {
            let col = pos.col;
            Diagnostic::new(Kind::Type, Pos { col, ..pos }, message)
        };
        let risks = self.risks().into_iter().filter(Risk::is_over);
        let mut found: Vec<Diagnostic> = risks.map(|r| at(r.pos, r.message())).collect();
        for def in self.functions() {
            let name = def.name.as_deref().expect("named");
            if !only_fails(def) && self.exports.iter().any(|e| e == name) && !self.taken.called(def) {
                let message = format!(
                    "no test calls {}, which other components can call: write a test that does",
                    own_name(name)
                );
                found.push(at(def.pos, message));
            }
        }
        found.sort_by_key(|d| (d.line, d.col));
        found
    }

    /// The functions `frames` are in, but for those that say nothing of
    /// where the error is: `assert_eq`, and an import's, which only calls
    /// it.
    pub fn within(&self, frames: &[Frame]) -> Vec<(String, Option<u32>)> {
        // The block that defines a function, unless it is inside another.
        let block_of = |frame: &Frame| {
            let is_it = |s: &Stmt| matches!(&s.kind, StmtKind::Fn(def) if Rc::ptr_eq(def, &frame.def));
            self.blocks.iter().position(|b| b.stmts.iter().any(is_it))
        };
        let file = self.blocks.len() - 1;
        let place = |frame: &Frame| match block_of(frame) {
            Some(0) if frame.name() == "assert_eq" => None,
            Some(0) => Some((frame.name().to_string(), None)),
            Some(block) if block != file || frame.def.pos.line >= IMPORTS_LINE => None,
            _ => Some((own_name(frame.name()).to_string(), Some(frame.line))),
        };
        frames.iter().filter_map(place).collect()
    }

    /// Set the globals. Those whose `let` called an import go in `unset`,
    /// with its error.
    fn set_globals(
        &self,
        interp: &mut Interp,
        missing: &Cell<bool>,
        unset: &mut Vec<(Rc<str>, String)>,
    ) -> Result<(), Box<interp::Error>> {
        for block in &self.blocks {
            interp.hoist_globals(block);
            for stmt in lets(block) {
                match interp.run_top(stmt) {
                    Ok(_) => {}
                    Err(e) => {
                        let why = match missing.take() {
                            true => e.message.clone(),
                            false => match why_unset(unset, &e.message) {
                                Some(why) => why,
                                None => return Err(e),
                            },
                        };
                        unset.extend(let_names(stmt).into_iter().map(|n| (n.clone(), why.clone())));
                    }
                }
            }
        }
        Ok(())
    }

    /// Set the globals, run the test's `body`, and drop what the globals
    /// hold.
    fn run(
        &self,
        interp: &mut Interp,
        body: &At<Expr>,
        missing: &Cell<bool>,
        unset: &mut Vec<(Rc<str>, String)>,
    ) -> Result<(), Box<interp::Error>> {
        self.set_globals(interp, missing, unset)?;
        interp.run_test(body)?;
        interp.end_program().map_err(|message| {
            Box::new(interp::Error {
                message,
                contract: false,
                line: body.pos.line,
                frames: Vec::new(),
            })
        })
    }
}
