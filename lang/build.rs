//! Two things for the language component:
//!
//! - It gets a bigger stack than the default 1 MiB, for the interpreter's
//!   recursion (`interp::MAX_DEPTH`). Keep in step with `STACK_SIZE` in
//!   src/lib.rs.
//! - The runtime that compiled programs carry (`rt/`), and the component
//!   they go in: built here, on the host, so the language component holds
//!   them ready to copy and needs no WebAssembly parser, assembler or
//!   component encoder of its own. See `rt/link.rs` and `rt/template.rs`.

#[path = "rt/link.rs"]
mod link;
#[path = "rt/template.rs"]
mod template;

use std::path::PathBuf;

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
        "rt/rt_sort.wat",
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
}
