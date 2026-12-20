//! `squire`: the Squire language on the host, for people and agents.
//!
//! ```text
//! squire check [--json] [--wit DIR] FILE...   every error in each file
//! squire explain CODE                         why an error is one, and the fix
//! squire explain                              every code
//! ```
//!
//! `check` reads a program (top-level code) or, if its first line names
//! a world (`world squire:todo/service`), a component of that world,
//! checked against the WIT files in `--wit` (default `wit`). It prints
//! every error, a line each (`file:3: type error[unused-name]: ...`), or
//! with `--json` one JSON object a line, and exits with 1 if there were
//! any (2 if a file could not be read).

use lang::diag::{self, Diagnostic};
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: squire check [--json] [--wit DIR] FILE...\n       squire explain [CODE]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check") => check(&args[1..]),
        Some("explain") => explain(args.get(1).map(String::as_str)),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn check(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut wit = PathBuf::from("wit");
    let mut files = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--wit" => match args.next() {
                Some(dir) => wit = PathBuf::from(dir),
                None => {
                    eprintln!("--wit needs a directory\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
            flag if flag.starts_with("--") => {
                eprintln!("unknown flag {flag}\n{USAGE}");
                return ExitCode::from(2);
            }
            file => files.push(file.to_string()),
        }
    }
    if files.is_empty() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let mut status = ExitCode::SUCCESS;
    for file in &files {
        let found = match std::fs::read_to_string(file) {
            Ok(source) => check_source(&source, &wit),
            Err(e) => {
                eprintln!("{file}: {e}");
                return ExitCode::from(2);
            }
        };
        let found = match found {
            Ok(found) => found,
            Err(e) => {
                eprintln!("{file}: {e}");
                return ExitCode::from(2);
            }
        };
        for d in &found {
            println!("{}", if json { d.json(file) } else { d.show(file) });
        }
        if !found.is_empty() {
            status = ExitCode::from(1);
        }
    }
    status
}

/// Every error in `source`; an error of its own if its world cannot be
/// found in `wit`.
fn check_source(source: &str, wit: &std::path::Path) -> Result<Vec<Diagnostic>, String> {
    if lang::module::world_of(source).is_err() {
        return Ok(diag::check_program(source));
    }
    let (_, _, desc, _) = lang::wit::world(source, wit)?;
    Ok(lang::module::diagnostics(&desc))
}

fn explain(name: Option<&str>) -> ExitCode {
    match name {
        None => {
            for code in diag::all() {
                println!("{:<18} {}", code.name, code.title);
            }
            ExitCode::SUCCESS
        }
        Some(name) => match diag::find(name) {
            Some(code) => {
                print!("{}", diag::explain(code));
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
    use std::path::Path;

    fn wit() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit")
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
        // Errors in the file, by their lines in it, and a missing export.
        let broken = todo.replace("fn all()", "fn every()").replace(
            "    let i = int(id)\n",
            "    let i = int(id)\n    let unused = 1\n",
        );
        let found = check_source(&broken, &wit()).unwrap();
        let lines: Vec<&str> = broken.lines().collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, "unused-name");
        assert_eq!(lines[found[0].line as usize - 1].trim(), "let unused = 1");
        let missing = todo.replace("fn all()", "fn every()");
        let found = check_source(&missing, &wit()).unwrap();
        assert_eq!((found[0].line, found[0].code), (1, "world-export"), "{found:?}");
        assert!(check_source("world squire:nope/none\n", &wit()).is_err());
    }
}
