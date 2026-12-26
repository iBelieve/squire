//! `squire expand`: what comptime made of Squire files (`lang/parser/expand.sq`):
//! each `const` with the value it was built to, and each copy of a function
//! with comptime parameters, as code, each after a line that says where it
//! is made from. With `--json`, one JSON object a line for each. It exits
//! with 1 if a file has errors.

use crate::Options;
use crate::test::STACK;
use lang::diag::json_str;
use lang::module::Header;
use lang::package::Source;
use std::fmt::Write;
use std::path::Path;
use std::process::ExitCode;

pub fn run(options: Options) -> ExitCode {
    let expand = move || {
        let mut status = ExitCode::SUCCESS;
        for file in &options.files {
            if let Err(e) = expand_file(file, &options) {
                eprintln!("{file}: {e}");
                status = ExitCode::from(1);
            }
        }
        status
    };
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(expand);
    thread.expect("a thread").join().expect("no panic")
}

fn expand_file(file: &str, options: &Options) -> Result<(), String> {
    let source = Source::load(Path::new(file))?;
    print!("{}", shown(&source, &options.wit, options.json)?);
    Ok(())
}

/// What comptime made of `source`, as `expand` prints it.
fn shown(source: &Source, wit: &Path, json: bool) -> Result<String, String> {
    let all = match source.header()? {
        Header::Program => lang::testing::expanded(source)?,
        _ => lang::wit::expanded(source, wit)?,
    };
    let mut out = String::new();
    for (i, made) in all.iter().filter(|made| source.is_own(made.line)).enumerate() {
        let (path, line) = source.place_line(made.line);
        if json {
            let (path, name, code) = (json_str(path), json_str(&made.name), json_str(&made.code));
            let _ = writeln!(
                out,
                "{{\"file\":{path},\"line\":{line},\"name\":{name},\"code\":{code}}}"
            );
        } else {
            if i > 0 {
                out.push('\n');
            }
            let _ = writeln!(out, "// {path}:{line}: {}\n{}", made.name, made.code);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wit() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit")
    }

    #[test]
    fn a_program_shows_its_consts_and_copies() {
        let source =
            Source::from("const N = 4 * 2\nfn twice(comptime n: Int) -> Int { n * 2 }\nprint(twice(n: N))\n");
        let text = shown(&source, &wit(), false).unwrap();
        assert_eq!(
            text,
            "// :1: N\nconst N = 8\n\n// :2: twice for 8\nfn twice for 8(_n: Int) -> Int {\n    int(8) * 2\n}\n"
        );
        let json = shown(&source, &wit(), true).unwrap();
        assert_eq!(
            json.lines().next(),
            Some("{\"file\":\"\",\"line\":1,\"name\":\"N\",\"code\":\"const N = 8\"}")
        );
        let error = shown(&Source::from("let x: Str = 1\n"), &wit(), false).unwrap_err();
        assert!(error.contains("line 1"), "{error}");
    }

    #[test]
    fn a_component_shows_what_comptime_made_of_it() {
        let todo =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../components/todo.sq"))
                .unwrap();
        let source = Source::from(format!("{todo}\nconst MOST = 100 + 1\n"));
        let text = shown(&source, &wit(), false).unwrap();
        assert_eq!(text.lines().nth(1), Some("const MOST = 101"));
    }
}
