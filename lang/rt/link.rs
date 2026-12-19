//! Building the runtime of compiled programs, for `build.rs`: compile
//! `fmt.rs` with `rustc`, assemble `rt.wat`, link the two into one core
//! module, and write it out in pieces the compiler can add its own code to
//! without parsing anything (`src/compile/module.rs`).
//!
//! The linked module's index spaces: the console's `print` is the only
//! import (function 0); then `rt.wat`'s functions, then `fmt.rs`'s. Types
//! and data segments likewise: `rt.wat`'s, then `fmt.rs`'s; globals too
//! (`fmt.rs`'s is its stack pointer). The memory and the table are
//! `fmt.rs`'s: `rt.wat` defines none. It exports the memory and
//! `cabi_realloc`, which the component model needs.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use wasm_encoder::reencode::{Error, Reencode};
use wasm_encoder::{
    CodeSection, DataCountSection, DataSection, ElementSection, EntityType, ExportKind, ExportSection,
    FunctionSection, GlobalSection, ImportSection, MemorySection, Module, TableSection, TagSection,
    TypeSection,
};
use wasmparser::{KnownCustom, Name, Parser, Payload};

type Result<T> = std::result::Result<T, String>;

/// Build the runtime in `out_dir`: `rt.N.bin` for each section `N` (its
/// items, without their count) and `rt.rs`, which names their counts and
/// the index of every named function, type, tag and data segment of
/// `rt.wat`.
pub fn build(rt_dir: &Path, out_dir: &Path) -> Result<()> {
    let fmt = compile_fmt(&rt_dir.join("fmt.rs"), out_dir)?;
    let wat = std::fs::read_to_string(rt_dir.join("rt.wat")).map_err(|e| e.to_string())?;
    let sort = std::fs::read_to_string(rt_dir.join("rt_sort.wat")).map_err(|e| e.to_string())?;
    let sorts: String = [
        ("int", "i64", "(i64.lt_s (local.get $x) (local.get $y))"),
        (
            "float",
            "f64",
            "(i64.lt_s (call $total_key (local.get $x)) (call $total_key (local.get $y)))",
        ),
        (
            "str",
            "(ref null $bytes)",
            "(i32.lt_s (call $str_cmp (local.get $x) (local.get $y)) (i32.const 0))",
        ),
    ]
    .iter()
    .map(|(name, val, less)| {
        sort.replace("{NAME}", name)
            .replace("{VAL}", val)
            .replace("{LESS}", less)
    })
    .collect();
    let marker = "  ;; @sorts";
    if !wat.contains(marker) {
        return Err("rt.wat has no @sorts marker".into());
    }
    let wat = wat.replace(marker, &format!("{sorts}\n{marker}"));
    let rt = wat::parse_str(&wat).map_err(|e| format!("rt.wat: {e}"))?;
    let linked = link(&rt, &fmt)?;
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
        .validate_all(&linked.module)
        .map_err(|e| format!("the linked runtime does not validate: {e}"))?;
    std::fs::write(out_dir.join("rt.wasm"), &linked.module).map_err(|e| e.to_string())?;
    write_pieces(&linked, out_dir)
}

/// Compile `fmt.rs` to a `wasm32` module with `rustc` alone.
fn compile_fmt(source: &Path, out_dir: &Path) -> Result<Vec<u8>> {
    let out = out_dir.join("fmt.wasm");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let status = Command::new(rustc)
        .args([
            "--edition=2024",
            "--crate-type=cdylib",
            "--target=wasm32-unknown-unknown",
            "-Copt-level=s",
            "-Cpanic=abort",
            "-Cstrip=symbols",
            "-Cdebuginfo=0",
            // A small stack: it formats numbers, nothing deep.
            "-Clink-arg=-zstack-size=65536",
            "-o",
        ])
        .arg(&out)
        .arg(source)
        // Cargo's flags for this crate's own target are not for this one.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()
        .map_err(|e| format!("running rustc: {e}"))?;
    if !status.success() {
        return Err(format!(
            "rustc failed to compile {} (is the wasm32-unknown-unknown target installed?)",
            source.display()
        ));
    }
    std::fs::read(&out).map_err(|e| e.to_string())
}

/// The linked runtime, and what its pieces are called.
struct Linked {
    module: Vec<u8>,
    /// Names of `rt.wat`'s things, by kind, with their linked indices.
    names: BTreeMap<&'static str, BTreeMap<String, u32>>,
    /// Names of `rt.wat`'s struct fields: type, field, name.
    fields: Vec<(u32, u32, String)>,
}

/// What each module brings, counted while linking.
#[derive(Default)]
struct Counts {
    types: u32,
    funcs: u32,
    func_imports: u32,
    globals: u32,
    datas: u32,
    tags: u32,
}

fn counts(module: &[u8]) -> Result<Counts> {
    let mut c = Counts::default();
    for payload in Parser::new(0).parse_all(module) {
        match payload.map_err(|e| e.to_string())? {
            Payload::TypeSection(s) => {
                for group in s {
                    c.types += group.map_err(|e| e.to_string())?.types().len() as u32;
                }
            }
            Payload::ImportSection(s) => {
                for import in s.into_imports() {
                    if let wasmparser::TypeRef::Func(_) = import.map_err(|e| e.to_string())?.ty {
                        c.func_imports += 1;
                    }
                }
            }
            Payload::FunctionSection(s) => c.funcs += s.count(),
            Payload::GlobalSection(s) => c.globals += s.count(),
            Payload::DataSection(s) => c.datas += s.count(),
            Payload::TagSection(s) => c.tags += s.count(),
            _ => {}
        }
    }
    Ok(c)
}

/// How `rt.wat`'s indices become the linked module's.
struct Wat<'a> {
    counts: &'a Counts,
    /// What each of its function imports resolves to.
    imports: Vec<u32>,
}

impl Reencode for Wat<'_> {
    type Error = String;

    fn function_index(&mut self, func: u32) -> std::result::Result<u32, Error<String>> {
        Ok(match self.imports.get(func as usize) {
            Some(&linked) => linked,
            None => 1 + func - self.counts.func_imports,
        })
    }
}

/// How `fmt.rs`'s indices become the linked module's.
struct Fmt<'a> {
    wat: &'a Counts,
}

impl Reencode for Fmt<'_> {
    type Error = String;

    fn type_index(&mut self, ty: u32) -> std::result::Result<u32, Error<String>> {
        Ok(self.wat.types + ty)
    }

    fn function_index(&mut self, func: u32) -> std::result::Result<u32, Error<String>> {
        Ok(1 + self.wat.funcs + func)
    }

    fn data_index(&mut self, data: u32) -> std::result::Result<u32, Error<String>> {
        Ok(self.wat.datas + data)
    }

    fn global_index(&mut self, global: u32) -> std::result::Result<u32, Error<String>> {
        Ok(self.wat.globals + global)
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn link(wat: &[u8], fmt: &[u8]) -> Result<Linked> {
    let wc = counts(wat)?;
    let fc = counts(fmt)?;
    if fc.func_imports != 0 {
        return Err("fmt.rs imports functions: it must not".into());
    }
    // fmt.rs's exports, by name, as linked function indices.
    let mut fmt_exports = BTreeMap::new();
    for payload in Parser::new(0).parse_all(fmt) {
        if let Payload::ExportSection(s) = payload.map_err(err)? {
            for export in s {
                let export = export.map_err(err)?;
                if export.kind == wasmparser::ExternalKind::Func {
                    fmt_exports.insert(export.name.to_string(), 1 + wc.funcs + export.index);
                }
            }
        }
    }

    let mut types = TypeSection::new();
    let mut imports = ImportSection::new();
    let mut functions = FunctionSection::new();
    let mut tables = TableSection::new();
    let mut memories = MemorySection::new();
    let mut tags = TagSection::new();
    let mut globals = GlobalSection::new();
    let mut exports = ExportSection::new();
    let mut elements = ElementSection::new();
    let mut code = CodeSection::new();
    let mut data = DataSection::new();
    let mut names: BTreeMap<&'static str, BTreeMap<String, u32>> = BTreeMap::new();
    let mut fields = Vec::new();

    // rt.wat: its imports resolve to fmt.rs, except the console's print.
    let mut wat_imports = Vec::new();
    for payload in Parser::new(0).parse_all(wat) {
        if let Payload::ImportSection(s) = payload.map_err(err)? {
            for import in s.into_imports() {
                let import = import.map_err(err)?;
                match (import.module, import.ty) {
                    ("fmt", wasmparser::TypeRef::Func(_)) => {
                        let Some(&index) = fmt_exports.get(import.name) else {
                            return Err(format!("fmt.rs exports no {}", import.name));
                        };
                        wat_imports.push(index);
                    }
                    ("fmt", wasmparser::TypeRef::Memory(_)) => {}
                    (module, wasmparser::TypeRef::Func(ty)) => {
                        if !wat_imports.is_empty() {
                            return Err("rt.wat's console import must come first".into());
                        }
                        imports.import(module, import.name, EntityType::Function(ty));
                        wat_imports.push(0);
                    }
                    (module, _) => return Err(format!("rt.wat imports {module} {}", import.name)),
                }
            }
        }
    }
    let mut w = Wat {
        counts: &wc,
        imports: wat_imports,
    };
    for payload in Parser::new(0).parse_all(wat) {
        match payload.map_err(err)? {
            Payload::TypeSection(s) => w.parse_type_section(&mut types, s).map_err(err)?,
            Payload::FunctionSection(s) => w.parse_function_section(&mut functions, s).map_err(err)?,
            Payload::TagSection(s) => w.parse_tag_section(&mut tags, s).map_err(err)?,
            Payload::GlobalSection(s) => w.parse_global_section(&mut globals, s).map_err(err)?,
            Payload::CodeSectionEntry(body) => w.parse_function_body(&mut code, body).map_err(err)?,
            Payload::DataSection(s) => w.parse_data_section(&mut data, s).map_err(err)?,
            Payload::TableSection(_) | Payload::MemorySection(_) | Payload::ElementSection(_) => {
                return Err("rt.wat may define no tables, memories or element segments".into());
            }
            Payload::CustomSection(c) => {
                if let KnownCustom::Name(reader) = c.as_known() {
                    for name in reader {
                        let (kind, map) = match name.map_err(err)? {
                            Name::Field(map) => {
                                for naming in map {
                                    let naming = naming.map_err(err)?;
                                    for field in naming.names {
                                        let field = field.map_err(err)?;
                                        fields.push((naming.index, field.index, field.name.to_string()));
                                    }
                                }
                                continue;
                            }
                            Name::Function(map) => ("func", map),
                            Name::Type(map) => ("ty", map),
                            Name::Tag(map) => ("tag", map),
                            Name::Data(map) => ("data", map),
                            Name::Global(map) => ("global", map),
                            _ => continue,
                        };
                        for naming in map {
                            let naming = naming.map_err(err)?;
                            let index = match kind {
                                "func" => w.function_index(naming.index).map_err(err)?,
                                _ => naming.index,
                            };
                            names
                                .entry(kind)
                                .or_default()
                                .insert(naming.name.to_string(), index);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // fmt.rs.
    let mut f = Fmt { wat: &wc };
    for payload in Parser::new(0).parse_all(fmt) {
        match payload.map_err(err)? {
            Payload::TypeSection(s) => f.parse_type_section(&mut types, s).map_err(err)?,
            Payload::FunctionSection(s) => f.parse_function_section(&mut functions, s).map_err(err)?,
            Payload::TableSection(s) => f.parse_table_section(&mut tables, s).map_err(err)?,
            Payload::MemorySection(s) => f.parse_memory_section(&mut memories, s).map_err(err)?,
            Payload::GlobalSection(s) => f.parse_global_section(&mut globals, s).map_err(err)?,
            Payload::ElementSection(s) => f.parse_element_section(&mut elements, s).map_err(err)?,
            Payload::CodeSectionEntry(body) => f.parse_function_body(&mut code, body).map_err(err)?,
            Payload::DataSection(s) => f.parse_data_section(&mut data, s).map_err(err)?,
            Payload::ExportSection(s) => {
                for export in s {
                    let export = export.map_err(err)?;
                    match (export.name, export.kind) {
                        ("memory", wasmparser::ExternalKind::Memory) => {
                            exports.export("memory", ExportKind::Memory, export.index);
                        }
                        ("cabi_realloc", wasmparser::ExternalKind::Func) => {
                            exports.export(
                                "cabi_realloc",
                                ExportKind::Func,
                                f.function_index(export.index).map_err(err)?,
                            );
                        }
                        _ => {}
                    }
                }
            }
            Payload::ImportSection(_) => return Err("fmt.rs imports something".into()),
            _ => {}
        }
    }
    let mut module = Module::new();
    module.section(&types);
    module.section(&imports);
    module.section(&functions);
    module.section(&tables);
    module.section(&memories);
    module.section(&tags);
    module.section(&globals);
    module.section(&exports);
    module.section(&elements);
    module.section(&DataCountSection {
        count: wc.datas + fc.datas,
    });
    module.section(&code);
    module.section(&data);

    let mut counts_names = BTreeMap::new();
    counts_names.insert("types".to_string(), wc.types + fc.types);
    counts_names.insert("funcs".to_string(), 1 + wc.funcs + fc.funcs);
    counts_names.insert("globals".to_string(), wc.globals + fc.globals);
    counts_names.insert("datas".to_string(), wc.datas + fc.datas);
    counts_names.insert("tags".to_string(), wc.tags);
    names.insert("count", counts_names);
    Ok(Linked {
        module: module.finish(),
        names,
        fields,
    })
}

/// Write each section's items (without their count) to `rt.N.bin`, and
/// `rt.rs` naming them.
fn write_pieces(linked: &Linked, out_dir: &Path) -> Result<()> {
    let mut rs = String::from("// Made by build.rs (rt/link.rs): the compiled programs' runtime.\n\n");
    rs.push_str("/// Each section of the runtime: its id, how many items, and the items.\n");
    rs.push_str("pub const SECTIONS: &[(u8, u32, &[u8])] = &[\n");
    for payload in Parser::new(0).parse_all(&linked.module) {
        let payload = payload.map_err(err)?;
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        if id == 0 {
            continue;
        }
        let bytes = &linked.module[range.start as usize..range.end as usize];
        // Each section starts with its count, except the data count
        // section, which is just one.
        let mut reader = wasmparser::BinaryReader::new(bytes, 0);
        let count = reader.read_var_u32().map_err(err)?;
        let items = if id == 12 {
            &[][..]
        } else {
            &bytes[reader.original_position() as usize..]
        };
        let file = format!("rt.{id}.bin");
        std::fs::write(out_dir.join(&file), items).map_err(err)?;
        let _ = writeln!(
            rs,
            "    ({id}, {count}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\"))),"
        );
    }
    rs.push_str("];\n");
    for (kind, names) in &linked.names {
        let _ = writeln!(
            rs,
            "\n#[allow(non_upper_case_globals, dead_code)]\npub mod {kind} {{"
        );
        for (name, index) in names {
            let name = name.trim_start_matches('$').replace(['.', '-'], "_");
            let _ = writeln!(rs, "    pub const {name}: u32 = {index};");
        }
        rs.push_str("}\n");
    }
    // The runtime's names, for the name section of every program: rt.wat's
    // functions, types and tags (fmt.rs's go unnamed).
    rs.push_str("\n/// The runtime's names, by index, for the name section.\npub mod names {\n");
    for (kind, konst) in [
        ("func", "FUNCS"),
        ("ty", "TYPES"),
        ("tag", "TAGS"),
        ("data", "DATAS"),
    ] {
        let mut by_index: Vec<(u32, &str)> = linked
            .names
            .get(kind)
            .into_iter()
            .flatten()
            .map(|(name, index)| (*index, name.trim_start_matches('$')))
            .collect();
        by_index.sort();
        by_index.dedup_by_key(|(index, _)| *index);
        let _ = writeln!(rs, "    pub const {konst}: &[(u32, &str)] = &[");
        for (index, name) in by_index {
            let _ = writeln!(rs, "        ({index}, {:?}),", format!("rt.{name}"));
        }
        rs.push_str("    ];\n");
    }
    let mut fields = linked.fields.clone();
    fields.sort();
    rs.push_str("    pub const FIELDS: &[(u32, u32, &str)] = &[\n");
    for (ty, field, name) in fields {
        let _ = writeln!(rs, "        ({ty}, {field}, {name:?}),");
    }
    rs.push_str("    ];\n}\n");
    std::fs::write(out_dir.join("rt.rs"), rs).map_err(err)
}
