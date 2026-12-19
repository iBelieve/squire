//! Squire files as components: a `.sq` file in the image becomes a
//! component of the WIT world its first line names (see `lang::module`).
//! It is checked against the world, so a file that does not type-check
//! never makes an image, and compiled (`lang::compile::world_module`, by
//! way of `lang::wit`): the component is the file's own WebAssembly GC
//! code and the compiler's runtime, with no interpreter in it.

use std::fs;
use std::path::Path;
use wasmtime::error::Context;
use wasmtime::{Error, Result};

/// The component for the Squire file `file`, compiled, with the WIT files
/// in `wit_dir`.
pub fn compile(file: &Path, wit_dir: &Path) -> Result<Vec<u8>> {
    let source = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    lang::wit::component(&source, wit_dir).map_err(|e| Error::msg(format!("{}: {e}", file.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lang::module::{Module, world_of};
    use lang::wit::{describe, load_wit};

    fn repo() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
    }

    /// The Squire files in the repository, checked against their worlds
    /// and compiled, as `build` does.
    #[test]
    fn squire_files_check_against_their_worlds() {
        let (resolve, packages) = load_wit(&repo().join("wit")).unwrap();
        for file in [
            "components/todo.sq",
            "system/tests/todo-client.sq",
            "apps/hello.sq",
            "apps/spinner.sq",
            "apps/ping.sq",
            "components/pong.sq",
        ] {
            let source = fs::read_to_string(repo().join(file)).unwrap();
            let (world, _) = world_of(&source).unwrap();
            let world = resolve.select_world(&packages, Some(world)).unwrap();
            let (desc, names) = describe(&resolve, world, source.clone()).unwrap();
            Module::check(&desc).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(names.exports.len(), desc.exports.len());
            compile(&repo().join(file), &repo().join("wit")).unwrap_or_else(|e| panic!("{file}: {e:#}"));
        }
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

    #[test]
    fn worlds_with_resources_are_described() {
        let (resolve, packages) = load_wit(&repo().join("wit")).unwrap();
        let world = resolve
            .select_world(&packages, Some("squire:ping/ping-app"))
            .unwrap();
        let (desc, _) = describe(&resolve, world, String::new()).unwrap();
        assert!(
            desc.types
                .iter()
                .any(|t| matches!(t, lang::abi::TypeDef::Resource { imported: true, .. })),
            "{:?}",
            desc.types
        );
    }
}
