fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bins=-T{dir}/linker.ld");
    // A position-independent executable, which boot.s relocates to where it was
    // loaded. The addresses to relocate are in read-only sections too
    // (`-z notext`): nothing is read-only yet when boot.s runs.
    for arg in ["-pie", "--no-dynamic-linker", "-znotext"] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=src/boot.s");
    println!("cargo:rerun-if-changed=src/vectors.s");
}
