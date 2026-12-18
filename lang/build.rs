//! The language component gets a bigger stack than the default 1 MiB, for
//! the interpreter's recursion (`interp::MAX_DEPTH`). Keep in step with
//! `STACK_SIZE` in src/lib.rs.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg-cdylib=-zstack-size=8388608");
    }
}
