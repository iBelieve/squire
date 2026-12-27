//! What runs as a program is built: its `const`s and `comptime assert`s.
//!
//! ```text
//! const TABLE: List<U32> = (0..256).iter().map(entry).to_list()
//! const LOGO = embed_bytes("logo.bin")
//! comptime assert(TABLE[1] == 0x7707_3096, "the standard's table")
//! ```
//!
//! The checker sees that each holds only data and reads no global but other
//! constants (`lang/parser/consts.sq`), and that it is pure
//! (`lang/parser/promises.sq`), so the interpreter can
//! work them out before anything runs: [`work_out`] has it do so. The values
//! go into the program as it is built: compiled code holds them as data
//! (`lang/parser/constants.sq`), and the interpreter is given them, so the two
//! engines cannot differ on one. A failure is a build error, at its line.
//!
//! In the REPL, which builds nothing, a `const` runs when it is entered, as
//! a `let` does, and so does a `comptime assert`.

use crate::ast::{Block, Pos, StmtKind};
use crate::check::{Checker, wrong};
use crate::front::Problem;
use crate::front::wire::{Embedded, Unbuilt, UnbuiltReads};
use crate::value::Value;
use std::collections::HashMap;
use std::rc::Rc;

/// The values of a program's constants, by name.
pub type Constants = HashMap<Rc<str>, Value>;

/// What reads the file that `embed_bytes(path)` or `embed_text(path)` names,
/// called on `line` of the program's text: the bytes in it.
pub type Embed = dyn Fn(u32, &str) -> Result<Vec<u8>, String>;

/// The largest file a const can embed, 16 MiB, and the most items a string,
/// Bytes or list can hold as a program is built: a list takes 16 bytes for
/// each then, so with the language's own limit (`run_limits.sq`) a mistake
/// in one line could take all the memory of the computer that builds it.
pub const MAX_EMBED: usize = 16 << 20;

/// Work out the constants of `blocks`, which `checker` checked, and keep
/// them in the checker. `embed` reads the files the program embeds; without
/// it, embedding one fails.
pub fn build(checker: &mut Checker, blocks: &[&Block], embed: Option<Rc<Embed>>) -> Result<(), Problem> {
    work_out(checker, embed, false)?;
    let mut built = Constants::new();
    for stmt in blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|s| s.comptime)
    {
        if let StmtKind::Let(name, ..) = &stmt.kind
            && let Some(value) = checker.part.value(name)
        {
            built.insert(name.clone(), value);
        }
    }
    checker.built = Rc::new(built);
    Ok(())
}

/// Work them out, and run the `comptime assert`s, in order, up to the first
/// that fails. If `notes_ways`, it is for tests: what runs as the program is
/// built counts as tested.
pub(crate) fn work_out(checker: &Checker, embed: Option<Rc<Embed>>, notes_ways: bool) -> Result<(), Problem> {
    let mut files = Vec::new();
    loop {
        match checker.part.build(&files, notes_ways) {
            Ok(()) => return Ok(()),
            Err(Unbuilt::Wrong(problem)) => {
                return Err(wrong(Pos::new(problem.at.line, problem.at.col), problem.message));
            }
            // It starts anew with that file.
            Err(Unbuilt::Reads(UnbuiltReads { line, path })) => {
                let given = match &embed {
                    Some(embed) => embed(line, &path),
                    None => Err(format!(
                        "{path} cannot be read here: a const reads files as its package is built, by squire check, test or squire-mkimage"
                    )),
                };
                files.push(Embedded { line, path, given });
            }
        }
    }
}

/// An [`Embed`] that reads files from the folders of a program's files:
/// `starts` has the first line of each in the program's text, and its path.
/// A path is of a file in the folder of the file that embeds it, or in a
/// folder inside that: it cannot be absolute, nor have `..` in it.
pub fn files_embed(starts: Vec<(u32, String)>) -> Rc<Embed> {
    Rc::new(move |line: u32, name: &str| {
        let path = std::path::Path::new(name);
        let inside = path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if name.is_empty() || !inside {
            return Err(format!(
                "{name:?} is not a file beside this one: a const embeds a file in its own file's folder, or in a folder inside it, by a path like \"data/table.bin\""
            ));
        }
        let at = starts.partition_point(|(start, _)| *start <= line).max(1) - 1;
        let Some((_, file)) = starts.get(at) else {
            return Err(format!("{name} cannot be read: the program has no files"));
        };
        read(
            std::path::Path::new(file)
                .parent()
                .unwrap_or(std::path::Path::new("")),
            path,
        )
    })
}

/// Reads `path` in `folder`. A link that leads out of the folder is refused,
/// so a package cannot embed what is not its own.
#[cfg(not(target_arch = "wasm32"))]
fn read(folder: &std::path::Path, path: &std::path::Path) -> Result<Vec<u8>, String> {
    let full = folder.join(path);
    let reading = |e: std::io::Error| format!("reading {}: {e}", full.display());
    let folder = std::fs::canonicalize(if folder.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        folder
    })
    .map_err(reading)?;
    let real = std::fs::canonicalize(&full).map_err(reading)?;
    if !real.starts_with(&folder) {
        return Err(format!(
            "{} leads out of its folder, to {}: a const embeds only files in its own file's folder",
            full.display(),
            real.display()
        ));
    }
    let size = std::fs::metadata(&real)
        .map_err(|e| format!("reading {}: {e}", full.display()))?
        .len();
    if size > MAX_EMBED as u64 {
        return Err(format!(
            "{} has {size} bytes, more than a const can hold ({MAX_EMBED})",
            full.display()
        ));
    }
    std::fs::read(&real).map_err(reading)
}

/// The compiler in a component reads no files.
#[cfg(target_arch = "wasm32")]
fn read(folder: &std::path::Path, path: &std::path::Path) -> Result<Vec<u8>, String> {
    Err(format!(
        "{} cannot be read here: build a package that embeds files with squire-mkimage, which reads them",
        folder.join(path).display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::check_program;

    /// The code and message of each error in `source`.
    fn errors(source: &str) -> Vec<(&'static str, String)> {
        check_program(source)
            .into_iter()
            .map(|d| (d.code, d.message))
            .collect()
    }

    fn one_error(source: &str) -> String {
        let found = errors(source);
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert_eq!(found[0].0, "comptime", "{source}: {found:?}");
        found[0].1.clone()
    }

    #[test]
    fn a_const_is_worked_out_once() {
        let source = "fn sq(n: Int) -> Int { n * n }\nconst A = sq(12)\nconst B = A + 1\ncomptime assert(B == 145, \"b\")\nprint(B)\n";
        assert_eq!(errors(source), []);
        let (mut checker, prelude) = Checker::new();
        let program = checker.code(source, 1, None).unwrap();
        build(&mut checker, &[&prelude.block, &program.block], None).unwrap();
        assert_eq!(checker.built["B"], Value::Int(crate::types::Width::S64, 145));
        assert_eq!(checker.built.len(), 2);
    }

    #[test]
    fn a_const_only_works_with_values() {
        let why = one_error("fn f() -> Int {\n    print(\"x\")\n    1\n}\nconst A = f()\n");
        assert!(why.contains("calls f, which prints"), "{why}");
        let why = one_error("let L = 3\nfn g() -> Int { L }\nconst A = g()\n");
        assert!(
            why.contains("reads L, through g, which is set as the program starts"),
            "{why}"
        );
        let why = one_error("var V = 3\nconst A = V\n");
        assert!(why.contains("reads V"), "{why}");
        // Another const is there already.
        assert_eq!(errors("const A = 3\nconst B = A * 2\nprint(B)\n"), []);
    }

    #[test]
    fn a_const_holds_data() {
        for (source, part) in [
            ("const A = 0..3\n", "a range"),
            ("const F = fn(x: Int) { x }\n", "a function"),
            ("class C { var x: Int }\nconst A = C { x: 1 }\n", "the class C"),
            ("const M: Map<Int, Int> = Map()\n", "the class Map"),
        ] {
            let why = one_error(source);
            assert!(why.contains(part), "{source}: {why}");
        }
        let fine = "record P { x: Int }\nenum E { A, B(Int) }\nconst V = ([P { x: 1 }], [E.B(2)], Some(\"x\"), bytes(\"y\"))\nprint(V.0)\n";
        assert_eq!(errors(fine), []);
    }

    #[test]
    fn what_fails_as_it_is_built_is_an_error() {
        let why = one_error("comptime assert(1 == 2, \"one is two\")\n");
        assert_eq!(why, "comptime assert failed: one is two");
        let why = one_error(
            "fn spin() -> Int {\n    var n = 0\n    while n >= 0 { n += 1 }\n    n\n}\nconst A = spin()\n",
        );
        assert!(
            why.starts_with("const A cannot be worked out as the program is built: stopped after"),
            "{why}"
        );
        let why = one_error("const A = [1, 2][5]\n");
        assert!(why.starts_with("const A cannot be worked out"), "{why}");
    }

    /// A call given only comptime values that takes longer than a const may is left for the
    /// program to run (and see whether it ends); one that calls itself with a new value each
    /// time has no end of copies.
    #[test]
    fn calls_worked_out_at_build_have_limits() {
        let source = "fn spin(comptime n: Int) -> Int {\n    var i = 0\n    while i < n { i += 1 }\n    i\n}\nfn f() -> Int { spin(100000000) }\nprint(spin(3))\n";
        assert_eq!(errors(source), []);
        let found = errors("fn up(comptime n: Int) -> Int { up(n + 1) }\nfn f() -> Int { up(1) }\n");
        assert!(
            found[0].1.starts_with("up is called with more than 4096 values"),
            "{found:?}"
        );
    }

    #[test]
    fn a_const_is_no_longer_than_an_embedded_file() {
        let why = one_error("const A = list(0..16_777_217).len()\n");
        assert!(why.contains("at most 16777216 items"), "{why}");
    }

    #[test]
    fn only_a_const_embeds_a_file() {
        let why = one_error("let B = embed_bytes(\"x.bin\")\n");
        assert!(why.contains("so it goes in a const"), "{why}");
        let why = one_error("fn f() -> Str { embed_text(\"x.txt\") }\n");
        assert!(why.contains("so it goes in a const"), "{why}");
    }

    #[test]
    fn a_const_embeds_files_beside_its_own() {
        let dir = std::env::temp_dir().join(format!("squire-embed-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/a.bin"), [1, 2, 3]).unwrap();
        let file = dir.join("main.sq").display().to_string();
        let embed = files_embed(vec![(1, "other/lib.sq".into()), (10, file)]);
        assert_eq!(embed(12, "data/a.bin").unwrap(), [1, 2, 3]);
        // Line 3 is in the first file, whose folder has no data/a.bin.
        assert!(
            embed(3, "data/a.bin")
                .unwrap_err()
                .starts_with("reading other/data/a.bin")
        );
        for path in ["../main.sq", "/etc/passwd", "", "data/../data/a.bin"] {
            let why = embed(12, path).unwrap_err();
            assert!(why.contains("is not a file beside this one"), "{path}: {why}");
        }
        // A link out of the folder is refused; one inside it is read.
        #[cfg(unix)]
        {
            std::fs::write(dir.join("outside.txt"), "secret").unwrap();
            std::os::unix::fs::symlink(dir.join("outside.txt"), dir.join("data/out.txt")).unwrap();
            std::os::unix::fs::symlink(dir.join("data/a.bin"), dir.join("data/in.bin")).unwrap();
            let lib = dir.join("data/lib.sq").display().to_string();
            let embed = files_embed(vec![(1, lib)]);
            let why = embed(2, "out.txt").unwrap_err();
            assert!(why.contains("leads out of its folder"), "{why}");
            assert_eq!(embed(2, "in.bin").unwrap(), [1, 2, 3]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_const_is_defined_at_the_top_level() {
        let found = check_program("fn f() {\n    const X = 1\n}\n");
        assert_eq!(found.len(), 1);
        assert!(
            found[0].message.contains("a const is defined at the top level"),
            "{found:?}"
        );
        let found = check_program("comptime print(1)\n");
        assert_eq!(found[0].kind, crate::diag::Kind::Syntax, "{found:?}");
    }
}
