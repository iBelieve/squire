//! Squire files as components: a `.sq` file in the image becomes a
//! component of the WIT world its first line names, or, for a file that
//! starts with `use` lines, of the console app's world plus the
//! interfaces they name (see `lang::module`).
//! It is checked against the world, so a file that does not type-check
//! never makes an image, and compiled (`lang::compile::world_module`, by
//! way of `lang::wit`): the component is the file's own WebAssembly GC
//! code and the compiler's runtime, with no interpreter in it.

use std::fs;
use std::path::{Path, PathBuf};
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};

/// The component for the Squire file `file`, compiled, with the WIT files
/// in `wit_dir`.
pub fn compile(file: &Path, wit_dir: &Path) -> Result<Vec<u8>> {
    let source = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    lang::wit::component(&source, wit_dir).map_err(|e| Error::msg(format!("{}: {e}", file.display())))
}

/// In CI (`lang::diag::in_ci`), fail if the Squire file `file`, which
/// goes in the image as source (for the shell's `squire build`), has a
/// `todo()` in it, so none ships; a file compiled to a component is
/// refused by `lang::compile` itself.
pub fn refuse_todos(file: &Path, wit_dir: Option<&Path>) -> Result<()> {
    if !lang::diag::in_ci() {
        return Ok(());
    }
    let source = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    if let Some(line) = todos(&source, wit_dir).first() {
        bail!(
            "{}:{line}: {} (CI refuses it)",
            file.display(),
            lang::diag::TODO_MESSAGE
        );
    }
    Ok(())
}

/// The lines of the `todo()`s in the Squire file `source`: a program, or
/// a component's file if its WIT is in `wit_dir`.
fn todos(source: &str, wit_dir: Option<&Path>) -> Vec<u32> {
    let found = match (lang::module::header(source), wit_dir) {
        (Ok((lang::module::Header::Program, _)), _) => lang::diag::check_program(source),
        (Ok(_), Some(wit)) => lang::wit::diagnostics(source, wit).unwrap_or_default(),
        _ => Vec::new(),
    };
    found
        .iter()
        .filter(|d| d.code == "todo")
        .map(|d| d.line)
        .collect()
}

/// Write the WIT package of each package file among `files` that defines a
/// contract (an `interface` or `provide Name` block) to
/// `<wit_dir>/gen/NAMESPACE-NAME.wit`, or with `check`, fail if a file there is not
/// what would be written, or is generated for no package file of `files`.
pub fn wit(wit_dir: &Path, files: &[PathBuf], check: bool) -> Result<()> {
    wit_in(Path::new("."), wit_dir, files, check)
}

/// [`wit`], with the paths relative to `root` (and shown as given).
fn wit_in(root: &Path, wit_dir: &Path, files: &[PathBuf], check: bool) -> Result<()> {
    let wit_dir = &match root == Path::new(".") {
        true => wit_dir.to_path_buf(),
        false => root.join(wit_dir),
    };
    let gen_dir = wit_dir.join("gen");
    let mut wanted = Vec::new();
    for file in files {
        let source =
            fs::read_to_string(root.join(file)).with_context(|| format!("reading {}", file.display()))?;
        let at = |e: String| Error::msg(format!("{}: {e}", file.display()));
        let (header, _) = lang::module::header(&source).map_err(at)?;
        let lang::module::Header::Package(package, uses) = header else {
            continue;
        };
        let (resolve, _) = lang::wit::load_wits_for(&[wit_dir], Some(&package.name)).map_err(at)?;
        let shown = file.display().to_string();
        let made = lang::wit::package_file(&source, &shown, resolve, &package, &uses).map_err(at)?;
        // `squire:todo` -> `squire-todo.wit`: one file per package.
        let path = gen_dir.join(format!("{}.wit", package.name.replace(':', "-")));
        if let Some(wit) = made.wit {
            if let Some((_, _, other)) = wanted.iter().find(|(p, _, _)| *p == path) {
                bail!(
                    "{} and {other} are both in package {}: a package's contracts are in one file for now",
                    file.display(),
                    package.name
                );
            }
            wanted.push((path, wit, file.display().to_string()));
        }
    }
    let mut stale = Vec::new();
    for (path, text, _) in &wanted {
        if fs::read_to_string(path).ok().as_deref() == Some(text.as_str()) {
            continue;
        }
        match check {
            true => stale.push(format!("{} is out of date", path.display())),
            false => {
                fs::create_dir_all(&gen_dir).with_context(|| format!("making {}", gen_dir.display()))?;
                fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
                println!("wrote {}", path.display());
            }
        }
    }
    // Generated files no package file makes any more.
    if let Ok(entries) = fs::read_dir(&gen_dir) {
        for entry in entries {
            let path = entry?.path();
            if wanted.iter().any(|(p, _, _)| *p == path) {
                continue;
            }
            match check {
                true => stale.push(format!("{} is made by no package file", path.display())),
                false => {
                    fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
                    println!("removed {}", path.display());
                }
            }
        }
    }
    if !stale.is_empty() {
        bail!(
            "generated WIT is out of date:\n  {}\nrun tools/gen-wit.sh to write it again",
            stale.join("\n  ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lang::module::Module;

    fn repo() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
    }

    /// A todo() in a file placed as source is found (and refused in CI).
    #[test]
    fn todos_in_source_files_are_found() {
        let wit = repo().join("wit");
        assert_eq!(todos("fn f() -> Int {\n  todo()\n}\nprint(1)\n", Some(&wit)), [2]);
        assert_eq!(todos("print(1)\n", None), Vec::<u32>::new());
        let todo = fs::read_to_string(repo().join("components/todo.sq")).unwrap();
        assert_eq!(todos(&todo, Some(&wit)), Vec::<u32>::new());
        let unfinished = todo.replace("        Ok(list(items))\n", "        todo()\n");
        assert_ne!(unfinished, todo);
        assert_eq!(todos(&unfinished, Some(&wit)).len(), 1);
    }

    /// The Squire files in the repository, checked against their worlds
    /// and compiled, as `build` does.
    #[test]
    fn squire_files_check_against_their_worlds() {
        for file in [
            "components/todo.sq",
            "system/tests/todo-client.sq",
            "apps/hello.sq",
            "apps/spinner.sq",
            "apps/ping.sq",
            "components/pong.sq",
            "drivers/pl011.sq",
            "drivers/virtio-rng.sq",
            "drivers/virtio-net.sq",
            "drivers/virtio-blk.sq",
        ] {
            let source = fs::read_to_string(repo().join(file)).unwrap();
            let (_, _, desc, names) =
                lang::wit::world(&source, &repo().join("wit")).unwrap_or_else(|e| panic!("{file}: {e}"));
            Module::check(&desc).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(names.exports.len(), desc.exports.len());
            compile(&repo().join(file), &repo().join("wit")).unwrap_or_else(|e| panic!("{file}: {e:#}"));
        }
    }

    /// The Squire files in these folders of the repository.
    fn squire_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                squire_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "sq") {
                out.push(path);
            }
        }
    }

    /// The WIT in wit/gen is what the package files make: tools/gen-wit.sh
    /// writes it again.
    #[test]
    fn generated_wit_is_up_to_date() {
        let mut files = Vec::new();
        for dir in ["components", "apps", "drivers", "system"] {
            squire_files(&repo().join(dir), &mut files);
        }
        files.sort();
        // Paths as tools/gen-wit.sh gives them, for the files' headers.
        let root = repo().canonicalize().unwrap();
        let files: Vec<PathBuf> = files
            .iter()
            .map(|f| {
                f.canonicalize()
                    .unwrap()
                    .strip_prefix(&root)
                    .unwrap()
                    .to_path_buf()
            })
            .collect();
        wit_in(&root, Path::new("wit"), &files, true).unwrap();
    }

    /// Two files of one package would write one generated file.
    #[test]
    fn a_package_s_contracts_are_in_one_file() {
        let dir = std::env::temp_dir().join(format!("squire-wit-{}", std::process::id()));
        fs::create_dir_all(dir.join("wit")).unwrap();
        for wit in ["console.wit", "lifecycle.wit"] {
            fs::copy(repo().join("wit").join(wit), dir.join("wit").join(wit)).unwrap();
        }
        let file = "package test:one@0.1.0\nprovide P {\n    fn f() -> U32 { u32(1) }\n}\n";
        fs::write(dir.join("a.sq"), file).unwrap();
        fs::write(dir.join("b.sq"), file.replace("provide P", "provide Q")).unwrap();
        let files = [PathBuf::from("a.sq"), PathBuf::from("b.sq")];
        let err = wit_in(&dir, Path::new("wit"), &files, true)
            .unwrap_err()
            .to_string();
        fs::remove_dir_all(&dir).unwrap();
        assert!(err.contains("are both in package test:one"), "{err}");
    }

    /// Async functions are lifted and lowered without the async ABI: a
    /// Squire module's calls simply wait.
    #[test]
    fn async_imports_and_exports_are_called_plainly() {
        let source = "world squire:demo/beat\n\n\
            fn run(args: List<Str>) -> Result<Nil, Str> {\n\
                await Timer.wait_for(u64(args.len()))\n\
                Ok(nil)\n\
            }\n";
        let (_, _, desc, names) = lang::wit::world(source, &repo().join("wit")).unwrap();
        assert!(
            names
                .imports
                .contains(&("squire:clock/timer@0.1.0".to_string(), "wait-for".to_string()))
        );
        assert_eq!(names.exports, ["run"]);
        assert_eq!(desc.exports.len(), 1);
        lang::wit::component(source, &repo().join("wit")).unwrap();
    }
}
