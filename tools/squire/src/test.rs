//! `squire test`: run the tests of Squire files ([`lang::testing`]).
//!
//! Each test runs twice, in the interpreter and compiled, as the program
//! itself would be, and must print the same and end the same: a
//! difference is a bug of the language's, and fails the test too. A test
//! that runs into a limit of the interpreter's (steps, nesting, output)
//! fails there, and does not run compiled, where it might never end.
//!
//! Functions with contracts are tried with made-up arguments too, in the
//! interpreter (`lang/parser/property.sq`): only one that fails gets a line.
//!
//! It prints a line for each test, and for one that failed the error, the
//! line it is on and what the test printed; with `--json`, one JSON object
//! a line for each test. A file with errors shows them, as `check` does,
//! and none of its tests run.
//!
//! Once all of a file's tests pass, it shows what they leave out, as errors
//! too: a function that is complex and too little tested (`risky-code`:
//! `lang/parser/risk.sq`), and one that other components can call but no test does
//! (`untested-export`); and what only they use, but the program has
//! (`test-only`), or nothing does (`unused-code`). Not with `--only`, which leaves tests out.
//!
//! With `--timing`, it runs the tests that make a secret (`secret(x)`)
//! compiled, under Valgrind, and one fails if the time it takes shows a
//! secret: see [`timing`]. It checks nothing else.
//!
//! It exits with 1 if a test failed, a file has errors or there was no test
//! to run.

use crate::{Options, checked_source, is_data, timing};
use lang::compile::{MARKS, test_export};
use lang::diag::{Diagnostic, json_str};
use lang::front::wire::{Risk, TriedResult};
use lang::package::{MANIFEST, Source, sources};
use lang::testing::{Failure, Ran, Suite};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::mpsc::channel;
use wasmtime::{Caller, Config, Engine, Instance, Linker, Module, Store};

/// How much a compiled test may do, in WebAssembly instructions, and
/// print, in bytes: far more than one that the interpreter's limits let
/// end, so only a wrongly compiled one runs into them.
const FUEL: u64 = 50_000_000_000;
const MAX_PRINTED: usize = 16 << 20;

/// The stack tests run on: the interpreter recurses deeply.
pub(crate) const STACK: usize = 256 << 20;

/// Which tests to run, and how.
#[derive(Default)]
pub struct Tests {
    /// Those with this in their names.
    pub only: Option<String>,
    /// Watch the time they take ([`timing`]).
    pub timing: bool,
}

impl Tests {
    fn has(&self, name: &str) -> bool {
        self.only.as_ref().is_none_or(|text| name.contains(text))
    }
}

pub fn run(options: Options, tests: Tests) -> ExitCode {
    let timing = tests.timing;
    let tests = programs(&options.files)
        .and_then(|files| test_files(&files, &options, &tests, |line| println!("{line}")));
    match tests {
        Ok(totals) => totals.finish(options.json, timing),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}

/// Test `files`, as many at once as there are processors. `show` gets the
/// lines to print in the files' order, each as soon as those before it are
/// there. Stops at the first file whose tests cannot run.
fn test_files(
    files: &[PathBuf],
    options: &Options,
    which: &Tests,
    mut show: impl FnMut(String),
) -> Result<Totals, String> {
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let (lines, shown): (Vec<_>, Vec<_>) = files.iter().map(|_| channel()).unzip();
    let work = Mutex::new(files.iter().zip(lines));
    let next = || work.lock().expect("no panic").next();
    std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for _ in 0..workers.min(files.len()) {
            let thread = std::thread::Builder::new().stack_size(STACK);
            let tests = || {
                while let Some((file, lines)) = next() {
                    let mut totals = Totals::default();
                    let result = test_file(file, options, which, &mut totals, &|line| {
                        // Nobody listens once a file before it could not run.
                        let _ = lines.send(Shown::Line(line));
                    });
                    let _ = lines.send(Shown::End(result.map(|()| totals)));
                }
            };
            threads.push(thread.spawn_scoped(scope, tests).expect("a thread"));
        }
        let mut totals = Totals::default();
        for file in shown {
            for part in file {
                match part {
                    Shown::Line(line) => show(line),
                    Shown::End(Ok(more)) => totals.add(more),
                    Shown::End(Err(e)) => {
                        // Start no more files.
                        work.lock().expect("no panic").by_ref().for_each(drop);
                        return Err(e);
                    }
                }
            }
        }
        for thread in threads {
            thread.join().expect("no panic");
        }
        Ok(totals)
    })
}

/// What a file's tests give while they run.
enum Shown {
    /// A line to print.
    Line(String),
    /// They are done, or could not run.
    End(Result<Totals, String>),
}

/// Run `f` where the interpreter can.
fn on_large_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(f);
    thread.expect("a thread").join().expect("no panic")
}

/// How risky each function of `source`, which has no errors, is after its
/// tests: the riskiest first. Or if a test fails, its name: what the others
/// leave out then says little.
pub fn risks(source: &Source, wit: &Path) -> Result<Result<Vec<Risk>, String>, String> {
    let (source, wit) = (source.clone(), wit.to_path_buf());
    let tests = move || {
        let suite = suite(&source, &wit)?;
        for (i, (name, _)) in suite.tests().enumerate() {
            if suite.interpret(i).failure.is_some() {
                return Ok(Err(name.to_string()));
            }
        }
        let mut risks = suite.risks();
        risks.sort_by(|a, b| b.score.total_cmp(&a.score));
        Ok(Ok(risks))
    };
    on_large_stack(tests)
}

/// The programs `files` name: a folder that is no package stands for those
/// in it.
fn programs(files: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for file in files {
        let path = Path::new(file);
        if path.is_dir() && !path.join(MANIFEST).exists() {
            out.extend(sources(path, &|_| false)?);
        } else if is_data(file) {
            return Err(format!("{file} is a data file, with no code in it"));
        } else {
            out.push(path.to_path_buf());
        }
    }
    Ok(out)
}

#[derive(Default)]
struct Totals {
    passed: usize,
    failed: usize,
    /// Functions whose contracts held for made-up arguments, and those that
    /// no made-up arguments suit.
    held: usize,
    unsuited: Vec<String>,
    /// Files with errors: their tests could not run, or leave too much out.
    broken: usize,
}

impl Totals {
    fn add(&mut self, more: Totals) {
        self.passed += more.passed;
        self.failed += more.failed;
        self.held += more.held;
        self.unsuited.extend(more.unsuited);
        self.broken += more.broken;
    }

    fn finish(&self, json: bool, timing: bool) -> ExitCode {
        if !json {
            let broken = match self.broken {
                0 => String::new(),
                n => format!(", {n} file(s) with errors"),
            };
            println!("{} passed, {} failed{broken}", self.passed, self.failed);
            if self.held > 0 {
                println!(
                    "{} function(s) with contracts held for made-up arguments",
                    self.held
                );
            }
            for name in &self.unsuited {
                println!("no made-up arguments suit {name}: only its tests try it");
            }
        }
        if self.passed + self.held + self.failed + self.broken == 0 {
            eprintln!(
                "there was no test to run{}",
                if timing { " that makes a secret" } else { "" }
            );
        }
        match self.passed + self.held > 0 && self.failed + self.broken == 0 {
            true => ExitCode::SUCCESS,
            false => ExitCode::from(1),
        }
    }
}

/// Test one file, with `show` for each line to print.
fn test_file(
    path: &Path,
    options: &Options,
    which: &Tests,
    totals: &mut Totals,
    show: &dyn Fn(String),
) -> Result<(), String> {
    let source = Source::load(path)?;
    let in_file = |e: String| format!("{}: {e}", path.display());
    let mut checked = match checked_source(&source, &options.wit, false).map_err(in_file)? {
        Ok(checked) => checked,
        Err(errors) => {
            totals.broken += 1;
            shown(&source, &errors, options.json).for_each(show);
            return Ok(());
        }
    };
    let suite = match checked.suite() {
        Some(suite) => suite,
        None => suite(&source, &options.wit).map_err(in_file)?,
    };
    let chosen: Vec<usize> = suite
        .tests()
        .enumerate()
        .filter(|(_, (name, _))| which.has(name))
        .map(|(i, _)| i)
        .collect();
    let mut report = |result: Outcome| {
        match result.why.is_empty() {
            true => totals.passed += 1,
            false => totals.failed += 1,
        }
        match options.json {
            true => show(result.json()),
            false => show(result.text()),
        }
    };
    if which.timing {
        for watched in timing::watch(&suite, &chosen).map_err(in_file)? {
            let (name, line) = suite.tests().nth(watched.test).expect("a test");
            let (file, line) = suite.source().place_line(line);
            report(Outcome {
                name: name.into(),
                file: file.into(),
                line,
                why: watched.why,
                printed: Vec::new(),
            });
        }
        return Ok(());
    }
    if !chosen.is_empty() {
        let compiled = Compiled::new(&suite).map_err(in_file)?;
        for i in chosen {
            report(run_test(&suite, &compiled, i));
        }
    }
    let found = tried(&suite, which).map_err(in_file)?;
    found.broken.into_iter().for_each(report);
    totals.held += found.held;
    totals.unsuited.extend(found.unsuited);
    // What the tests leave out says nothing if some did not run to the end.
    if which.only.is_none() && totals.failed == 0 {
        let mut errors = checked.unused();
        errors.extend(suite.untested());
        errors.sort_by_key(|d| (d.line, d.col));
        totals.broken += usize::from(!errors.is_empty());
        shown(&source, &errors, options.json).for_each(show);
    }
    Ok(())
}

/// What came of trying functions with made-up arguments.
#[derive(Default)]
struct Found {
    broken: Vec<Outcome>,
    held: usize,
    unsuited: Vec<String>,
}

/// Try the functions of `suite` that have contracts, those that `which`
/// names.
fn tried(suite: &Suite, which: &Tests) -> Result<Found, String> {
    let mut found = Found::default();
    for one in suite.tried(which.only.as_deref())? {
        let (file, line) = suite.source().place_line(one.line);
        match one.result {
            TriedResult::Held => found.held += 1,
            TriedResult::NoCall => found.unsuited.push(format!("{} ({file}:{line})", one.name)),
            TriedResult::Broken(broken) => {
                let mut why = vec![broken.message];
                why.extend(places(suite, &broken.within));
                why.push(format!("to keep it as a test: {}", broken.test));
                found.broken.push(Outcome {
                    name: broken.call,
                    file: file.into(),
                    line,
                    why,
                    printed: Vec::new(),
                });
            }
        }
    }
    Ok(found)
}

/// The functions an error happened in, a line each.
fn places(suite: &Suite, within: &[(String, Option<u32>)]) -> Vec<String> {
    let place = |(name, line): &(String, Option<u32>)| match line {
        Some(line) => {
            let (file, line) = suite.source().place_line(*line);
            format!("in {name}, {file}:{line}")
        }
        None => format!("in {name}"),
    };
    within.iter().map(place).collect()
}

/// `errors`, in `source`, a line each to print (in JSON, with their fixes).
pub fn shown(source: &Source, errors: &[Diagnostic], json: bool) -> impl Iterator<Item = String> {
    errors.iter().map(move |error| {
        let (path, placed) = source.place(error);
        match json {
            true => placed.json(path, source.fix(error).as_ref()),
            false => placed.show(path),
        }
    })
}

fn suite(source: &Source, wit: &Path) -> Result<Suite, String> {
    match source.header()? {
        lang::module::Header::Program => Suite::of_program(source),
        _ => lang::wit::suite(source, wit),
    }
}

/// How a test went.
struct Outcome {
    name: String,
    file: String,
    /// The line it failed on, or else its own.
    line: u32,
    /// Why it failed, a line each; empty if it passed.
    why: Vec<String>,
    printed: Vec<String>,
}

impl Outcome {
    fn text(&self) -> String {
        if self.why.is_empty() {
            return format!("ok    {}: {}", self.file, self.name);
        }
        let mut out = format!("FAIL  {}:{}: {}", self.file, self.line, self.name);
        for line in self.why.iter().flat_map(|w| w.lines()) {
            out.push_str(&format!("\n      {line}"));
        }
        if !self.printed.is_empty() {
            out.push_str("\n      it printed:");
            for line in &self.printed {
                out.push_str(&format!("\n        {line}"));
            }
        }
        out
    }

    fn json(&self) -> String {
        let strings = |all: &[String]| all.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",");
        format!(
            "{{\"file\":{},\"line\":{},\"test\":{},\"passed\":{},\"why\":[{}],\"printed\":[{}]}}",
            json_str(&self.file),
            self.line,
            json_str(&self.name),
            self.why.is_empty(),
            strings(&self.why),
            strings(&self.printed)
        )
    }
}

/// Run test `i` both ways.
fn run_test(suite: &Suite, compiled: &Compiled, i: usize) -> Outcome {
    let (name, line) = suite.tests().nth(i).expect("a test");
    let interpreted = suite.interpret(i);
    let mut why = Vec::new();
    let mut at = line;
    if let Some(failure) = &interpreted.failure {
        at = failure.line;
        why.push(failure.message.clone());
        why.extend(places(suite, &failure.within));
        why.extend(failure.note.clone());
    }
    if !interpreted.failure.as_ref().is_some_and(|f| f.limit) {
        why.extend(difference(&interpreted, &compiled.run(i)));
    }
    let (file, line) = suite.source().place_line(at);
    Outcome {
        name: name.into(),
        file: file.into(),
        line,
        why,
        printed: interpreted.printed,
    }
}

/// How a test's compiled run, what it printed and its error, differs from
/// the interpreter's.
fn difference(interpreted: &Ran, compiled: &(Vec<String>, Option<String>)) -> Option<String> {
    let ended = |error: Option<&String>| match error {
        Some(error) => format!("failed: {error}"),
        None => "passed".into(),
    };
    let expected = interpreted.failure.as_ref().map(|f: &Failure| &f.message);
    let what = if expected != compiled.1.as_ref() {
        format!(
            "interpreted, it {}; compiled, it {}",
            ended(expected),
            ended(compiled.1.as_ref())
        )
    } else if interpreted.printed != compiled.0 {
        format!("compiled, it printed: {}", compiled.0.join("\n"))
    } else {
        return None;
    };
    Some(format!(
        "the interpreter and the compiler differ, a bug in Squire itself: {what}"
    ))
}

/// A suite's tests, compiled.
struct Compiled {
    engine: Engine,
    module: Module,
}

impl Compiled {
    fn new(suite: &Suite) -> Result<Compiled, String> {
        let wasm = suite.compile()?;
        let engine = Engine::new(&config()).map_err(|e| format!("{e:?}"))?;
        let module = Module::new(&engine, &wasm).map_err(|e| format!("compiling the tests: {e:?}"))?;
        Ok(Compiled { engine, module })
    }

    /// Run test `i` in an instance of its own: what it printed, and its
    /// error.
    fn run(&self, i: usize) -> (Vec<String>, Option<String>) {
        let mut store = Store::new(&self.engine, Printed::default());
        let result = call(&self.module, i, &mut store);
        let error = result.unwrap_or_else(|trap| Some(format!("trap: {trap:?}")));
        (store.into_data().lines, error)
    }
}

/// How compiled tests run.
pub(crate) fn config() -> Config {
    let mut config = Config::new();
    config.wasm_gc(true);
    config.wasm_function_references(true);
    config.wasm_exceptions(true);
    config.wasm_multibyte_array_access(true);
    config.consume_fuel(true);
    config
}

/// Run test `i` of the compiled tests `module` in an instance of its own:
/// its error, if it fails.
pub(crate) fn call(
    module: &Module,
    i: usize,
    store: &mut Store<Printed>,
) -> wasmtime::Result<Option<String>> {
    let mut linker = Linker::new(module.engine());
    linker.func_wrap("squire:console/console@0.1.0", "print", print)?;
    linker.func_wrap(MARKS, "hide", |mut caller: Caller<'_, Printed>, value: i64| {
        caller.data_mut().secrets += 1;
        timing::hide(value)
    })?;
    linker.func_wrap(MARKS, "show", timing::show)?;
    store.set_fuel(FUEL)?;
    let instance = linker.instantiate(&mut *store, module)?;
    let test = instance.get_typed_func::<(u32, u32), u32>(&mut *store, &test_export(i))?;
    let result = test.call(&mut *store, (0, 0))?;
    read_result(store, &instance, result)
}

/// What a compiled test printed.
#[derive(Default)]
pub(crate) struct Printed {
    lines: Vec<String>,
    bytes: usize,
    /// How many numbers, Bools and bytes it made secrets, if it was compiled
    /// to say so.
    pub secrets: usize,
}

/// The console's `print`.
fn print(mut caller: Caller<'_, Printed>, ptr: u32, len: u32) -> wasmtime::Result<()> {
    let memory = caller.get_export("memory").and_then(|m| m.into_memory());
    let memory = memory.expect("its memory");
    let mut bytes = vec![0; len as usize];
    memory.read(&caller, ptr as usize, &mut bytes)?;
    let printed = caller.data_mut();
    printed.bytes += bytes.len() + 1;
    if printed.bytes > MAX_PRINTED {
        return Err(wasmtime::Error::msg("the compiled test prints without end"));
    }
    let text = String::from_utf8_lossy(&bytes);
    printed.lines.extend(text.split('\n').map(String::from));
    Ok(())
}

/// The error in the `result<_, string>` at `ptr`, if it is one.
fn read_result(
    store: &mut Store<Printed>,
    instance: &Instance,
    ptr: u32,
) -> wasmtime::Result<Option<String>> {
    let memory = instance.get_memory(&mut *store, "memory").expect("its memory");
    let mut result = [0; 12];
    memory.read(&*store, ptr as usize, &mut result)?;
    if result[0] == 0 {
        return Ok(None);
    }
    let word = |at: usize| u32::from_le_bytes(result[at..at + 4].try_into().expect("four bytes")) as usize;
    let mut text = vec![0; word(8)];
    memory.read(&*store, word(4), &mut text)?;
    Ok(Some(String::from_utf8_lossy(&text).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each test of `source`, as `squire test` shows it.
    fn run(source: Source) -> Vec<String> {
        run_in(source, Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit"))
    }

    /// [`run`], with the WIT files in `wit`.
    fn run_in(source: Source, wit: PathBuf) -> Vec<String> {
        let tests = move || {
            let mut found = crate::check_source(&source, &wit).unwrap();
            // The tests here are short: what they call is beside them.
            found.retain(|d| d.code != "test-only" && d.code != "unused-code");
            assert_eq!(found, []);
            let suite = suite(&source, &wit).unwrap();
            let compiled = Compiled::new(&suite).unwrap();
            (0..suite.tests().count())
                .map(|i| run_test(&suite, &compiled, i).text())
                .collect()
        };
        let thread = std::thread::Builder::new().stack_size(STACK).spawn(tests);
        thread.unwrap().join().unwrap()
    }

    /// The one test of a program, `body` after `code`: how it went. Its
    /// file's path is empty.
    fn one(code: &str, body: &str) -> String {
        let shown = run(Source::from(
            format!("{code}\ntest \"t\" {{\n{body}\n}}\n").as_str(),
        ));
        assert_eq!(shown.len(), 1, "{shown:?}");
        shown[0].clone()
    }

    /// Files run at once, but what they print comes in their order.
    #[test]
    fn files_are_shown_in_order() {
        let dir = std::env::temp_dir().join(format!("squire-test-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, code: &str| {
            let path = dir.join(name);
            std::fs::write(&path, code).unwrap();
            path
        };
        // The first takes the longest.
        let slow = "var n = 0\nwhile n < 100000 { n += 1 }\nassert_eq(n, 1)";
        let mut files = vec![file("slow.sq", &format!("test \"slow\" {{\n{slow}\n}}\n"))];
        files.extend((0..9).map(|i| file(&format!("{i}.sq"), "test \"a\" { }\ntest \"b\" { }\n")));
        let options = Options {
            files: Vec::new(),
            json: false,
            wit: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit"),
        };
        let run = |files: &[PathBuf]| {
            let mut lines = Vec::new();
            let totals = test_files(files, &options, &Tests::default(), |line| lines.push(line));
            (lines, totals.map(|t| (t.passed, t.failed, t.broken)))
        };
        let (lines, totals) = run(&files);
        let missing = run(&[files[1].clone(), dir.join("missing.sq"), files[2].clone()]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(totals, Ok((18, 1, 0)));
        assert!(lines[0].starts_with("FAIL"), "{lines:#?}");
        let ok = |i: usize, name| format!("ok    {}: {name}", files[i].display());
        let rest: Vec<String> = (1..10).flat_map(|i| [ok(i, "a"), ok(i, "b")]).collect();
        assert_eq!(lines[1..], rest);
        // What comes before a file that cannot be read is shown.
        assert_eq!(missing.0, [ok(1, "a"), ok(1, "b")]);
        assert!(missing.1.is_err());
    }

    /// What only tests use is an error once they pass.
    #[test]
    fn what_only_tests_use_is_shown() {
        let dir = std::env::temp_dir().join(format!("squire-only-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.sq");
        let code = "use squire:clock/Clock\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(Clock.now())\n    Ok(nil)\n}\nfake Clock { fn now() -> U64 { u64(1) } }\ntest \"runs\" { help()? }\nfn help() -> Result<Nil, Str> { run([]) }\n";
        std::fs::write(&file, code).unwrap();
        let options = Options {
            files: Vec::new(),
            json: false,
            wit: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit"),
        };
        let shown = |only: Option<&str>| {
            let mut lines = Vec::new();
            let which = Tests {
                only: only.map(str::to_string),
                ..Tests::default()
            };
            let totals = test_files(std::slice::from_ref(&file), &options, &which, |line| {
                lines.push(line)
            })
            .unwrap();
            assert_eq!((totals.passed, totals.failed), (1, 0), "{lines:?}");
            (lines, totals.broken)
        };
        let (all, only) = (shown(None), shown(Some("runs")));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((all.0.len(), all.1), (2, 1), "{all:?}");
        assert!(
            all.0[1].contains("a.sq:8:1: type error[test-only]: only tests call help: move it to a_test.sq"),
            "{all:?}"
        );
        assert_eq!((only.0.len(), only.1), (1, 0), "{only:?}");
    }

    #[test]
    fn functions_with_contracts_are_tried() {
        let code = "fn next(n: Int) -> Int ensures result > n { n + 1 }\nfn half(n: Int) -> Int\n    requires n % 2 == 0\n    ensures result * 2 != 6\n{\n    n / 2\n}\nfn never(n: Int) -> Int requires n > 5 && n < 5 { n }\n";
        let found = |only: Option<&str>| {
            let which = Tests {
                only: only.map(String::from),
                timing: false,
            };
            let run = move || {
                let suite = suite(&Source::from(code), Path::new("wit")).unwrap();
                let found = tried(&suite, &which).unwrap();
                let broken: Vec<String> = found.broken.iter().map(Outcome::text).collect();
                (broken, found.held, found.unsuited)
            };
            let thread = std::thread::Builder::new().stack_size(STACK).spawn(run);
            thread.unwrap().join().unwrap()
        };
        let (broken, held, unsuited) = found(None);
        assert_eq!(
            broken,
            [
                "FAIL  :2: half(6)\n      half ensures result * 2 != 6, but result is 3\n      in half, :4\n      to keep it as a test: test \"half\" { let _ = half(6) }"
            ]
        );
        assert_eq!((held, unsuited), (1, vec!["never (:8)".to_string()]));
        assert_eq!(found(Some("nex")), (vec![], 1, vec![]));
    }

    #[test]
    fn a_test_passes_if_its_body_ends() {
        let code = "record P { x: Int, name: Str }\nfn half(x: Int) -> Result<Int, Str> {\n    if x % 2 == 0 { Ok(x / 2) } else { Err(\"odd: {x}\") }\n}";
        for body in [
            "",
            "print(half(2))",
            "assert_eq(half(4)?, 2)",
            "assert_eq([Some(\"a\")], [Some(\"a\")])",
            "assert_eq(P { x: 1, name: \"a\" }, P { x: 1, name: \"a\" })",
            "assert_eq(await at_once([fn() { await yield_now(); 1 }, fn() { 2 }]), [1, 2])",
        ] {
            assert_eq!(one(code, body), "ok    : t", "{body}");
        }
        assert_eq!(
            one(code, "print(\"a\\nb\")\nassert_eq(\"1\", \"2\")"),
            "FAIL  :7: t\n      assert: got [\"1\"], want [\"2\"]\n      it printed:\n        a\n        b"
        );
        assert_eq!(one(code, "\nprint(half(3)?)"), "FAIL  :7: t\n      odd: 3");
        assert_eq!(
            one(code, "defer { print(\"cleanup\") }\nprint(half(3)?)"),
            "FAIL  :7: t\n      odd: 3"
        );
    }

    /// Work stops with its defers, though only a test ever stops any.
    #[test]
    fn a_test_can_stop_work() {
        let code = "var is_over = false\nfn slow() -> Int {\n    defer { is_over = true }\n    for _ in 0..9 { await yield_now() }\n    1\n}";
        let body = "let got = await first_of([fn() { await slow() }, fn() { await yield_now(); 2 }])\nassert_eq((got, is_over), (2, true))";
        assert_eq!(one(code, body), "ok    : t");
    }

    /// A copy of a function with a comptime parameter, and what that calls, are only lent
    /// what is lent to them.
    #[test]
    fn copies_of_functions_hold_resources() {
        let code = "var log: List<Str> = []\nresource File { n: Int }\nfn File.drop(self) { log.push(\"file {self.n}\") }\nresource Box<T> { v: T }\nfn Box<T>.drop(self) -> Nil { log.push(\"box\") }\nfn Box<T>.inside(self) -> lent T { self.v }\nfn look<T>(_x: T) -> Nil { log.push(\"looks\") }\nfn put<T>(own v: T) -> Nil { let b = Box { v }; look(b.inside()) }\nfn copied<T>(own v: T, comptime n: Int) -> Nil { log.push(\"{n}\"); let b = Box { v }; look(b.inside()) }\nfn passed<T>(own v: T, comptime n: Int) -> Nil { log.push(\"{n}\"); put(v) }";
        let body = "copied(File { n: 1 }, n: 2)\npassed(File { n: 3 }, n: 4)\nassert_eq(log, [\"2\", \"looks\", \"box\", \"file 1\", \"4\", \"looks\", \"box\", \"file 3\"])";
        assert_eq!(one(code, body), "ok    : t");
    }

    /// A library's time limits wait with the timer of the program that uses it.
    #[test]
    fn a_library_can_have_time_limits() {
        let dir = std::env::temp_dir().join(format!("squire-library-limits-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("soon/package.sqd", "package: \"test:soon@0.1.0\"\n");
        write(
            "soon/lib.sq",
            "pub fn soon(work: fn() -> Int) -> Option<Int> { within 5 { Some(await work()) } else { None } }\ntest \"in time\" { assert_eq(await soon(fn() { await yield_now(); 1 }), Some(1)) }\n",
        );
        write(
            "p/package.sqd",
            "package: \"test:p@0.1.0\"\nlibrary soon { path: \"../soon\" }\n",
        );
        write(
            "p/main.sq",
            "use squire:clock/Timer\nuse soon/soon\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(await soon(fn() { await yield_now(); 1 }))\n    Ok(nil)\n}\nfake Timer { fn wait_for(_ns: U64) { await yield_now() } }\ntest \"t\" { await run([])? }\n",
        );
        let shown = ["soon", "p"].map(|name| Source::load(&dir.join(name)).map(run).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        let ok = |file: &str, test: &str| [format!("ok    {}: {test}", dir.join(file).display())];
        assert_eq!(shown, [ok("soon/lib.sq", "in time"), ok("p/main.sq", "t")]);
    }

    #[test]
    fn a_failure_says_where_it_is() {
        assert_eq!(
            one(
                "fn part(x: Int) -> Int {\n    12 / x\n}",
                "print([1, 0].iter().map(part).to_list())"
            ),
            "FAIL  :5: t\n      division by zero\n      in part, :2\n      in Iter.map\n      in Iter.to_list"
        );
    }

    #[test]
    fn each_test_starts_anew() {
        let source = "const start = 1\nvar n = start\nfn bump() { n += 1 }\nprint(\"the program\")\nbump()\ntest \"a\" { bump(); assert_eq(n, 2) }\ntest \"b\" { bump(); assert_eq(n, 2) }\ntest \"c\" { print(n); assert(false, \"no\") }\n";
        assert_eq!(
            run(Source::from(source)),
            [
                "ok    : a",
                "ok    : b",
                "FAIL  :8: c\n      assert: no\n      it printed:\n        1"
            ]
        );
    }

    #[test]
    fn an_endless_test_is_stopped() {
        let shown = one("", "while true { }");
        assert!(shown.contains("is there an endless loop?"), "{shown}");
        let shown = one("fn f(x: Int) -> Int { f(x + 1) + 1 }", "print(f(0))");
        assert!(shown.contains("is there endless recursion?"), "{shown}");
        assert!(!shown.contains("differ"), "{shown}");
        let shown = one("", "while true { print(\"still going\") }");
        assert!(shown.contains("printed more than 64 KiB"), "{shown}");
        assert!(!shown.contains("differ"), "{shown}");
    }

    #[test]
    fn a_limit_on_comparing_is_no_difference() {
        let code = "enum L { End, More(List<L>) }\nfn deep(n: Int) -> L { if n == 0 { .End } else { .More([deep(n - 1)]) } }";
        let shown = one(code, "assert(deep(150) == deep(150), \"not equal\")");
        assert!(shown.contains("nested too deeply to compare"), "{shown}");
        assert!(!shown.contains("differ"), "{shown}");
    }

    #[test]
    fn a_test_has_no_other_components() {
        let source = "use squire:clock/Clock\nlet start = Clock.now()\nfn since() -> U64 { Clock.now() - start }\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(since())\n    Ok(nil)\n}\ntest \"beside it\" { assert(run([]) is Ok(_), \"it runs\") }\ntest \"uses it\" { print(start) }\ntest \"needs none\" { assert_eq(1 + 1, 2) }\n";
        let source = source.replace("assert(run([]) is Ok(_), \"it runs\")", "run([])?");
        let refused = "a test cannot call Clock.now: it is another component's (fake Clock { ... } can stand in for it)";
        assert_eq!(
            run(Source::from(source.as_str())),
            [
                format!("FAIL  :8: beside it\n      {refused}\n      in since, :3\n      in run, :5"),
                format!(
                    "FAIL  :9: uses it\n      start has no value yet (its definition has not run)\n      the let that sets it could not run: {refused}"
                ),
                "ok    : needs none".into(),
            ]
        );
    }

    /// A drop that runs as a test ends reads a global that never got a value.
    #[test]
    fn what_stays_unset_is_so_as_a_test_ends() {
        let source = "use squire:clock/Clock\nresource Bus { at: U64 }\nresource Card { n: Int }\nlet card = Card { n: 1 }\nlet bus = Bus { at: Clock.now() }\nfn Card.drop(self) { print(bus.at) }\nfn run(_args: List<Str>) -> Result<Nil, Str> { Ok(nil) }\ntest \"ends\" { assert_eq(card.n, 1) }\n";
        let shown = run(Source::from(source)).join("\n");
        assert!(shown.contains("bus has no value yet"), "{shown}");
        assert!(!shown.contains("differ"), "{shown}");
    }

    /// A file that uses the clock and egress, with `rest`: its fakes and
    /// tests.
    fn with_egress(rest: &str) -> Source {
        let code = "use squire:clock/Clock\nuse squire:net/Egress\nlet start = Clock.now()\nfn ask(host: Str) -> Result<Bytes, Str> {\n    let c = await Egress.connect(host, u16(443))?\n    await c.write(bytes(host))?\n    Ok(match await c.read()? { Some(b) => b, None => bytes(0) })\n}\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print((await ask(\"a\")?).len())\n    print(start)\n    Ok(nil)\n}\n";
        Source::from(format!("{code}{rest}").as_str())
    }

    const EGRESS: &str = "fake Egress {\n    var log: List<Str> = []\n    resource Connection { host: Str, var left: Int }\n    fn connect(host: Str, _port: U16) -> Result<Connection, Str> {\n        if host == \"\" { return Err(\"no host\") }\n        Ok(Connection { host: host, left: 1 })\n    }\n    fn Connection.write(self, data: Bytes) -> Result<Nil, Str> {\n        Egress.note(\"{self.host} got {data.len()}\")\n        Ok(nil)\n    }\n    fn Connection.read(self) -> Result<Option<Bytes>, Str> {\n        self.left -= 1\n        Ok(if self.left < 0 { None } else { Some(bytes(3)) })\n    }\n    fn Connection.drop(self) { Egress.note(\"{self.host} dropped\") }\n    fn note(what: Str) { log.push(what) }\n}\n";

    /// Fakes stand in for interfaces, start anew for each test, and are set
    /// before the file's lets; what one lacks fails the test.
    #[test]
    fn fakes_stand_in_for_interfaces() {
        let clock = "fake Clock {\n    var time = u64(7)\n    fn now() -> U64 { time += u64(1); time }\n}\n";
        let tests = "test \"asks\" {\n    assert_eq(await ask(\"ab\")?, bytes(3))\n    assert_eq(log, [\"ab got 2\", \"ab dropped\"])\n    assert_eq(start, u64(8))\n}\ntest \"anew\" {\n    assert_eq(await ask(\"\"), Err(\"no host\"))\n    assert_eq(log.len(), 0)\n    assert_eq(Clock.now(), u64(9))\n}\ntest \"lacks\" {\n    let c = await Egress.connect(\"a\", u16(1))?\n    print(c.is_quiet())\n}\n";
        for source in [
            format!("{clock}{EGRESS}{tests}"),
            format!("{tests}{EGRESS}{clock}"),
        ] {
            let shown = run(with_egress(&source));
            assert_eq!(shown[..2], ["ok    : asks", "ok    : anew"]);
            assert!(
                shown[2].contains("a test cannot call Egress.Connection.is_quiet: its fake does not have it"),
                "{shown:?}"
            );
            assert!(!shown[2].contains("differ"), "{shown:?}");
        }
    }

    /// Two interfaces and the file itself each have types of one name, in compiled code
    /// and in the interpreter.
    #[test]
    fn interfaces_can_have_types_of_one_name() {
        let dir = std::env::temp_dir().join(format!("squire-types-of-one-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wit = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit/console.wit");
        std::fs::copy(wit, dir.join("console.wit")).unwrap();
        std::fs::write(
            dir.join("a.wit"),
            "package test:a@0.1.0;\ninterface display { record size { w: u32 } resource pen { width: func() -> size; } get: func() -> size; make: func() -> pen; }\ninterface canvas { enum size { small, big } resource pen { name: func() -> string; } get: func() -> size; make: func() -> pen; }\n",
        )
        .unwrap();
        let source = r#"use test:a/{Canvas, Display}
record Size { deep: Int }
fn Size.shown(self) -> Str { "{self.deep} deep" }
fn wide(of: Display.Size, kind: Canvas.Size) -> U32 { if kind == Canvas.Size.Big { of.w * 2 } else { of.w } }
fn all() -> Str {
    let pens: (Display.Pen, Canvas.Pen) = (Display.make(), Canvas.make())
    "{wide(Display.get(), Canvas.get())} {Display.Size { w: 1 }} {Size { deep: 3 }.shown()} {pens.0.width().w} {pens.1.name()}"
}
fn run(_args: List<Str>) -> Result<Nil, Str> {
    print(all())
    Ok(nil)
}
fake Display {
    resource Pen { size: Size }
    fn Pen.width(self) -> Size { self.size }
    fn get() -> Size { Size { w: 20 } }
    fn make() -> Pen { Pen { size: Size { w: 7 } } }
}
fake Canvas {
    resource Pen { name: Str }
    fn Pen.name(self) -> Str { self.name }
    fn get() -> Size { .Big }
    fn make() -> Pen { Pen { name: "quill" } }
}
test "all" { assert_eq(all(), "40 Size {{ w: 1 }} 3 deep 7 quill") }
"#;
        let shown = run_in(Source::from(source), dir.clone());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(shown, ["ok    : all"]);
    }

    /// A fake's vars can use the file's consts, wherever they are, and its own.
    #[test]
    fn fakes_use_consts() {
        let fakes = "fn twice(n: U64) -> U64 { n * 2 }\nfake Clock {\n    var time = twice(FIRST) + STEP\n    var names = list(NAMES)\n    const STEP = u64(5)\n    fn now() -> U64 { time += STEP; time }\n}\nconst FIRST = u64(100)\nconst NAMES = [\"a\"]\n";
        let test = "test \"t\" {\n    names.push(\"b\")\n    assert_eq((start, NAMES.len(), names.len()), (FIRST * 2 + STEP * 2, 1, 2))\n}\ntest \"anew\" { assert_eq(names, NAMES) }\n";
        for source in [format!("{EGRESS}{fakes}{test}"), format!("{test}{fakes}{EGRESS}")] {
            assert_eq!(run(with_egress(&source)), ["ok    : t", "ok    : anew"]);
        }
    }

    /// A fake's log has every call of it, in order: also of the functions it leaves out, and of
    /// its resources, by their numbers.
    #[test]
    fn a_fake_records_its_calls() {
        let wit = std::env::temp_dir().join(format!("squire-fake-calls-{}", std::process::id()));
        std::fs::create_dir_all(&wit).unwrap();
        let net = "package test:net@0.1.0;\ninterface net {\n  record head { name: string, tags: list<string> }\n  resource tcp-conn { constructor(host: string); write: async func(data: list<u8>, head: head) -> result<_, string>; beside: func(other: borrow<tcp-conn>) -> bool; mark: func(); }\n  connect: async func(host: string, port: u16) -> result<tcp-conn, string>;\n  hosts: func() -> list<string>;\n  note: func(what: option<list<string>>, sizes: list<u32>);\n  wait: async func(ns: u64);\n  give: func(conn: tcp-conn, conns: list<tcp-conn>) -> result<_, string>;\n  pick: func(self-made: bool, tcp-conn: u8) -> u8;\n  resource %record { stop: func(bytes: list<u8>, %list: list<u32>); }\n  record-stop: func();\n  open: func() -> %record;\n}\n";
        std::fs::write(wit.join("net.wit"), net).unwrap();
        let console = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit/console.wit");
        std::fs::copy(console, wit.join("console.wit")).unwrap();
        let source = r#"use test:net/Net
fn go() -> Result<Nil, Str> {
    let a = await Net.connect("a", port: 1)?
    let b = await Net.connect("b", port: 2)?
    var data = bytes("hi")
    await b.write(data, Net.Head { name: "n", tags: ["t"] })?
    data.push(33)
    await a.write(data, Net.Head { name: "m", tags: [] })?
    if a.beside(b) { b.mark() }
    var sizes = [u32(1)]
    Net.note(Some(Net.hosts()), sizes)
    sizes.push(2)
    await Net.wait(5)
    let _ = Net.pick(self_made: true, tcp_conn: 3)
    let open = Net.open()
    open.stop(bytes("end"), list: [7])
    Net.record_stop()
    Net.give(a, [b, Net.TcpConn("c")])
}
fn run(_args: List<Str>) -> Result<Nil, Str> { await go() }
fake Net {
    resource TcpConn { host: Str }
    fn TcpConn.new(host) { TcpConn { host } }
    fn TcpConn.beside(self, other) { self.host != other.host }
    fn connect(host) { if host == "" { Err("no host") } else { Ok(TcpConn { host }) } }
    fn hosts() { ["a", "b"] }
    fn pick(_: Bool, tcp_conn: U8) -> U8 { tcp_conn }
    resource Record {}
    fn open() { Net.Record {} }
}
test "calls" {
    await go()?
    let head = Net.Head { name: "n", tags: ["t"] }
    assert_eq(Net.calls, [
        .Connect { host: "a", port: 1 },
        .Connect { host: "b", port: 2 },
        .TcpConnWrite { tcp_conn: 2, data: bytes("hi"), head },
        .TcpConnWrite { tcp_conn: 1, data: bytes("hi!"), head: Net.Head { name: "m", tags: [] } },
        .TcpConnBeside { tcp_conn: 1, other: 2 },
        .TcpConnMark { tcp_conn: 2 },
        .Hosts,
        .Note { what: Some(["a", "b"]), sizes: [1] },
        .Wait { ns: 5 },
        .Pick { self_made: true, tcp_conn: 3 },
        .Open,
        .RecordStop { record_: 1, bytes: bytes("end"), list: [7] },
        .RecordStop_,
        .TcpConnNew { host: "c" },
        .Give { conn: 1 },
    ])
    Net.calls = []
    Net.note(None, [])
    let log: List<Net.Call> = list(Net.calls)
    assert_eq(log.len(), 1)
    assert(Net.calls[0] is .Note { what: None, .. }, "it is the only one")
}
test "anew" {
    assert_eq(Net.calls.len(), 0)
    assert_eq(await Net.connect("", port: 1).map(fn(_) { nil }), Err("no host"))
    let c = Net.TcpConn("c")
    c.mark()
    assert_eq(Net.calls, [.Connect { host: "", port: 1 }, .TcpConnNew { host: "c" }, .TcpConnMark { tcp_conn: 1 }])
}
"#;
        let shown = run_in(Source::from(source), wit.clone());
        std::fs::remove_dir_all(&wit).unwrap();
        assert_eq!(shown, ["ok    : calls", "ok    : anew"]);
    }

    /// What is wrong with a fake, each at its place.
    #[test]
    fn a_fake_is_held_to_its_interface() {
        let wit = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit");
        let errors = |rest: &str| -> Vec<String> {
            let found = lang::wit::diagnostics(&with_egress(rest), &wit).unwrap();
            found
                .iter()
                .map(|d| format!("{}:{}[{}]: {}", i64::from(d.line) - 13, d.col, d.code, d.message))
                .collect()
        };
        assert_eq!(errors(EGRESS), Vec::<String>::new());
        for (fake, want) in [
            (
                "fake Clock {\n    let step: U64 = 500\n    fn now() -> U64 { step }\n}",
                "2:5[use-const]: step is data fixed before the program runs, so it is a const: const step = ...",
            ),
            (
                "fake Clock {\n    const STEP: U64 = 500\n    fn now() -> U64 { STEP }\n}\nfn f() { print(STEP) }",
                "5:16[undefined]: STEP is not defined",
            ),
            (
                "fake Clock {\n    fn now() -> Int { 1 }\n}",
                "2:5[fake]: the interface has Clock.now : fn() -> U64, not fn() -> Int",
            ),
            (
                "fake Clock {\n    fn now() -> U64 { await yield_now(); u64(1) }\n}",
                "2:5[fake]: Clock.now suspends, but the interface has it as a func, not an async func: only an async func can wait",
            ),
            (
                "fake Rng { }",
                "1:1[fake]: a fake stands in for an interface the file uses, and it uses no Rng",
            ),
            (
                "fake Egress {\n    fn Connection.close(self) -> Result<Nil, Str> { Ok(nil) }\n}",
                "2:5[fake]: the fake has Connection.close, so it also needs the resource Connection it hands out: resource Connection { ... }, with the fields it wants",
            ),
            (
                "fake Egress {\n    class Connection { }\n}",
                "2:5[fake]: Connection is a resource of the interface: write resource Connection { ... }",
            ),
            (
                "fake Clock { }\nfake Clock { }",
                "2:1[syntax]: the file has two fakes of Clock: one is on line 14",
            ),
            (
                "fake Clock {\n    print(1)\n}",
                "2:5[syntax]: a fake holds what stands in for the interface: functions, types, and the consts, lets and vars they use",
            ),
            (
                "fn f() { fake Clock { } }",
                "1:10[syntax]: fakes are defined at the top level, not inside a block",
            ),
            // The program has nothing of a fake's.
            (
                "fake Clock {\n    fn set(_to: Int) { }\n}\nfn f() { Clock.set(1) }",
                "4:16[test-only]: Clock.set is a fake's, so only tests can call it",
            ),
            (
                "fake Clock {\n    var time = 1\n}\nfn f() { print(time) }",
                "4:16[undefined]: time is not defined",
            ),
            (
                "fn f() { print(Clock.calls.len()) }",
                "1:22[fake]: Clock.calls is the log of a fake, which only tests have",
            ),
            (
                "fake Clock { fn now() { 1 } }\nfn f() { print(Clock.calls.len()) }",
                "2:22[fake]: Clock.calls is the log of a fake, which only tests have",
            ),
            (
                "fake Egress {\n    resource Connection {}\n    fn Connection.close(self, _: U64) -> Result<Nil, Str> { Ok(nil) }\n}\ntest \"t\" { assert_eq(Egress.calls.len(), 0) }",
                "3:5[fake]: the interface has Egress.Connection.close : ",
            ),
            (
                "fake Clock { fn now() { \"a\" } }",
                "1:25[type-mismatch]: Clock.now should return U64, but its last line is Str",
            ),
        ] {
            let found = errors(fake);
            assert!(found[0].starts_with(want), "{fake}: {found:#?}");
        }
        // Where its log is read too, the error is at the fake.
        let found = errors(
            "fake Egress {\n    resource Connection {}\n    fn Connection.write(self, data: Str) -> Result<Nil, Str> { Err(data) }\n}\ntest \"t\" { assert_eq(Egress.calls.len(), 0) }",
        );
        let want = "3:5[type-mismatch]: argument 1 of Egress.Connection.write should be Bytes, not Str";
        assert!(found.iter().any(|f| f == want), "{found:#?}");
        // A program uses no interface.
        let found = lang::diag::check_program("fake Clock { }\n");
        assert!(
            found[0].message.starts_with("a fake stands in for an interface"),
            "{found:?}"
        );
    }

    /// Calls of a fake go by the interface's names and defaults.
    #[test]
    fn a_fake_takes_the_interface_s_arguments() {
        let wit = std::env::temp_dir().join(format!("squire-fake-arguments-{}", std::process::id()));
        std::fs::create_dir_all(&wit).unwrap();
        let far = "package test:far@0.1.0;\ninterface far {\n  /// @default times = 2\n  copy: func(%from: string, to: string, times: u32) -> string;\n  /// @symmetric a, b\n  mix: func(a: u32, b: u32) -> u32;\n}\n";
        std::fs::write(wit.join("far.wit"), far).unwrap();
        let console = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit/console.wit");
        std::fs::copy(console, wit.join("console.wit")).unwrap();
        let source = |copy: &str| {
            let code = format!(
                "use test:far/Far\nfn run(_args: List<Str>) -> Result<Nil, Str> {{\n    print(Far.copy(from: \"a\", to: \"b\"), Far.mix(u32(1), u32(2)))\n    Ok(nil)\n}}\nfake Far {{\n    fn copy({copy}) -> Str {{ \"{{from}} x{{times}}\" }}\n    fn mix(x: U32, y: U32) -> U32 {{ x + y }}\n}}\ntest \"t\" {{\n    run([])?\n    assert_eq(Far.copy(from: \"a\", to: \"b\"), \"a x2\")\n    assert_eq(Far.copy(from: \"c\", to: \"d\", times: 3), \"c x3\")\n}}\n"
            );
            Source::from(code.as_str())
        };
        let shown = run_in(source("from: Str, _to: Str, times: U32"), wit.clone());
        for (copy, want) in [
            (
                "to: Str, from: Str, times: U32",
                "the interface has Far.copy with from where its fake has to",
            ),
            (
                "from: Str, _to: Str, times: U32 = 2",
                "leave out what it says of times",
            ),
        ] {
            let found = lang::wit::diagnostics(&source(copy), &wit).unwrap();
            assert!(found[0].message.contains(want), "{found:?}");
        }
        std::fs::remove_dir_all(&wit).unwrap();
        assert!(shown[0].starts_with("ok"), "{shown:?}");
    }

    /// A fake in a package's module serves the tests of every file, and its
    /// state is the module's own. A fake of an async function suspends.
    #[test]
    fn a_package_s_fakes_serve_all_its_files() {
        let dir = std::env::temp_dir().join(format!("squire-fake-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        write(
            "wit/console.wit",
            &std::fs::read_to_string(repo.join("wit/console.wit")).unwrap(),
        );
        write(
            "wit/box.wit",
            "package test:box@0.1.0;\ninterface boxes {\n  enum size { small, big }\n  record found { item: thing, size: size }\n  resource thing { constructor(name: string); name: func() -> string; }\n  find: async func(name: string) -> found;\n  keep: func(item: thing);\n}\n",
        );
        write("p/package.sqd", "package: \"test:p@0.1.0\"\n");
        write(
            "p/main.sq",
            "use test:box/Boxes\nuse @/shelf/look\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(await look(\"a\"))\n    Boxes.keep(Boxes.Thing(\"b\"))\n    Ok(nil)\n}\ntest \"root\" {\n    run_it()?\n    assert_eq(await at_once([fn() { await look(\"x\") }, fn() { await look(\"y\") }]), [\"x big\", \"y big\"])\n}\nfn run_it() -> Result<Nil, Str> {\n    Boxes.keep(Boxes.Thing(\"b\"))\n    Ok(nil)\n}\n",
        );
        write(
            "p/shelf.sq",
            "use test:box/Boxes\nconst count = 5\npub fn look(name: Str) -> Str {\n    let found = await Boxes.find(name)\n    let size = match found.size { .Small => \"small\", .Big => \"big\" }\n    print(count)\n    \"{found.item.name()} {size}\"\n}\nfake Boxes {\n    var kept: List<Str> = []\n    record Note { text: Str }\n    var notes: List<Note> = []\n    resource Thing { name: Str }\n    fn Thing.new(name: Str) -> Thing { Thing { name: name } }\n    fn Thing.name(self) -> Str { self.name }\n    fn find(name: Str) -> Found {\n        notes.push(Note { text: name })\n        Found { item: Thing(name), size: .Big }\n    }\n    fn keep(own item: Thing) { kept.push(item.name) }\n}\ntest \"module\" {\n    assert_eq(await look(\"a\"), \"a big\")\n    Boxes.keep(Boxes.Thing(\"c\"))\n    assert_eq(kept, [\"c\"])\n    assert_eq(notes, [Note { text: \"a\" }])\n}\n",
        );
        let shown = Source::load(&dir.join("p")).map(|source| run_in(source, dir.join("wit")));
        let twice = {
            let shelf = std::fs::read_to_string(dir.join("p/shelf.sq")).unwrap();
            let main = std::fs::read_to_string(dir.join("p/main.sq")).unwrap();
            write("p/shelf.sq", &shelf);
            write("p/main.sq", &format!("{main}fake Boxes {{ }}\n"));
            let source = Source::load(&dir.join("p")).unwrap();
            lang::wit::diagnostics(&source, &dir.join("wit")).unwrap()
        };
        std::fs::remove_dir_all(&dir).unwrap();
        let shown = shown.unwrap();
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(shown.iter().all(|s| s.starts_with("ok ")), "{shown:?}");
        assert_eq!(twice[0].code, "fake", "{twice:?}");
        assert!(
            twice[0].message.starts_with("the package has two fakes of Boxes"),
            "{twice:?}"
        );
    }

    /// Files of tests share what sets a fake up, as they can call its own
    /// functions, and none of it is in what the package builds to.
    #[test]
    fn files_of_tests_share_what_sets_them_up() {
        let dir = std::env::temp_dir().join(format!("squire-files-of-tests-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let wit = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit");
        write("p/package.sqd", "package: \"test:p@0.1.0\"\n");
        write(
            "p/main.sq",
            "use squire:clock/Clock\nuse @/hours/is_late\nprovide Hours {\n    fn late() -> Bool { is_late(Clock.now()) }\n}\n",
        );
        write(
            "p/hours.sq",
            "use squire:clock/Clock\npub fn is_late(at: U64) -> Bool { is_evening(at) && at <= Clock.now() }\nfn is_evening(at: U64) -> Bool { at > u64(18) }\n",
        );
        // The same on its own.
        write(
            "alone.sq",
            "use squire:clock/Clock\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(Clock.now())\n    Ok(nil)\n}\n",
        );
        let load = |path: &str| Source::load(&dir.join(path)).unwrap();
        let built = |path: &str| lang::wit::component(load(path), &wit).unwrap();
        let without = (built("p"), built("alone.sq"));
        write(
            "p/setup_test.sq",
            "use squire:clock/Clock\nfake Clock {\n    var time = u64(0)\n    fn now() -> U64 { time }\n    fn set(to: Int) { time = u64(to) }\n}\npub fn evening() { Clock.set(20) }\n",
        );
        write(
            "p/main_test.sq",
            "use @/setup_test/evening\ntest \"root\" {\n    assert(!Hours.late(), \"early\")\n    evening()\n    assert(Hours.late(), \"late\")\n}\n",
        );
        write(
            "p/hours_test.sq",
            "use @/setup_test/evening\ntest \"module\" {\n    evening()\n    assert(is_late(night) && is_evening(night), \"late\")\n}\nlet night = hour(20)\nfn hour(n: Int) -> U64 { u64(n) }\n",
        );
        write(
            "alone_test.sq",
            "fake Clock {\n    var time = u64(0)\n    fn now() -> U64 { time }\n    fn set(to: Int) { time = u64(to) }\n}\nfn at(time: Int) { Clock.set(time) }\ntest \"alone\" {\n    at(5)\n    run([])?\n    assert_eq(Clock.now(), u64(5))\n}\n",
        );
        let mut shown = Vec::new();
        let mut checked = Vec::new();
        for path in ["p", "alone.sq"] {
            shown.extend(run_in(load(path), wit.clone()));
            checked.extend(lang::wit::diagnostics(&load(path), &wit).unwrap());
        }
        let with = (built("p"), built("alone.sq"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert!(shown.iter().all(|s| s.starts_with("ok ")), "{shown:?}");
        assert_eq!(checked, []);
        assert!(with == without, "the tests are in what it builds to");
    }

    /// A file can name an optional interface only to say that its functions
    /// require it, and a fake's functions can call each other.
    #[test]
    fn a_file_can_only_require_an_interface() {
        let dir = std::env::temp_dir().join(format!("squire-requires-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        write(
            "wit/console.wit",
            &std::fs::read_to_string(repo.join("wit/console.wit")).unwrap(),
        );
        write(
            "wit/link.wit",
            &std::fs::read_to_string(repo.join("wit/link.wit")).unwrap(),
        );
        write(
            "wit/dice.wit",
            "package test:dice@0.1.0;\ninterface dice { roll: func() -> u32; }\ninterface coin { flip: func() -> u32; }\n",
        );
        write("p/package.sqd", "package: \"test:p@0.1.0\"\n");
        write(
            "p/main.sq",
            "use optional test:dice/{Dice, Coin}\nuse @/twice/twice\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    if available Coin && available Dice { print(twice()) }\n    Ok(nil)\n}\n",
        );
        write(
            "p/once.sq",
            "use optional test:dice/{Dice, Coin}\npub fn once() -> U32 requires available Dice && available Coin { Dice.roll() + Coin.flip() }\n",
        );
        let twice = "use optional test:dice/{Dice, Coin}\nuse @/once/once\npub fn twice() -> U32\n    requires available Coin &&\n        available Dice { once() + once() }\n";
        let fakes = "fake Coin { fn flip() -> U32 { u32(0) } }\nfake Dice {\n    fn roll() -> U32 { u32(3) }\n    fn both() -> U32 { Dice.roll() + Dice.roll() }\n}\ntest \"t\" { assert_eq(twice(), Dice.both()) }\n";
        write("p/twice.sq", &format!("{twice}{fakes}"));
        let shown = Source::load(&dir.join("p")).map(|source| run_in(source, dir.join("wit")));
        std::fs::remove_dir_all(&dir).unwrap();
        let twice = dir.join("p/twice.sq");
        assert_eq!(shown.unwrap(), [format!("ok    {}: t", twice.display())]);
    }

    /// A package whose fake and tests alone use an item of a module, which
    /// has a private type with a faked one's name; and a fake that replaces a
    /// record. An async function's fake can end in a `return`.
    #[test]
    fn fakes_leave_the_rest_of_a_package_alone() {
        let dir = std::env::temp_dir().join(format!("squire-fake-names-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        write(
            "wit/console.wit",
            &std::fs::read_to_string(repo.join("wit/console.wit")).unwrap(),
        );
        write(
            "wit/box.wit",
            "package test:box@0.1.0;\ninterface boxes {\n  record found { size: u32 }\n  resource thing { name: func() -> string; }\n  find: func() -> found;\n  count: async func() -> u32;\n  make: func() -> thing;\n}\n",
        );
        write("p/package.sqd", "package: \"test:p@0.1.0\"\n");
        write(
            "p/util.sq",
            "pub fn seven() -> Int { 7 }\npub class Thing { var n: Int }\npub fn Thing.up(self) { self.n += 1 }\npub fn Thing.new() -> Thing { Thing { n: 1 } }\n",
        );
        let main = "use test:box/Boxes\nuse @/util/{seven, Thing as Mine}\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    let mine = Mine()\n    mine.up()\n    print(mine.n + int(await Boxes.count()))\n    print(Boxes.make().name())\n    print(Boxes.find().size)\n    Ok(nil)\n}\ntest \"t\" { assert_eq(await Boxes.count(), u32(seven())); assert_eq(Boxes.make().name(), \"a\"); await run([])? }\n";
        write(
            "p/main.sq",
            &format!(
                "{main}fake Boxes {{\n    resource Thing {{ s: Str }}\n    fn Thing.name(self) -> Str {{ self.s }}\n    fn make() -> Thing {{ Thing {{ s: \"a\" }} }}\n    fn find() -> Found {{ Found {{ size: u32(1) }} }}\n    fn count() -> U32 {{ return u32(seven()) }}\n}}\n"
            ),
        );
        let shown = Source::load(&dir.join("p")).map(|source| run_in(source, dir.join("wit")));
        write(
            "p/main.sq",
            &format!(
                "{main}fake Boxes {{\n    resource Found {{ size: Str }}\n    fn find() -> Found {{ Found {{ size: \"big\" }} }}\n}}\n"
            ),
        );
        let replaced = lang::wit::diagnostics(&Source::load(&dir.join("p")).unwrap(), &dir.join("wit"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            shown.unwrap(),
            [format!("ok    {}: t", dir.join("p/main.sq").display())]
        );
        let replaced = replaced.unwrap();
        assert!(
            replaced[0].message.starts_with("the interface defines Found"),
            "{replaced:?}"
        );
    }

    /// What a fake holds can be made with a library, whose own lets are set
    /// before it, and the program's after it.
    #[test]
    fn a_fake_can_use_a_library() {
        let dir = std::env::temp_dir().join(format!("squire-fake-library-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("dice/package.sqd", "package: \"test:dice@0.1.0\"\n");
        write(
            "dice/lib.sq",
            "const sides = 6\npub fn highest() -> Int { sides }\n",
        );
        write(
            "p/package.sqd",
            "package: \"test:p@0.1.0\"\nlibrary dice { path: \"../dice\" }\n",
        );
        write(
            "p/main.sq",
            "use squire:clock/Clock\nuse dice/highest\nlet start = Clock.now()\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(start)\n    Ok(nil)\n}\nfake Clock {\n    let time = highest()\n    fn now() -> U64 { u64(time) }\n}\ntest \"t\" { assert_eq(start, 6) }\n",
        );
        let shown = Source::load(&dir.join("p")).map(run);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            shown.unwrap(),
            [format!("ok    {}: t", dir.join("p/main.sq").display())]
        );
    }

    /// A `let` that needs one that is unset for want of an import is
    /// unset too, and fails no test beside it; one that fails for another
    /// reason does.
    #[test]
    fn lets_that_need_an_import_stay_unset() {
        let file = |lets: &str| {
            let source = format!(
                "use squire:clock/Clock\nlet start = Clock.now()\nfn after(n: Int) -> U64 {{ start + u64(n) }}\n{lets}\nfn run(_args: List<Str>) -> Result<Nil, Str> {{\n    print(later)\n    Ok(nil)\n}}\ntest \"uses it\" {{ print(later) }}\ntest \"needs none\" {{ assert_eq(1 + 1, 2) }}\n"
            );
            run(Source::from(source.as_str()))
        };
        let refused = "a test cannot call Clock.now: it is another component's (fake Clock { ... } can stand in for it)";
        for lets in [
            "let (later, last) = (after(1), 2)\nlet _both = u64(last) + later",
            "let first = after(1)\nlet later = first + 1",
        ] {
            let shown = file(lets);
            assert!(shown[0].contains("later has no value yet"), "{shown:?}");
            assert!(
                shown[0].contains(&format!("the let that sets it could not run: {refused}")),
                "{shown:?}"
            );
            assert!(!shown[0].contains("differ"), "{shown:?}");
            assert_eq!(shown[1], "ok    : needs none");
        }
        let shown = file("const xs = [1]\nlet later = xs[3]");
        for shown in shown {
            assert!(shown.contains("index 3 is out of range"), "{shown}");
            assert!(!shown.contains("differ"), "{shown}");
        }
    }

    /// What the tests of `source` leave out, once they passed.
    fn untested(source: &str) -> Vec<(u32, &'static str, String)> {
        let source = Source::from(source);
        let wit = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit");
        on_large_stack(move || {
            let suite = suite(&source, &wit).unwrap();
            for i in 0..suite.tests().count() {
                assert_eq!(suite.interpret(i).failure, None);
            }
            let found = suite.untested().into_iter();
            found.map(|d| (d.line, d.code, d.message)).collect()
        })
    }

    #[test]
    fn complex_code_needs_tests() {
        let code = "fn sort_of(n: Int, big: Bool) -> Str {\n    if n < 0 { return \"less\" }\n    if n == 0 || n == 1 { return \"few\" }\n    if big && n > 9 { \"many\" } else { \"some\" }\n}\n";
        let (complexity, ways) = (6, 10);
        let found = untested(code);
        assert_eq!(found.len(), 1, "{found:?}");
        let (line, code_name, message) = &found[0];
        assert_eq!((*line, *code_name), (1, "risky-code"));
        assert!(
            message.starts_with("sort_of has a CRAP score of 42.0"),
            "{message}"
        );
        assert!(
            message.contains(&format!("its complexity is {complexity}")),
            "{message}"
        );
        assert!(message.contains(&format!("0 of the {ways} ways")), "{message}");
        assert!(
            message.ends_with("the || being true on its left on line 3 and 4 more"),
            "{message}"
        );
        // 36 * 0.6^3 + 6: under the limit.
        let test = "test \"t\" {\n    assert_eq(sort_of(-1, big: false), \"less\")\n    assert_eq(sort_of(0, big: false), \"few\")\n}\n";
        assert_eq!(untested(&format!("{code}{test}")), []);
        // The code of a test is no function.
        let test = "test \"t\" { for n in 0..3 { if n == 1 || n == 2 { print(n) } else { if n == 0 && n < 1 { print(0) } } } }\n";
        assert_eq!(untested(test), []);
    }

    /// The code of fakes, and what the compiler adds to pass streams on, is
    /// not the program's to test.
    #[test]
    fn only_the_program_s_own_code_counts() {
        let branches = "if n > 0 { return 1 }\n if n > 1 { return 2 }\n if n > 2 { return 3 }\n if n > 3 { return 4 }\n if n > 4 { return 5 }\n 6";
        let found = untested(&format!(
            "package test:box@0.1.0\nuse squire:clock/Clock\ntrait Shape {{ fn area(self, n: Int) -> Int }}\nprovide Box {{\n    fn all() -> Stream<Bytes, Str> {{\n        print(Clock.now())\n        yield bytes(1)\n    }}\n}}\nfake Clock {{\n    record R {{ a: Int }}\n    impl Shape for R {{ fn area(self, n: Int) -> Int {{ {branches} }} }}\n    fn now() -> U64 {{ u64(0) }}\n}}\ntest \"t\" {{ for await part? in Box.all() {{ assert_eq(part.len(), 1) }} }}\n"
        ));
        assert_eq!(found, []);
    }

    #[test]
    fn health_takes_tests_that_pass() {
        let source = Source::from("test \"good\" {}\ntest \"bad\" { assert(false, \"no\") }\n");
        let risks = risks(&source, Path::new("wit")).unwrap();
        assert_eq!(risks.err().as_deref(), Some("bad"));
    }

    #[test]
    fn exports_need_tests() {
        let package = |tests: &str| {
            untested(&format!(
                "package test:box@0.1.0\nuse squire:clock/Clock\nprovide Box {{\n    fn one() -> Int {{ 1 }}\n    resource Thing {{ n: Int }}\n    fn Thing.new() -> Thing {{ Thing {{ n: helper() }} }}\n    fn Thing.drop(self) {{ print(self.n) }}\n    fn Thing.get(self) -> Int {{ self.n + int(Clock.now()) }}\n}}\nfn helper() -> Int {{ 2 }}\nfake Clock {{ fn now() -> U64 {{ u64(0) }} }}\n{tests}"
            ))
        };
        let names = |found: Vec<(u32, &'static str, String)>| -> Vec<(u32, String)> {
            assert!(found.iter().all(|f| f.1 == "untested-export"), "{found:?}");
            let name = |m: String| m.split([' ', ',']).nth(3).unwrap().to_string();
            found.into_iter().map(|(line, _, m)| (line, name(m))).collect()
        };
        let all =
            [(4, "Box.one"), (6, "Box.Thing.new"), (8, "Box.Thing.get")].map(|(l, n)| (l, n.to_string()));
        assert_eq!(names(package("")), all);
        let one = "fn through() -> Int { Box.one() }\ntest \"one\" { assert_eq(through(), 1) }\n";
        assert_eq!(names(package(one)), all[1..]);
        let rest = "test \"thing\" { assert_eq(Box.Thing().get(), 2) }\n";
        assert_eq!(names(package(&format!("{one}{rest}"))), []);
        // No test that calls this one could pass.
        let ends = |body: &str| {
            untested(&format!(
                "package test:box@0.1.0\nprovide Box {{\n    fn end(why: Str) {{ {body} }}\n}}\n"
            ))
        };
        assert_eq!(names(ends("assert(false, why)")), []);
        for body in ["assert(why == \"\", why)", "print(why)\n assert(false, why)"] {
            assert_eq!(names(ends(body)), [(3, "Box.end".to_string())], "{body}");
        }
        // A world's own.
        let app = "world squire:console/app\nfn run(_args: List<Str>) -> Result<Nil, Str> { Ok(nil) }\n";
        assert_eq!(names(untested(app)), [(2, "run".to_string())]);
        assert_eq!(
            names(untested(&format!("{app}test \"it runs\" {{ run([])? }}\n"))),
            []
        );
    }

    #[test]
    fn a_let_that_fails_fails_the_test() {
        let shown = one("let first = [1][4]", "print(first)");
        assert!(
            shown.starts_with("FAIL  :1: t\n      index 4 is out of range"),
            "{shown}"
        );
    }

    /// A package's tests are its modules' and its root's, not its
    /// libraries', which are run with the library.
    #[test]
    fn a_package_s_tests_are_its_modules() {
        let dir = std::env::temp_dir().join(format!("squire-test-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("geometry/package.sqd", "package: \"test:geometry@0.1.0\"\n");
        write(
            "geometry/lib.sq",
            "pub record Point { x: Int, y: Int }\npub fn Point.norm(self) -> Int { self.x + self.y }\ntest \"library\" { assert_eq(Point { x: 1, y: 2 }.norm(), 3) }\n",
        );
        write(
            "p/package.sqd",
            "package: \"test:p@0.1.0\"\nlibrary geometry { path: \"../geometry\" }\n",
        );
        write(
            "p/main.sq",
            "use @/far/far\nuse geometry/Point\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(far(Point { x: 1, y: 2 }))\n    Ok(nil)\n}\ntest \"root\" { assert(far(Point { x: 9, y: 9 }), \"near\") }\n",
        );
        write(
            "p/far.sq",
            "use geometry/Point\nconst limit = 5\npub fn far(p: Point) -> Bool { p.norm() > limit }\ntest \"module\" {\n    assert_eq(limit, 5)\n    assert_eq(far(Point { x: 1, y: 2 }), true)\n}\n",
        );
        let shown = |package: &str| -> Vec<String> {
            run(Source::load(&dir.join(package)).unwrap())
                .iter()
                .map(|s| s.replace(&format!("{}/", dir.display()), ""))
                .collect()
        };
        let (package, library) = (shown("p"), shown("geometry"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(package.len(), 2, "{package:?}");
        assert!(package.contains(&"ok    p/main.sq: root".into()), "{package:?}");
        assert!(
            package.contains(&"FAIL  p/far.sq:6: module\n      assert: got [false], want [true]".into()),
            "{package:?}"
        );
        assert_eq!(library, ["ok    geometry/lib.sq: library"]);
    }

    /// What the globals and the test hold ends with it, both ways.
    #[test]
    fn resources_end_with_the_test() {
        let code = "resource R { name: Str }\nfn R.drop(self) { print(\"drop {self.name}\") }\nlet global = R { name: \"global\" }";
        let shown = one(
            code,
            "let _r = R { name: \"local\" }\nprint(global.name)\nassert(false, \"no\")",
        );
        assert!(!shown.contains("differ"), "{shown}");
        let shown = one(code, "let _r = R { name: \"local\" }\nprint(global.name)");
        assert_eq!(shown, "ok    : t");
        // `?` leaves the test as `return` does: what it holds is dropped.
        let code = format!("{code}\nfn bad() -> Result<Int, Str> {{ Err(\"bad\") }}");
        for body in [
            "let _r = R { name: \"local\" }\nlet _ = bad()?",
            "for i in 0..3 {\n    let _r = R { name: \"{i}\" }\n    print(bad()?)\n}",
        ] {
            let shown = one(&code, body);
            assert!(shown.contains("bad\n") && shown.contains("drop "), "{shown}");
            assert!(!shown.contains("differ"), "{shown}");
        }
    }

    #[test]
    fn a_difference_between_the_two_is_told() {
        let ran = |printed: &[&str], error: Option<&str>| Ran {
            printed: printed.iter().map(|s| s.to_string()).collect(),
            failure: error.map(|message| Failure {
                message: message.into(),
                line: 1,
                within: Vec::new(),
                note: None,
                limit: false,
            }),
        };
        let compiled = |printed: &[&str], error: Option<&str>| {
            (
                printed.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                error.map(String::from),
            )
        };
        assert_eq!(difference(&ran(&["a"], None), &compiled(&["a"], None)), None);
        assert_eq!(difference(&ran(&[], Some("e")), &compiled(&[], Some("e"))), None);
        let told = |a, b| difference(&a, &b).expect("they differ");
        assert!(
            told(ran(&[], None), compiled(&[], Some("trap")))
                .ends_with("it passed; compiled, it failed: trap")
        );
        assert!(told(ran(&["a"], None), compiled(&["b"], None)).ends_with("compiled, it printed: b"));
    }

    #[test]
    fn json_is_one_line_a_test() {
        let outcome = Outcome {
            name: "a \"b\"".into(),
            file: "x.sq".into(),
            line: 3,
            why: vec!["assert: no".into(), "in f, x.sq:1".into()],
            printed: vec!["hi".into()],
        };
        assert_eq!(
            outcome.json(),
            r#"{"file":"x.sq","line":3,"test":"a \"b\"","passed":false,"why":["assert: no","in f, x.sq:1"],"printed":["hi"]}"#
        );
    }

    #[test]
    fn folders_stand_for_the_programs_in_them() {
        let lang = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lang");
        let found = |path: &str| programs(&[lang.join(path).display().to_string()]).unwrap().len();
        assert_eq!(found("packages/text"), 1);
        assert_eq!(found("examples"), 2);
        assert!(found("packages") >= 4);
        assert!(programs(&["a/service.sqd".into()]).is_err());
    }

    /// What `provide` makes of an interface where a case has a resource's
    /// name, and another a record's.
    #[test]
    fn a_service_s_cases_can_share_names_with_its_types() {
        let dir = std::env::temp_dir().join(format!("squire-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::copy(repo.join("wit/console.wit"), dir.join("console.wit")).unwrap();
        std::fs::write(
            dir.join("shapes.wit"),
            "package test:shapes@0.1.0;\ninterface shapes {\n  resource thing { name: func() -> string; }\n  record box { n: u32 }\n  variant kind { thing(string), box(box) }\n  open: func(k: kind) -> thing;\n}\n",
        )
        .unwrap();
        let shown = run_in(
            Source::from(
                "package test:impl@0.1.0\nprovide test:shapes/Shapes {\n    resource Thing { n: Str }\n    fn Thing.name(self) -> Str { self.n }\n    fn open(k: Kind) -> Thing {\n        match k { .Thing(s) => Thing { n: s }, .Box(b) => Thing { n: \"{b.n}\" } }\n    }\n}\ntest \"both\" {\n    assert_eq(Shapes.open(.Thing(\"a\")).name(), \"a\")\n    assert_eq(Shapes.open(.Box(Shapes.Box { n: u32(2) })).name(), \"2\")\n}\n",
            ),
            dir.clone(),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(shown[0].starts_with("ok "), "{shown:?}");
    }
}
