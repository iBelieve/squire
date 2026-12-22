use std::fmt::Write;

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let font = std::fs::read_to_string(format!("{dir}/font/spleen-8x16.bdf")).unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/font.rs"), glyphs(&font)).unwrap();
    println!("cargo:rerun-if-changed=font/spleen-8x16.bdf");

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

/// The glyphs of a BDF font as a Rust array of arrays, one byte for each row
/// of 8 pixels. The font has the printable ASCII characters, in order.
fn glyphs(bdf: &str) -> String {
    let mut array = String::from("[");
    for (i, glyph) in bdf.split("STARTCHAR ").skip(1).enumerate() {
        assert!(glyph.contains(&format!("\nENCODING {}\n", 0x20 + i)));
        let rows = glyph.split_once("BITMAP\n").unwrap().1;
        array.push('[');
        for row in rows.lines().take_while(|line| *line != "ENDCHAR") {
            write!(array, "0x{row},").unwrap();
        }
        array.push_str("],");
    }
    array + "]"
}
