//! `squire test --timing`: check that the time code takes does not show the
//! secrets in it (the language's `Secret`).
//!
//! The type keeps code from branching on a secret. This checks what the
//! compilers made of that code, down to the processor's instructions. The
//! tests run under Valgrind, which follows every bit that was never set
//! through what a program does, and reports a branch that depends on one, or
//! an address made of one. So `secret(x)` marks its result as never set, and
//! `reveal()` as set again ([`lang::compile::MARKS`]), and a report from in
//! between is a place whose time, or whose use of the caches, shows a secret.
//! This is how `ctgrind` checks C, and BoringSSL and others do too.
//!
//! Valgrind says nothing of instructions that take longer for some numbers.
//! Of those there is division, which the language does not have for secrets,
//! and on some old processors multiplication.
//!
//! What the tests do is what gets checked: a branch only they do not take is
//! not. The interpreter is no part of this, as it promises nothing.
//!
//! Valgrind is far too slow to run the compiler, so this process compiles the
//! tests to a file, for the processor's plain instruction set (Valgrind does
//! not know the newest instructions), and starts itself again under Valgrind
//! ([`run_tests`]) to run it.

use crate::test::{self, Printed};
use lang::testing::Suite;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use wasmtime::{Engine, Module, Store};

/// The hidden command that this program runs under Valgrind, with the file
/// of the compiled tests and which of them to run.
pub const COMMAND: &str = "run-under-valgrind";

/// What came of a test that makes a secret.
#[derive(Debug, PartialEq)]
pub struct Watched {
    /// Which of the suite's tests.
    pub test: usize,
    /// What is wrong, a line each.
    pub why: Vec<String>,
}

/// Run the tests `chosen` of `suite` under Valgrind. Those that make no
/// secret are left out of what it gives.
pub fn watch(suite: &Suite, chosen: &[usize]) -> Result<Vec<Watched>, String> {
    let this = std::env::current_exe().map_err(|e| format!("this program: {e}"))?;
    watch_module(&suite.compile_marked()?, chosen, &[this.into(), COMMAND.into()])
}

fn engine() -> Result<Engine, String> {
    let mut config = test::config();
    // Not this processor's newest instructions, which it would use if this
    // named no target.
    let target = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    config.target(&target).map_err(|e| format!("{e:?}"))?;
    Engine::new(&config).map_err(|e| format!("{e:?}"))
}

/// Run the tests `chosen` in the module `wasm`, with the command `runner`
/// under Valgrind.
fn watch_module(wasm: &[u8], chosen: &[usize], runner: &[OsString]) -> Result<Vec<Watched>, String> {
    let module = Module::new(&engine()?, wasm).map_err(|e| format!("compiling the tests: {e:?}"))?;
    let is_marked = module
        .imports()
        .any(|import| import.module() == lang::compile::MARKS);
    if chosen.is_empty() || !is_marked {
        return Ok(Vec::new());
    }
    let folder = Folder::new().map_err(|e| format!("a folder for the compiled tests: {e}"))?;
    let (code, log) = (folder.0.join("tests.cwasm"), folder.0.join("valgrind.log"));
    let compiled = module.serialize().map_err(|e| format!("{e:?}"))?;
    std::fs::write(&code, compiled).map_err(|e| format!("{}: {e}", code.display()))?;
    let mut log_file = OsString::from("--log-file=");
    log_file.push(&log);
    let run = Command::new("valgrind")
        .args(["--error-limit=no", "--num-callers=30"])
        .arg(log_file)
        .args(runner)
        .arg(&code)
        .args(chosen.iter().map(usize::to_string))
        .output()
        .map_err(|e| format!("--timing runs tests under Valgrind, on Linux (apt install valgrind): {e}"))?;
    let log = std::fs::read_to_string(&log).unwrap_or_default();
    if !run.status.success() {
        let errors = String::from_utf8_lossy(&run.stderr);
        return Err(format!(
            "under Valgrind, the tests ended with {}\n{errors}{log}",
            run.status
        ));
    }
    let said = String::from_utf8_lossy(&run.stdout);
    let text = said.lines().find_map(|line| line.strip_prefix("code at "));
    let text = text.and_then(|at| at.parse().ok()).unwrap_or(0);
    let shown = shown(&log, |address| {
        let at = address.checked_sub(text)?;
        let mut functions = module.functions();
        let found = functions.find(|f| (f.offset..f.offset + f.len).contains(&at))?;
        Some(
            found
                .name
                .as_deref()
                .unwrap_or("a function with no name")
                .to_string(),
        )
    });
    Ok(said.lines().filter_map(|line| read(line, &shown)).collect())
}

/// A folder of this process's own, gone with this.
struct Folder(PathBuf);

impl Folder {
    fn new() -> std::io::Result<Folder> {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "squire-timing-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path)?;
        Ok(Folder(path))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What Valgrind's `log` says shows a secret, a line for each function and
/// way. `name` gives the function of the compiled tests at an address, if
/// there is one.
fn shown(log: &str, name: impl Fn(usize) -> Option<String>) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    // Each line starts with `==PID== `, and each report ends at an empty one.
    let lines: Vec<&str> = (log.lines())
        .map(|line| line.split_once("== ").map_or("", |(_, text)| text.trim()))
        .collect();
    for report in lines.split(|line| line.is_empty()) {
        let Some(start) = report.iter().position(|line| line.starts_with("at 0x")) else {
            continue;
        };
        let does = match report[..start].last().copied().unwrap_or_default() {
            line if line.starts_with("Conditional jump") => "branches on a secret".to_string(),
            line if line.starts_with("Use of uninitialised") => "uses a secret as an address".to_string(),
            line => format!("does with a secret what Valgrind calls: {line}"),
        };
        let addresses = report[start..].iter().filter_map(|line| {
            let hex = line.split_once("0x")?.1.split(':').next()?;
            usize::from_str_radix(hex, 16).ok()
        });
        let place = match { addresses }.find_map(&name) {
            Some(function) => function,
            None => report[start].to_string(),
        };
        found.insert(format!("{place} {does}"));
    }
    found
}

/// What a line that [`run_tests`] printed says of a test, if anything.
fn read(line: &str, shown: &BTreeSet<String>) -> Option<Watched> {
    let mut words = line.strip_prefix("test ")?.splitn(4, ' ');
    let mut number = || words.next()?.parse::<usize>().ok();
    let (test, secrets, reports) = (number()?, number()?, number()?);
    let mut why: Vec<String> = words.next().map(String::from).into_iter().collect();
    if reports > 0 {
        why.push("the time it takes shows a secret:".into());
        why.extend(shown.iter().cloned());
    }
    (secrets > 0 || !why.is_empty()).then_some(Watched { test, why })
}

/// Under Valgrind: run the compiled tests `args` names, and print where
/// their code is (`code at ADDRESS`), and for each `test I SECRETS REPORTS
/// ERROR`: how many secrets it made, how much Valgrind reported in it, and
/// its error if it failed.
pub fn run_tests(args: &[String]) -> ExitCode {
    let run = || -> wasmtime::Result<()> {
        let engine = engine().map_err(wasmtime::Error::msg)?;
        let file = args.first().map_or("", String::as_str);
        // SAFETY: the process that started this one compiled it.
        let module = unsafe { Module::deserialize_file(&engine, file)? };
        println!("code at {}", module.text().as_ptr() as usize);
        for test in args.iter().skip(1) {
            let mut store = Store::new(&engine, Printed::default());
            let before = valgrind::reports();
            let result = test::call(&module, test.parse()?, &mut store);
            let reports = valgrind::reports() - before;
            let error = result.unwrap_or_else(|trap| Some(format!("trap: {trap:?}")));
            let error = error
                .map(|e| format!(" {}", e.replace('\n', " ")))
                .unwrap_or_default();
            println!("test {test} {} {reports}{error}", store.data().secrets);
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:?}");
            ExitCode::from(1)
        }
    }
}

/// `value`, which is a secret from here on.
pub fn hide(value: i64) -> i64 {
    valgrind::mark(value, valgrind::UNDEFINED)
}

/// `value`, which is no secret any more.
pub fn show(value: i64) -> i64 {
    valgrind::mark(value, valgrind::DEFINED)
}

/// What a program can ask Valgrind that it runs under, as its headers
/// `valgrind.h` and `memcheck.h` do: with instructions that do nothing, and
/// which it knows. Without it, they do nothing.
mod valgrind {
    use std::hint::black_box;

    /// Of memcheck (`MC`): mark memory as never set, and as set.
    pub const UNDEFINED: usize = MEMCHECK + 1;
    pub const DEFINED: usize = MEMCHECK + 2;
    const MEMCHECK: usize = (b'M' as usize) << 24 | (b'C' as usize) << 16;
    const COUNT_ERRORS: usize = 0x1201;

    /// How much it has reported.
    pub fn reports() -> usize {
        request([COUNT_ERRORS, 0, 0, 0, 0, 0])
    }

    /// `value`, marked as `how` says.
    pub fn mark(value: i64, how: usize) -> i64 {
        let slot = black_box(value);
        request([
            how,
            black_box(&raw const slot) as usize,
            size_of_val(&slot),
            0,
            0,
            0,
        ]);
        black_box(slot)
    }

    /// Ask `what`, a request and its five arguments. It gives 0 without Valgrind.
    fn request(what: [usize; 6]) -> usize {
        let what = black_box(&what);
        let mut answer = 0;
        // SAFETY: the rotations come to one of a whole register, and the
        // exchange is of a register with itself. Under Valgrind it reads
        // `what` and sets the answer.
        #[cfg(target_arch = "x86_64")]
        unsafe {
            std::arch::asm!(
                "rol rdi, 3", "rol rdi, 13", "rol rdi, 61", "rol rdi, 51", "xchg rbx, rbx",
                inout("rdi") 0usize => _,
                in("rax") what.as_ptr(),
                inout("rdx") answer,
            );
        }
        // SAFETY: as above.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            std::arch::asm!(
                "ror x12, x12, #3", "ror x12, x12, #13", "ror x12, x12, #51", "ror x12, x12, #61",
                "orr x10, x10, x10",
                inout("x12") 0usize => _,
                in("x4") what.as_ptr(),
                inout("x3") answer,
            );
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Valgrind's part of a test, in a process of its own: see [`watched`].
    #[test]
    #[ignore = "for the other tests to run under Valgrind"]
    fn under_valgrind() {
        let args: Vec<String> = std::env::args().skip_while(|arg| arg != "--").skip(1).collect();
        println!();
        assert_eq!(run_tests(&args), ExitCode::SUCCESS);
    }

    /// What comes of the tests `chosen` of `wasm`, or nothing without
    /// Valgrind, which CI has.
    fn watched(wasm: &[u8], chosen: &[usize]) -> Option<Vec<(usize, String)>> {
        let this = std::env::current_exe().unwrap();
        let test = "timing::tests::under_valgrind";
        let options = [
            "--exact",
            test,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
            "--",
        ];
        let runner: Vec<OsString> = [this.into()]
            .into_iter()
            .chain(options.map(OsString::from))
            .collect();
        match watch_module(wasm, chosen, &runner) {
            Ok(found) => Some(found.into_iter().map(|w| (w.test, w.why.join("\n"))).collect()),
            Err(e) if e.starts_with("--timing runs") && std::env::var("SQUIRE_REQUIRE_JUDGES").is_err() => {
                eprintln!("skipped: {e}");
                None
            }
            Err(e) => panic!("{e}"),
        }
    }

    /// WebAssembly that no Squire code compiles to: it shows its secrets.
    #[test]
    fn leaks_are_found() {
        let wat = r#"(module
            (import "squire:secrets/marks" "hide" (func $hide (param i64) (result i64)))
            (import "squire:secrets/marks" "show" (func $show (param i64) (result i64)))
            (memory (export "memory") 1)
            (func $branches (param i32) (result i32)
                (if (i32.eqz (local.get 0)) (then (i32.store (i32.const 64) (i32.const 1))))
                (i32.const 0))
            (func $looks_up (param i32) (result i32)
                (i32.store (i32.const 64) (i32.load (i32.and (local.get 0) (i32.const 0xfc))))
                (i32.const 0))
            (func (export "test-0") (param i32 i32) (result i32)
                (call $branches (i32.wrap_i64 (call $hide (i64.const 1)))))
            (func (export "test-1") (param i32 i32) (result i32)
                (call $looks_up (i32.wrap_i64 (call $hide (i64.const 1)))))
            (func (export "test-2") (param i32 i32) (result i32)
                (call $branches (i32.wrap_i64 (call $show
                    (i64.add (i64.const 3) (i64.xor (i64.const 1) (call $hide (i64.const 1))))))))
            (func (export "test-3") (param i32 i32) (result i32) (call $branches (local.get 0)))
            (func (export "test-4") (param i32 i32) (result i32)
                (drop (call $hide (i64.const 1)))
                (unreachable)))"#;
        let leaks = |what| format!("the time it takes shows a secret:\n{what}");
        let wat = &wat::parse_str(wat).unwrap();
        for (test, what) in [
            (0, "branches branches on a secret"),
            (1, "looks_up uses a secret as an address"),
        ] {
            let Some(found) = watched(wat, &[test]) else {
                return;
            };
            assert_eq!(found, [(test, leaks(what))]);
        }
        let found = watched(wat, &[2, 3, 4]).unwrap();
        assert_eq!(found[0], (2, String::new()));
        assert!(found[1].0 == 4 && found[1].1.contains("unreachable"), "{found:?}");
        assert_eq!(found.len(), 2);
    }
}
