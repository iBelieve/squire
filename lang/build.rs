//! Two things for the language component:
//!
//! - It gets a bigger stack than the default 1 MiB, for code that
//!   goes through deep syntax trees. Keep in step with `STACK_SIZE` in
//!   src/lib.rs.
//! - The runtime that compiled programs carry (`rt/`), and the component
//!   they go in: built here, on the host, so the language component holds
//!   them ready to copy and needs no WebAssembly parser, assembler or
//!   component encoder of its own. See `rt/link.rs` and `rt/template.rs`.
//!
//! And for the host tools, `LANG_BUILT_FROM`: a hash of what the compiler is
//! built from, which `src/front/host.rs` marks the code it keeps with.

#[path = "rt/link.rs"]
mod link;
#[path = "rt/template.rs"]
mod template;

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg-cdylib=-zstack-size=8388608");
    }
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("set by cargo"));
    for file in [
        "rt/fmt.rs",
        "rt/text.rs",
        "rt/rt.wat",
        "rt/rt_numbers.wat",
        "rt/link.rs",
        "rt/template.rs",
        "../wit/console.wit",
    ] {
        println!("cargo:rerun-if-changed={file}");
    }
    if let Err(e) = link::build(&dir.join("rt"), &out) {
        panic!("building the compiled programs' runtime: {e}");
    }
    if let Err(e) = template::build(&dir.join("../wit/console.wit"), &out) {
        panic!("building the compiled programs' component: {e}");
    }
    let mut hash = Sha256::new();
    for from in [
        "src",
        "rt",
        "parser",
        "schemas",
        "build.rs",
        "Cargo.toml",
        "../wit",
        "../crates/optional",
        "../tools/wiring",
        "../Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={from}");
        add(&dir.join(from), &mut hash);
    }
    let hash: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    println!("cargo:rustc-env=LANG_BUILT_FROM={hash}");
}

/// Add the names and contents of the files in `path`, or of that file, to `hash`.
fn add(path: &Path, hash: &mut Sha256) {
    if path.is_dir() {
        let mut inside: Vec<_> = std::fs::read_dir(path)
            .and_then(|entries| entries.map(|e| Ok(e?.path())).collect())
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        inside.sort();
        inside.iter().for_each(|file| add(file, hash));
        return;
    }
    let text = std::fs::read(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let name = path.file_name().expect("a file has a name");
    hash.update(name.as_encoded_bytes());
    hash.update((text.len() as u64).to_le_bytes());
    hash.update(text);
}
