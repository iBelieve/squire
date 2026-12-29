//! `squire`: the Squire language on the host, for people and agents.
//!
//! ```text
//! squire check [--json] [--wit DIR] FILE...   every error in each file
//! squire fix [--json] [--wit DIR] FILE...     make the fixes that errors name
//! squire health [--json] [--wit DIR] FILE...  how close each file is to the limits
//! squire test [--json] [--wit DIR] [--timing] [--only TEXT] FILE...   run its tests
//! squire api [--json] [--wit DIR] [--prove] FILE|INTERFACE...   what each offers other code, as signatures
//! squire prove [--json] [--wit DIR] FILE...   which contracts it proves
//! squire expand [--json] [--wit DIR] FILE...  what comptime made of it, as code
//! squire explain CODE                         why an error is one, and the fix
//! squire explain                              every code
//! ```
//!
//! FILE can be a package's folder (one with a `package.sqd`: see
//! `lang::package`), or a file in one, which checks the whole package.
//! `check` also takes data files (`.sqd`: see `lang::data`), and checks
//! one against its schema, which its name says (`service.sqd`) or its
//! first line (`schema acme:backup/Settings`, a record of a package in the
//! same repository). Of one that says neither, it checks the syntax.
//!
//! `check` reads a program (top-level code) or a component: a file whose
//! first lines name a world (`world squire:console/app`), the interfaces it
//! uses (`use squire:todo/Todos`) or the package it serves, checked against
//! the WIT files in `--wit` (default `wit`). It prints every error, a line
//! each (`file:3:9: type error[unused-name]: ...`, the column counted in
//! characters), or with `--json` one JSON object a line, and exits with 1 if
//! there were any (2 if a file could not be read). A `todo()` (code `todo`)
//! is listed too, but fails the check only in CI (`CI` set:
//! `lang::diag::in_ci`). Each top-level definition shows its first error (and
//! the unused names and the like found before it); the checks over a whole
//! file (which calls need `await`, say) run once it has no other errors, so
//! fixing these can show more. So does the check for duplicate code
//! (`duplicate-code`): a run of statements, 5 code lines or more, that
//! repeats another.
//!
//! `check` runs the prover, as a release build does: a contract that is never
//! true somewhere is an error (`never-true`), which a debug build would only
//! find as it runs.
//!
//! Some errors have a fix, the edits that do what the message asks: an unused
//! name gets its `_`, an argument its name (see `lang/parser/fix.sq`). In `--json`
//! it is the error's `fix`, and `fix` makes them in the files. It
//! checks again after each round of them, as fixing one error can show
//! another, prints what it changed, and then the errors left, as `check`
//! does. What the program does stays as it was. In a package it changes the
//! package's own files, not its libraries'.
//!
//! `health` shows how close each file is to the limits the language
//! fixes: its longest repeat, and each repeat of 3 code lines or more,
//! with what differs between the copies; and its highest CRAP score
//! (`lang/parser/risk.sq`), and each function with one of 15 or more, for which it
//! runs the file's tests. (With `--json`, every function's.) It exits with
//! 1 if a file has errors, is over a limit or has a test that fails.
//!
//! `api` prints what a file or a package offers other code, with doc
//! comments and without the functions' code: see `lang/parser/api.sq` for what
//! that is. FILE can be a package's folder or, for what one module of it
//! marks `pub`, that file. A comment after a function says whether it is
//! pure and whether it suspends, which its code does not. Code with type
//! errors has its signatures too, but not that. With `--json`, each FILE is
//! one JSON object on a line. It exits with 1 if a file does not parse, or
//! a package's modules do not fit together. With `--prove`, a comment after
//! each contract says whether it is proved or checked as the program runs
//! (see `lang/parser/api_contracts.sq`), which takes some seconds for a large
//! package.
//!
//! INTERFACE is one whose WIT is in `--wit`, named as a `use` line does:
//! `squire api squire:net/Egress` prints its types and functions as code that
//! uses it calls them, and `squire api squire:net` which interfaces that
//! package has. After an interface's functions comes what `use every` makes of
//! it, if it can: the same functions, as methods of each of its providers.
//!
//! `test` runs the `test "name" { ... }` blocks of each file or package
//! (with `--only`, those with TEXT in their name): see [`test`]. With
//! `--timing`, it checks that the time they take shows no secret: see
//! [`timing`]. For it,
//! FILE can also be any folder, for every program in it.
//!
//! `prove` lists the contracts of each file or package, and which of them
//! a release build does not check, as they cannot fail: see [`prove`].
//!
//! `expand` prints what comptime made of each file or package: each
//! `const`'s value, and each copy of a function with comptime parameters, as
//! code: see [`expand`].

use lang::data::{self, Schema};
use lang::diag::{self, Diagnostic};
use lang::front;
use lang::front::wire::Risk;
use lang::front::wire::{Api, Fix, Repeat};
use lang::package::{MANIFEST, Manifest, Source};
mod expand;
mod prove;
mod test;
mod timing;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage: squire check [--json] [--wit DIR] FILE...\n       squire fix [--json] [--wit DIR] FILE...\n       squire health [--json] [--wit DIR] FILE...\n       squire test [--json] [--wit DIR] [--timing] [--only TEXT] FILE...\n       squire api [--json] [--wit DIR] [--prove] FILE|INTERFACE...\n       squire prove [--json] [--wit DIR] FILE...\n       squire expand [--json] [--wit DIR] FILE...\n       squire explain [CODE]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check") => files(&args[1..]).map_or_else(|e| e, |o| check(&o)),
        Some("fix") => files(&args[1..]).map_or_else(|e| e, |o| fix(&o)),
        Some("health") => files(&args[1..]).map_or_else(|e| e, |o| health(&o)),
        Some("test") => test_options(&args[1..]).map_or_else(|e| e, |(o, tests)| test::run(o, tests)),
        Some("api") => {
            let mut args = args[1..].to_vec();
            let prove = taken(&mut args, "--prove");
            files(&args).map_or_else(|e| e, |o| print_api(&o, prove))
        }
        Some("prove") => files(&args[1..]).map_or_else(|e| e, prove::run),
        Some(timing::COMMAND) => timing::run_tests(&args[1..]),
        Some("expand") => files(&args[1..]).map_or_else(|e| e, expand::run),
        Some("explain") => explain(args.get(1).map(String::as_str)),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// What `check`, `fix`, `health`, `test`, `api`, `prove` and `expand` are asked.
struct Options {
    json: bool,
    wit: PathBuf,
    files: Vec<String>,
}

/// Whether `args` has the flag `flag`, which it has no more then.
fn taken(args: &mut Vec<String>, flag: &str) -> bool {
    let before = args.len();
    args.retain(|arg| arg != flag);
    args.len() < before
}

/// What `test` is asked: as [`files`], and the text of `--only`.
fn test_options(args: &[String]) -> Result<(Options, test::Tests), ExitCode> {
    let mut args = args.to_vec();
    let mut tests = test::Tests {
        timing: taken(&mut args, "--timing"),
        ..test::Tests::default()
    };
    if let Some(at) = args.iter().position(|a| a == "--only") {
        if at + 1 == args.len() {
            eprintln!("--only needs some of a test's name\n{USAGE}");
            return Err(ExitCode::from(2));
        }
        tests.only = args.drain(at..at + 2).nth(1);
    }
    Ok((files(&args)?, tests))
}

fn files(args: &[String]) -> Result<Options, ExitCode> {
    let mut options = Options {
        json: false,
        wit: PathBuf::from("wit"),
        files: Vec::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => options.json = true,
            "--wit" => match args.next() {
                Some(dir) => options.wit = PathBuf::from(dir),
                None => {
                    eprintln!("--wit needs a directory\n{USAGE}");
                    return Err(ExitCode::from(2));
                }
            },
            flag if flag.starts_with("--") => {
                eprintln!("unknown flag {flag}\n{USAGE}");
                return Err(ExitCode::from(2));
            }
            file => options.files.push(file.to_string()),
        }
    }
    if options.files.is_empty() {
        eprintln!("{USAGE}");
        return Err(ExitCode::from(2));
    }
    Ok(options)
}

/// `file`, read, parsed and checked against the WIT files in `wit`; an
/// error of its own (exit with 2) if it cannot be read or its world found.
/// `prove` is as for [`diag::checked_program`].
fn read(file: &str, wit: &Path, prove: bool) -> Result<(Source, Checked), ExitCode> {
    let failed = |e: String| {
        eprintln!("{e}");
        ExitCode::from(2)
    };
    if is_data(file) {
        return Err(failed(format!("{file} is a data file, with no code in it")));
    }
    let source = Source::load(Path::new(file)).map_err(failed)?;
    let checked = checked_source(&source, wit, prove).map_err(|e| failed(format!("{file}: {e}")))?;
    Ok((source, checked))
}

/// Whether `file` is a data file.
fn is_data(file: &str) -> bool {
    Path::new(file).extension().is_some_and(|e| e == data::EXTENSION)
}

/// Every error in the data file `file`, which holds `text`, and whether
/// it has a schema to check it against.
fn check_data(file: &Path, text: &str) -> (Vec<Diagnostic>, bool) {
    // A manifest's names have rules of their own.
    if file.file_name().is_some_and(|name| name == MANIFEST) {
        return (Manifest::parse(text).err().unwrap_or_default(), true);
    }
    match Schema::find(file, text) {
        Ok(Some(schema)) => (data::read(text, &schema).err().unwrap_or_default(), true),
        Ok(None) => (data::check_syntax(text).err().into_iter().collect(), false),
        Err(error) => (vec![error], true),
    }
}

fn check(options: &Options) -> ExitCode {
    let mut status = ExitCode::SUCCESS;
    let ci = diag::in_ci();
    for file in &options.files {
        if is_data(file) {
            let text = match std::fs::read_to_string(file) {
                Ok(text) => text,
                Err(e) => {
                    eprintln!("reading {file}: {e}");
                    return ExitCode::from(2);
                }
            };
            let (found, has_schema) = check_data(Path::new(file), &text);
            for d in &found {
                println!(
                    "{}",
                    if options.json {
                        d.json(file, None)
                    } else {
                        d.show(file)
                    }
                );
                status = ExitCode::from(1);
            }
            if !has_schema && !options.json {
                eprintln!(
                    "{file}: only its syntax is checked: it has no line like `schema acme:backup/Settings`"
                );
            }
            continue;
        }
        let (source, checked) = match read(file, &options.wit, true) {
            Ok(read) => read,
            Err(code) => return code,
        };
        let found = match checked {
            Ok(checked) => checked.diagnostics(),
            Err(errors) => errors,
        };
        test::shown(&source, &found, options.json).for_each(|line| println!("{line}"));
        // A todo() fails the check only in CI: see lang::diag::in_ci.
        if found.iter().any(|d| d.code != "todo" || ci) {
            status = ExitCode::from(1);
        }
        // A todo() stops none of the checks, and duplicate code is
        // looked for last.
        let stopped = found.iter().all(|d| d.kind == diag::Kind::Type)
            && found.iter().any(|d| d.code != "todo")
            && !found.iter().any(|d| d.code == "duplicate-code");
        if !options.json && stopped {
            eprintln!("{file}: the checks over the whole file run once these are fixed, so more may follow");
        }
        if !options.json {
            let fixes = found.iter().filter(|d| source.fix(d).is_some()).count();
            if fixes > 0 {
                eprintln!("{file}: squire fix can fix {fixes} of these");
            }
        }
    }
    status
}

/// How often `fix` checks a file again. Each time leaves fewer errors, but
/// a function shows only its first one, so there can be many.
const ROUNDS: usize = 100;

fn fix(options: &Options) -> ExitCode {
    for file in &options.files {
        // What the files held before each round, but for blank lines: two
        // fixes that undo each other end up where they were.
        let mut before = BTreeSet::new();
        for _ in 0..ROUNDS {
            let (source, checked) = match read(file, &options.wit, false) {
                Ok(read) => read,
                Err(code) => return code,
            };
            let found = match checked {
                Ok(checked) => checked.diagnostics(),
                Err(errors) => errors,
            };
            if !before.insert(code_lines(&source)) {
                break;
            }
            let changed = match fix_files(&source, &found) {
                Ok(changed) => changed,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(2);
                }
            };
            for (path, d, title) in &changed {
                match options.json {
                    true => println!(
                        "{{\"file\":{},\"line\":{},\"col\":{},\"code\":\"{}\",\"fixed\":{}}}",
                        diag::json_str(path),
                        d.line,
                        d.col,
                        d.code,
                        diag::json_str(title)
                    ),
                    false => println!("{path}:{}:{}: fixed[{}]: {title}", d.line, d.col, d.code),
                }
            }
            if changed.is_empty() {
                break;
            }
        }
    }
    check(options)
}

/// The text of `source`'s files, less its blank lines.
fn code_lines(source: &Source) -> String {
    let source = source.for_tests();
    let texts = source.texts().flat_map(str::lines);
    texts
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fix those of the errors `found` in `source` that can be, in the files.
/// Gives what was fixed: the file, the error in it, and what the fix did.
fn fix_files(source: &Source, found: &[Diagnostic]) -> Result<Vec<(String, Diagnostic, String)>, String> {
    let mut by_file: BTreeMap<String, Vec<(Diagnostic, Fix)>> = BTreeMap::new();
    for d in found {
        if let Some(fix) = source.fix(d) {
            let (path, d) = source.place(d);
            by_file.entry(path.into()).or_default().push((d, fix));
        }
    }
    let mut changed = Vec::new();
    for (path, found) in by_file {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("reading {path}: {e}"))?;
        let (errors, fixes): (Vec<_>, Vec<_>) = found.into_iter().unzip();
        let (text, made) = front::apply(&text, &fixes);
        std::fs::write(&path, text).map_err(|e| format!("writing {path}: {e}"))?;
        changed.extend(
            made.into_iter()
                .map(|i| (path.clone(), errors[i].clone(), fixes[i].title.clone())),
        );
    }
    Ok(changed)
}

/// Repeats this long or longer are listed by `health`.
const SHOWN: u32 = 3;

/// How many code lines a repeat may have (`LIMIT` in lang/parser/dupes.sq is the first
/// that is too many).
const MOST: u32 = 4;

/// Functions with this score or a higher one are listed by `health`.
const SHOWN_RISK: f64 = RISK_LIMIT / 2.0;

/// The lowest score that is an error (`LIMIT` in lang/parser/risk.sq).
const RISK_LIMIT: f64 = 30.0;

fn health(options: &Options) -> ExitCode {
    let mut status = ExitCode::SUCCESS;
    for file in &options.files {
        let (source, checked) = match read(file, &options.wit, false) {
            Ok(read) => read,
            Err(code) => return code,
        };
        let checked = match checked {
            Ok(checked) => checked,
            Err(errors) => {
                status = ExitCode::from(1);
                if options.json {
                    println!(
                        "{{\"file\":{},\"errors\":{}}}",
                        diag::json_str(file),
                        errors.len()
                    );
                } else {
                    println!(
                        "{file}: {} error(s), so its health is unknown: squire check lists them",
                        errors.len()
                    );
                }
                continue;
            }
        };
        // Down to repeats of two lines, for the longest; of SHOWN, to list.
        let repeats = checked.checker.repeats(2);
        let longest = repeats.first().map_or(0, |r| r.lines);
        let over = repeats.iter().filter(|r| r.lines > MOST).count();
        let risks = match test::risks(&source, &options.wit) {
            Ok(risks) => risks,
            Err(e) => {
                eprintln!("{file}: {e}");
                return ExitCode::from(2);
            }
        };
        let is_risky = |risks: &Vec<Risk>| risks.iter().any(|risk| risk.is_over);
        if over > 0 || risks.as_ref().map_or(true, is_risky) {
            status = ExitCode::from(1);
        }
        let shown = repeats.iter().filter(|r| r.lines >= SHOWN);
        if options.json {
            let list: Vec<String> = shown.map(|r| repeat_json(r, &source)).collect();
            let functions = match &risks {
                Ok(risks) => {
                    let all: Vec<String> = risks.iter().map(|r| risk_json(r, &source)).collect();
                    format!("\"functions\":[{}]", all.join(","))
                }
                Err(test) => format!("\"failed_test\":{}", diag::json_str(test)),
            };
            println!(
                "{{\"file\":{},\"errors\":0,\"repeat_limit\":{MOST},\"longest_repeat\":{longest},\"repeats\":[{}],\"crap_limit\":{},{functions}}}",
                diag::json_str(file),
                list.join(","),
                RISK_LIMIT,
            );
            continue;
        }
        let verdict = match over {
            0 => "ok".to_string(),
            n => format!("{n} repeat(s) over the limit"),
        };
        match longest {
            0 => println!("{file}: {verdict}, no repeats (a repeat may have at most {MOST} code lines)"),
            _ => println!("{file}: {verdict}, longest repeat {longest} code lines (at most {MOST})"),
        }
        for repeat in shown {
            let copies: Vec<String> = repeat
                .copies
                .iter()
                .map(|c| {
                    let ((path, line), (_, end)) = (source.place_line(c.line), source.place_line(c.end));
                    let mut text = format!("{line}-{end}");
                    if path != file {
                        text = format!("{path}:{text}");
                    }
                    if !c.differs.is_empty() {
                        text.push_str(&format!(" ({})", c.differs.join(", ")));
                    }
                    text
                })
                .collect();
            println!("  {} code lines at lines {}", repeat.lines, copies.join(", "));
        }
        let risks = match risks {
            Ok(risks) => risks,
            Err(test) => {
                println!("{file}: CRAP scores unknown, as the test \"{test}\" fails: squire test says why");
                continue;
            }
        };
        let verdict = match risks.iter().filter(|r| r.is_over).count() {
            0 => "ok".to_string(),
            n => format!("{n} function(s) over the limit"),
        };
        match risks.first() {
            None => println!("{file}: {verdict}, no functions"),
            Some(first) => println!(
                "{file}: {verdict}, highest CRAP score {:.1} (it must be below {})",
                first.score, RISK_LIMIT
            ),
        }
        for risk in risks.iter().filter(|r| r.score >= SHOWN_RISK) {
            let (path, line) = source.place_line(risk.at.line);
            println!(
                "  {:.1} {} ({path}:{line}): complexity {}, tests take {} of {} ways",
                risk.score, risk.name, risk.shown_complexity, risk.taken, risk.ways
            );
        }
    }
    status
}

/// `risk`, of a function in `source`.
fn risk_json(risk: &Risk, source: &Source) -> String {
    let (path, line) = source.place_line(risk.at.line);
    format!(
        "{{\"name\":{},\"file\":{},\"line\":{line},\"crap\":{:.1},\"complexity\":{},\"branches\":{},\"ways\":{},\"taken\":{}}}",
        diag::json_str(&risk.name),
        diag::json_str(path),
        risk.score,
        risk.complexity,
        risk.branches,
        risk.ways,
        risk.taken
    )
}

/// `repeat`, in `source`: each copy with the file it is in.
fn repeat_json(repeat: &Repeat, source: &Source) -> String {
    let copies: Vec<String> = repeat
        .copies
        .iter()
        .map(|c| {
            let differs: Vec<String> = c.differs.iter().map(|d| diag::json_str(d)).collect();
            let ((path, line), (_, end)) = (source.place_line(c.line), source.place_line(c.end));
            format!(
                "{{\"file\":{},\"line\":{line},\"end\":{end},\"differs\":[{}]}}",
                diag::json_str(path),
                differs.join(",")
            )
        })
        .collect();
    format!("{{\"lines\":{},\"copies\":[{}]}}", repeat.lines, copies.join(","))
}

/// A file's own code, parsed and checked; or its errors.
type Checked = Result<diag::Checked, Vec<Diagnostic>>;

/// `source`, parsed and checked, as a program or as a component whose
/// world is in `wit`; an error of its own if its world cannot be found.
/// `prove` is as for [`diag::checked_program`].
fn checked_source(source: &Source, wit: &Path, prove: bool) -> Result<Checked, String> {
    if matches!(source.header(), Ok(lang::module::Header::Program)) {
        return Ok(diag::checked_program(source, prove));
    }
    lang::wit::checked_file(source, wit, prove)
}

/// Every error in `source`, as `check` finds them.
#[cfg(test)]
fn check_source(source: impl Into<Source>, wit: &Path) -> Result<Vec<Diagnostic>, String> {
    Ok(match checked_source(&source.into(), wit, true)? {
        Ok(checked) => checked.diagnostics(),
        Err(errors) => errors,
    })
}

/// `prove`: with which contracts are proved.
fn print_api(options: &Options, prove: bool) -> ExitCode {
    let mut status = ExitCode::SUCCESS;
    for (i, file) in options.files.iter().enumerate() {
        if i > 0 && !options.json {
            println!();
        }
        if is_interface(file) {
            match lang::wit::api(file, &options.wit) {
                Ok(api) if options.json => println!("{}", front::api_json(&api, file, 0)),
                Ok(api) => print!("{}", front::api_text(&api)),
                Err(e) => {
                    eprintln!("{file}: {e}");
                    return ExitCode::from(2);
                }
            }
            continue;
        }
        let (source, checked) = match read(file, &options.wit, prove) {
            Ok(read) => read,
            Err(code) => return code,
        };
        let (found, errors) = api_of(file, &source, &checked);
        match found {
            Ok(api) if options.json => println!("{}", front::api_json(&api, file, errors)),
            Ok(api) => {
                if errors > 0 {
                    eprintln!(
                        "{file}: {errors} error(s), so it is not known which functions are pure or suspend: squire check lists them"
                    );
                }
                print!("{}", front::api_text(&api));
            }
            Err(errors) => {
                for d in &errors {
                    let (path, d) = source.place(d);
                    println!(
                        "{}",
                        if options.json {
                            d.json(path, None)
                        } else {
                            d.show(path)
                        }
                    );
                }
                status = ExitCode::from(1);
            }
        }
    }
    status
}

/// Whether `name` is that of an interface or a WIT package, `squire:net/Egress`,
/// and no file's.
fn is_interface(name: &str) -> bool {
    let path = Path::new(name);
    name.contains(':') && path.extension().is_none_or(|e| e != "sq") && !path.exists()
}

/// What `file`, read as `source`, offers, or why that cannot be told; and
/// how many errors the check found.
fn api_of(file: &str, source: &Source, checked: &Checked) -> (Result<Api, Vec<Diagnostic>>, usize) {
    // A file in a package, but for its root, is asked about by itself.
    let same = |a: &str, b: &str| match (Path::new(a).canonicalize(), Path::new(b).canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    let module = source.own_files().skip(1).find(|path| same(path, file));
    let (checker, errors) = match checked {
        Ok(checked) => (Some(&*checked.checker), 0),
        Err(errors) => (None, errors.len()),
    };
    let found = source.api(module, checker).map_err(|wrong| wrong.diagnostics());
    (found, errors)
}

fn explain(name: Option<&str>) -> ExitCode {
    match name {
        None => {
            for (name, title) in diag::codes() {
                println!("{name:<18} {title}");
            }
            ExitCode::SUCCESS
        }
        Some(name) => match front::explain(name) {
            Some(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("no code named {name}: squire explain lists them");
                ExitCode::from(2)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wit() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit")
    }

    #[test]
    fn data_files_are_checked_by_their_schemas() {
        let dir = std::env::temp_dir().join(format!("squire-check-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        write("backup/package.sqd", "package: \"acme:backup@0.1.0\"");
        write(
            "backup/lib.sq",
            "pub record Settings { hours: Int, on: Day = .Monday }\npub enum Day { Monday, Friday }\nrecord Own { a: Int }\n",
        );
        let check = |path: &str, text: &str| {
            let (found, has_schema) = check_data(&dir.join(path), text);
            let found: Vec<String> = found
                .iter()
                .map(|d| format!("{}: {}", d.line, d.message))
                .collect();
            (found.join("\n"), has_schema)
        };
        let named = "schema acme:backup/Settings\nhours: 6\n";
        assert_eq!(
            check("etc/a.sqd", &format!("{named}on: .Friday")),
            (String::new(), true)
        );
        assert_eq!(
            check("etc/a.sqd", &format!("{named}on: Sunday")).0,
            "3: on should be one of .Monday, .Friday, not Sunday"
        );
        assert_eq!(check("etc/a.sqd", "hours: 6"), (String::new(), false));
        assert_eq!(
            check("etc/a.sqd", "hours 6 6").0,
            "1: expected the end of the line, found 6"
        );
        assert!(
            check("etc/a.sqd", "schema acme:backup/Own")
                .0
                .contains("has no `pub record Own`")
        );
        assert!(
            check("etc/a.sqd", "schema acme:mail/Settings")
                .0
                .contains("there is no package acme:mail")
        );
        assert_eq!(check("etc/service.sqd", "provide Files"), (String::new(), true));
        assert!(check("etc/service.sqd", named).0.contains("is read as a Service"));
        assert!(
            check("etc/package.sqd", "package: \"acme\"")
                .0
                .contains("has no version")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn programs_and_world_files_report_every_error() {
        let found = check_source("fn f() -> Int { let x = 1; 2 }\nlet y: Str = 1\n", &wit()).unwrap();
        let codes: Vec<(u32, &str)> = found.iter().map(|d| (d.line, d.code)).collect();
        assert_eq!(codes, [(1, "unused-name"), (2, "type-mismatch")]);

        let todo =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../components/todo.sq"))
                .unwrap();
        assert_eq!(check_source(&todo, &wit()).unwrap(), []);
        // Its tests call what is changed below.
        let todo = todo.split("\ntest \"").next().unwrap();
        // Every error in a package file's code, by its line in the file.
        // (one in each function: a function's first error ends its check)
        let broken = todo
            .replace(
                "    let i = int(id)\n",
                "    let i = int(id)\n    let s: Str = 2\n",
            )
            .replace(
                "    fn add(text: Str) -> Result<Item, Str> {\n",
                "    fn add(text: Str) -> Result<Item, Str> {\n        let unused = 1\n",
            );
        let found = check_source(&broken, &wit()).unwrap();
        let lines: Vec<&str> = broken.lines().collect();
        let codes: Vec<(&str, &str)> = found
            .iter()
            .map(|d| (lines[d.line as usize - 1].trim(), d.code))
            .collect();
        assert_eq!(
            codes,
            [
                ("let unused = 1", "unused-name"),
                ("let s: Str = 2", "type-mismatch")
            ]
        );
        // An export that waits is an async func: no error.
        let waits = todo.replace(
            "    fn all() -> Result<List<Item>, Str> {\n",
            "    fn all() -> Result<List<Item>, Str> {\n        await yield_now()\n",
        );
        assert_ne!(waits, *todo);
        assert_eq!(check_source(&waits, &wit()).unwrap(), []);
        // A todo() in a package file: an error of its own, and the others
        // still show.
        let unfinished = todo.replace(
            "    fn all() -> Result<List<Item>, Str> {\n        Ok(items)\n",
            "    fn all() -> Result<List<Item>, Str> {\n        todo()\n",
        );
        assert_ne!(unfinished, todo);
        let found = check_source(&unfinished, &wit()).unwrap();
        let lines: Vec<&str> = unfinished.lines().collect();
        let codes: Vec<(&str, &str)> = found
            .iter()
            .map(|d| (lines[d.line as usize - 1].trim(), d.code))
            .collect();
        assert_eq!(codes, [("todo()", "todo")]);
        // A world's export missing, on the line that names the world.
        let found = check_source("world squire:console/app\nfn helper() -> Int { 1 }\n", &wit()).unwrap();
        assert_eq!(
            (found.len(), found[0].line, found[0].code),
            (1, 1, "world-export"),
            "{found:?}"
        );
        // A method called `calls` is no fake's log, though the file does not say its interfaces.
        let stats = "world squire:console/app\nclass Stats { let n: Int }\nfn Stats.calls(self) -> Int { self.n }\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(\"{[Stats { n: 1 }].iter().map(Stats.calls).sum()}\")\n    Ok(nil)\n}\n";
        assert_eq!(check_source(stats, &wit()).unwrap(), []);
        // A world that is not there.
        let found = check_source("world squire:nope/none\n", &wit()).unwrap();
        assert_eq!((found.len(), found[0].line), (1, 1), "{found:?}");
        // A world file's code repeated: an error, on the copy's line.
        let copied = todo.replace(
            "    fn add(text: Str) -> Result<Item, Str> {\n",
            "    fn add(text: Str) -> Result<Item, Str> {\n        print(\"a\")\n        print(\"b\")\n        print(\"c\")\n        print(\"d\")\n        print(\"e\")\n        print(\"f\")\n        print(\"g\")\n        print(\"h\")\n        print(\"i\")\n        print(\"j\")\n",
        );
        let found = check_source(&copied, &wit()).unwrap();
        let lines: Vec<&str> = copied.lines().collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            (lines[found[0].line as usize - 1].trim(), found[0].code),
            ("print(\"f\")", "duplicate-code"),
            "{found:?}"
        );
    }

    #[test]
    fn interfaces_are_told_from_files() {
        for name in [
            "squire:net/Egress",
            "squire:net/Egress@0.1",
            "squire:net",
            "squire:net/x",
        ] {
            assert!(is_interface(name), "{name}");
        }
        // One that is there is a file, whatever it is called.
        let file = std::env::temp_dir().join(format!("squire:api-{}", std::process::id()));
        std::fs::write(&file, "").unwrap();
        let there = is_interface(file.to_str().unwrap());
        std::fs::remove_file(&file).unwrap();
        assert!(!there);
        for name in ["system/net.sq", "squire:missing.sq", "lib/http", "net/Egress"] {
            assert!(!is_interface(name), "{name}");
        }
    }

    #[test]
    fn code_with_errors_still_has_its_signatures() {
        let api = |text: &str| {
            let source = Source::from(text);
            let checked = checked_source(&source, &wit(), false).unwrap();
            let (found, errors) = api_of("a.sq", &source, &checked);
            (found.map(|api| front::api_text(&api)), errors)
        };
        let (found, errors) = api("fn f() -> Int { nope }\nfn g() -> Int { 1 }\n");
        assert_eq!(
            (found.unwrap().as_str(), errors),
            ("fn f() -> Int\n\nfn g() -> Int\n", 1)
        );
        let (found, _) = api("fn f( {");
        assert_eq!(found.unwrap_err()[0].code, "syntax");
    }

    #[test]
    fn proved_contracts_show_if_asked() {
        let source = Source::from("fn half(n: Int) -> Int requires n >= 0 { n / 2 }\nprint(half(4))\n");
        let text = |prove| {
            let checked = checked_source(&source, &wit(), prove).unwrap();
            front::api_text(&api_of("a.sq", &source, &checked).0.unwrap())
        };
        let shown = "fn half(n: Int) -> Int requires n >= 0 //";
        assert_eq!(text(false), format!("{shown} pure\n"));
        assert_eq!(text(true), format!("{shown} proved, pure\n"));
        let mut args = ["--prove", "a.sq", "--json"].map(String::from).to_vec();
        assert!(taken(&mut args, "--prove") && !taken(&mut args, "--prove"));
        assert_eq!(args, ["a.sq", "--json"]);
    }

    /// `fix` changes the files, a component's `provide` block and use lines
    /// too, and leaves what has no fix.
    #[test]
    fn fixes_are_made_in_the_files() {
        let path = std::env::temp_dir().join(format!("squire-fix-{}.sq", std::process::id()));
        let todo =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../components/todo.sq"))
                .unwrap();
        let add = "    fn add(text: Str) -> Result<Item, Str> {\n";
        let package = "package squire:todo@0.1.0\n";
        let with = |lines: &str, uses: &str| {
            let text = todo.replace(add, &format!("{add}{lines}"));
            text.replace(package, &format!("{package}{uses}"))
        };
        std::fs::write(
            &path,
            with(
                "        var n = 1; let left = 2; print(n)\n",
                "\nuse squire:clock/{Clock, Timer}\n",
            ),
        )
        .unwrap();
        let options = Options {
            json: false,
            wit: wit(),
            files: vec![path.display().to_string()],
        };
        assert_eq!(fix(&options), ExitCode::SUCCESS);
        let fixed = std::fs::read_to_string(&path).unwrap();
        assert_eq!(fixed, with("        let n = 1; let _left = 2; print(n)\n", "\n"));
        let wrong = with("        var n = 1; print(n + nope)\n", "");
        std::fs::write(&path, &wrong).unwrap();
        assert_eq!(fix(&options), ExitCode::from(1));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), wrong);
        // The WIT made from it has the parameter's name; and the test needs
        // the use line that the rest does not.
        for wrong in [
            todo.replace("fn all()", "fn all(limit: Int)"),
            with("", "\nuse squire:clock/Clock\n") + "\ntest \"time\" { print(Clock.now()) }\n",
        ] {
            std::fs::write(&path, &wrong).unwrap();
            assert_eq!(fix(&options), ExitCode::from(1));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), wrong);
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// A round that only changes a file of tests is no reason to stop.
    #[test]
    fn fixes_go_on_in_files_of_tests() {
        let dir = std::env::temp_dir().join(format!("squire-fix-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = [
            ("package.sqd", "package: \"test:p@0.1.0\"\n"),
            ("lib.sq", "pub use @/a/two as second\npub fn one() -> Int { 1 }\n"),
            ("a.sq", "pub fn two() -> Int { 2 }\n"),
            (
                "lib_test.sq",
                "use @/a/two\ntest \"t\" {\n    var x = one()\n    assert_eq(x, 1)\n}\n",
            ),
        ];
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let options = Options {
            files: vec![dir.display().to_string()],
            json: false,
            wit: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit"),
        };
        let status = fix(&options);
        let tests = std::fs::read_to_string(dir.join("lib_test.sq")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            tests.trim_start(),
            "test \"t\" {\n    let x = one()\n    assert_eq(x, 1)\n}\n"
        );
        assert_eq!(status, ExitCode::SUCCESS);
    }

    /// The repository's own Squire files (not the test programs, which
    /// hold errors on purpose, or the prelude, which the language's own
    /// tests check, or those of crates/fuzz, whose tests add the modules that
    /// they use and compile them): every error, duplicate code included.
    #[test]
    fn the_repository_checks_clean() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let skip = [
            "target",
            ".git",
            "node_modules",
            "lang/programs",
            "lang/worlds",
            "lang/packages",
            "lang/src",
            "crates/fuzz/programs",
        ];
        let skip = |path: &Path| skip.iter().any(|s| path == root.join(s));
        let files = lang::package::sources(&root, &skip).unwrap();
        assert!(files.len() >= 7, "{files:?}");
        for file in files {
            let source = Source::load(&file).unwrap();
            assert_eq!(check_source(&source, &wit()), Ok(vec![]), "{}", file.display());
        }
    }

    #[test]
    fn health_lists_repeats_below_the_limit() {
        let source = "fn f() {\n    print(1)\n    print(\"a\")\n    print(true)\n    print(2)\n    print(\"b\")\n    print(false)\n}\nf()\n";
        let source = Source::from(source);
        let Ok(Ok(checked)) = checked_source(&source, &wit(), false) else {
            panic!("it checks")
        };
        let repeats = checked.checker.repeats(2);
        assert_eq!(repeats.len(), 1, "{repeats:?}");
        assert_eq!(repeats[0].lines, 3);
        assert_eq!(
            repeats[0].copies[1].differs,
            ["1 vs 2", "\"a\" vs \"b\"", "true vs false"]
        );
        assert_eq!(
            repeat_json(&repeats[0], &source),
            r#"{"lines":3,"copies":[{"file":"","line":2,"end":4,"differs":[]},{"file":"","line":5,"end":7,"differs":["1 vs 2","\"a\" vs \"b\"","true vs false"]}]}"#
        );
    }
}
