//! The component a compiled program goes in, for `build.rs`: everything
//! but the program's core module, which the compiler puts in its place
//! (`src/compile/mod.rs`, `component_from`).
//!
//! `wit-component` wraps a stand-in module that imports and exports what
//! every compiled program does (the console's `print`; `run`, `memory`
//! and `cabi_realloc`) in the `squire:console/app` world. What it makes
//! around the module depends only on those names and types, so the bytes
//! before and after the stand-in are the same for every program.

use std::path::Path;
use wasmparser::{Parser, Payload};

/// The stand-in: the imports and exports of a compiled program.
const STAND_IN: &str = r#"
(module
  (import "squire:console/console@0.1.0" "print" (func (param i32 i32)))
  (memory (export "memory") 1)
  (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32) unreachable)
  (func (export "run") (param i32 i32) (result i32) unreachable))
"#;

/// Write `component.before.bin` and `component.after.bin`: the component's
/// bytes before and after the stand-in's module section.
pub fn build(wit: &Path, out_dir: &Path) -> Result<(), String> {
    let mut resolve = wit_parser::Resolve::default();
    let package = resolve
        .push_path(wit)
        .map_err(|e| format!("{}: {e:#}", wit.display()))?
        .0;
    let world = resolve
        .select_world(&[package], Some("app"))
        .map_err(|e| format!("{e:#}"))?;
    let mut module = wat::parse_str(STAND_IN).map_err(|e| e.to_string())?;
    wit_component::embed_component_metadata(
        &mut module,
        &resolve,
        world,
        wit_component::StringEncoding::UTF8,
        false,
    )
    .map_err(|e| format!("{e:#}"))?;
    let component = wit_component::ComponentEncoder::default()
        .module(&module)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| format!("{e:#}"))?;

    // The top-level core module section holding the stand-in: the one
    // that exports `run`.
    let mut found = None;
    for payload in Parser::new(0).parse_all(&component) {
        if let Payload::ModuleSection { unchecked_range, .. } = payload.map_err(|e| e.to_string())? {
            let range = unchecked_range.start as usize..unchecked_range.end as usize;
            if exports_run(&component[range.clone()])? {
                if found.is_some() {
                    return Err("two modules export run".into());
                }
                found = Some(range);
            }
        }
    }
    let range = found.ok_or("no module exports run")?;
    // The section's id and size come before the module's bytes.
    let mut start = range.start - 1;
    while component[start] != 0x01 || !size_ends_at(&component, start + 1, range.start, range.len()) {
        start -= 1;
    }
    std::fs::write(out_dir.join("component.before.bin"), &component[..start]).map_err(|e| e.to_string())?;
    std::fs::write(out_dir.join("component.after.bin"), &component[range.end..])
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn exports_run(module: &[u8]) -> Result<bool, String> {
    for payload in Parser::new(0).parse_all(module) {
        if let Payload::ExportSection(s) = payload.map_err(|e| e.to_string())? {
            for export in s {
                if export.map_err(|e| e.to_string())?.name == "run" {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Whether the bytes from `at` to `end` are the LEB128 encoding of `len`.
fn size_ends_at(bytes: &[u8], at: usize, end: usize, len: usize) -> bool {
    let mut value = 0usize;
    let mut shift = 0;
    let mut i = at;
    while i < end {
        value |= usize::from(bytes[i] & 0x7f) << shift;
        shift += 7;
        if bytes[i] & 0x80 == 0 {
            return i + 1 == end && value == len;
        }
        i += 1;
    }
    false
}
