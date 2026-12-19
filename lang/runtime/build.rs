//! The runtime gets the same big stack as the REPL component, for the
//! interpreter's recursion (`lang::interp::MAX_DEPTH`).

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg-cdylib=-zstack-size=8388608");
    }
}
