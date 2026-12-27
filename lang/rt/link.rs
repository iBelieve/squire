//! Building the runtime of compiled programs, for `build.rs`: compile
//! `fmt.rs` with `rustc`, assemble `rt.wat`, link the two into one core
//! module, and write it out in pieces the compiler can add its own code to
//! without parsing anything (`lang/parser/module.sq`).
//!
//! The linked module's index spaces: the console's `print` is the only
//! import (function 0); then `rt.wat`'s functions, then `fmt.rs`'s. Types
//! and data segments likewise: `rt.wat`'s, then `fmt.rs`'s; globals too
//! (`fmt.rs`'s is its stack pointer). The memory is `fmt.rs`'s: `rt.wat`
//! defines none, and exports it, which the component model needs. There is no
//! table: the compiler adds the program's. It also exports `cabi_realloc`, as
//! it numbers the functions.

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
    let marker = "  ;; @numbers";
    if !wat.contains(marker) {
        return Err("rt.wat has no @numbers marker".into());
    }
    let numbers = std::fs::read_to_string(rt_dir.join("rt_numbers.wat")).map_err(|e| e.to_string())?;
    let numbers = numbers_wat(&numbers)?;
    let wat = wat.replace(marker, &format!("{numbers}\n{marker}"));
    let rt = wat::parse_str(&wat).map_err(|e| format!("rt.wat: {e}"))?;
    let linked = link(&rt, &fmt)?;
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
        .validate_all(&linked.module)
        .map_err(|e| format!("the linked runtime does not validate: {e}"))?;
    std::fs::write(out_dir.join("rt.wasm"), &linked.module).map_err(|e| e.to_string())?;
    write_pieces(&linked, out_dir)
}

/// The functions `rt_numbers.wat` has the templates of.
fn numbers_wat(template: &str) -> Result<String> {
    let (head, rest) = template
        .split_once("  ;; @copy\n")
        .ok_or("rt_numbers.wat has no @copy")?;
    let (copy, widen) = rest
        .split_once("  ;; @widen\n")
        .ok_or("rt_numbers.wat has no @widen")?;
    let mut out = head.to_string();
    for (name, size, load, store, get) in [
        (
            "16",
            "2",
            "i32.load16_u align=1",
            "i32.store16 align=1",
            "array.get_u",
        ),
        ("32", "4", "i32.load align=1", "i32.store align=1", "array.get"),
        ("int", "8", "i64.load align=1", "i64.store align=1", "array.get"),
        ("float", "8", "f64.load align=1", "f64.store align=1", "array.get"),
    ] {
        out += &copy
            .replace("{NAME}", name)
            .replace("{SIZE}", size)
            .replace("{LOAD}", load)
            .replace("{STORE}", store)
            .replace("{GET}", get);
    }
    let array = |bits: u32| match bits {
        8 => "$bytes",
        16 => "$arr_16",
        32 => "$arr_32",
        _ => "$arr_int",
    };
    for sign in ["u", "s"] {
        for (from, to) in [(8, 16), (8, 32), (8, 64), (16, 32), (16, 64), (32, 64)] {
            // Each half of the vector widened, then each half of those.
            let mut parts = vec!["(local.get $v)".to_string()];
            let mut bits = from;
            while bits < to {
                let (small, big) = ((bits, 128 / bits), (bits * 2, 64 / bits));
                parts = parts
                    .iter()
                    .flat_map(|part| {
                        ["low", "high"].map(|half| {
                            format!(
                                "(i{}x{}.extend_{half}_i{}x{}_{sign} {part})",
                                big.0, big.1, small.0, small.1
                            )
                        })
                    })
                    .collect();
                bits *= 2;
            }
            let stores: Vec<String> = parts
                .iter()
                .enumerate()
                .map(|(n, part)| {
                    format!(
                        "          (v128.store (type {}) offset={} align=1 (local.get $out) (i32.mul (local.get $i) (i32.const {})) {part})",
                        array(to),
                        n * 16,
                        to / 8,
                    )
                })
                .collect();
            let packed = if from < 32 {
                format!("_{sign}")
            } else {
                String::new()
            };
            let mut item = format!(
                "(array.get{packed} {} (local.get $s) (local.get $i))",
                array(from)
            );
            if to == 64 {
                item = format!("(i64.extend_i32_{sign} {item})");
            }
            out += &widen
                .replace("{NAME}", &format!("{sign}{from}_{to}"))
                .replace("{FROM}", array(from))
                .replace("{TO}", array(to))
                .replace("{FROM_SIZE}", &(from / 8).to_string())
                .replace("{EACH}", &(128 / from).to_string())
                .replace("{STORES}", &stores.join("\n"))
                .replace("{ITEM}", &item);
        }
    }
    Ok(out)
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
        // A panic says where in the source it is: the same wherever that is,
        // so that a program compiles to the same bytes everywhere.
        .arg(format!(
            "--remap-path-prefix={}=lang/rt",
            source.parent().unwrap_or(Path::new("")).display()
        ))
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
            // It is empty: no function is a value there ([`write_out`] checks it). The table of
            // a module is the program's.
            Payload::TableSection(_) => {}
            Payload::MemorySection(s) => f.parse_memory_section(&mut memories, s).map_err(err)?,
            Payload::GlobalSection(s) => f.parse_global_section(&mut globals, s).map_err(err)?,
            Payload::ElementSection(s) => f.parse_element_section(&mut elements, s).map_err(err)?,
            Payload::CodeSectionEntry(body) => f.parse_function_body(&mut code, body).map_err(err)?,
            Payload::DataSection(s) => f.parse_data_section(&mut data, s).map_err(err)?,
            Payload::ExportSection(s) => {
                for export in s {
                    let export = export.map_err(err)?;
                    if export.name == "memory" {
                        exports.export("memory", ExportKind::Memory, export.index);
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
    // Empty, for the compiler to add to, as it does to the other sections.
    module.section(&TableSection::new());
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
    write_uses(&linked.module, &mut rs)?;
    rs.push_str(
        "\n/// How many of each it has.\n#[allow(non_upper_case_globals, dead_code)]\npub mod count {\n",
    );
    for (name, count) in linked.names.get("count").into_iter().flatten() {
        let _ = writeln!(rs, "    pub const {name}: u32 = {count};");
    }
    rs.push_str("}\n");
    rs.push_str(
        "\n/// Its numbers by name, for the code generator (`lang/parser/builder.sq`).\npub mod by_name {\n",
    );
    for (kind, konst) in [
        ("func", "FUNCS"),
        ("ty", "TYPES"),
        ("global", "GLOBALS"),
        ("tag", "TAGS"),
    ] {
        let _ = writeln!(rs, "    pub const {konst}: &[(&str, u32)] = &[");
        for (name, index) in linked.names.get(kind).into_iter().flatten() {
            let name = name.trim_start_matches('$').replace(['.', '-'], "_");
            let _ = writeln!(rs, "        ({name:?}, {index}),");
        }
        rs.push_str("    ];\n");
    }
    rs.push_str("}\n");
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

/// What the compiler needs to leave out what a program never uses, and to
/// number what it keeps (`lang/parser/module.sq`): each function's type,
/// where its code is and where that names functions, the data segments it
/// uses, and where each data segment is.
fn write_uses(module: &[u8], rs: &mut String) -> Result<()> {
    use wasmparser::{DataKind, ExternalKind, Operator as O};
    let mut types = Vec::new();
    let mut code = Vec::new();
    let mut datas = Vec::new();
    let mut code_start = 0;
    let mut data_start = 0;
    for payload in Parser::new(0).parse_all(module) {
        match payload.map_err(err)? {
            Payload::ImportSection(s) => {
                let mut imports = s.into_imports();
                let print = imports.next().ok_or("the runtime does not import print")?;
                let wasmparser::TypeRef::Func(ty) = print.map_err(err)?.ty else {
                    return Err("the runtime's import is not a function".into());
                };
                if imports.next().is_some() {
                    return Err("the runtime imports more than print".into());
                }
                let _ = writeln!(
                    rs,
                    "\n/// The type of `print`.\npub const PRINT_TYPE: u32 = {ty};"
                );
            }
            Payload::FunctionSection(s) => {
                for ty in s {
                    types.push(ty.map_err(err)?);
                }
            }
            // The compiler numbers the functions that code names, and no
            // others.
            Payload::ExportSection(s) => {
                for export in s {
                    if export.map_err(err)?.kind == ExternalKind::Func {
                        return Err("the runtime exports a function".into());
                    }
                }
            }
            Payload::StartSection { .. } => return Err("the runtime has a start function".into()),
            Payload::GlobalSection(s) => {
                for global in s {
                    names_no_function(global.map_err(err)?.init_expr)?;
                }
            }
            Payload::TableSection(s) => {
                for table in s {
                    if let wasmparser::TableInit::Expr(e) = table.map_err(err)?.init {
                        names_no_function(e)?;
                    }
                }
            }
            Payload::ElementSection(s) if s.count() > 0 => {
                return Err(
                    "the runtime has functions in a table (fmt.rs uses a function as a value)".into(),
                );
            }
            Payload::CodeSectionStart { unchecked_range, .. } => {
                let range = unchecked_range.start as usize..unchecked_range.end as usize;
                let mut reader = wasmparser::BinaryReader::new(&module[range.clone()], range.start as u64);
                reader.read_var_u32().map_err(err)?;
                code_start = reader.original_position() as usize;
            }
            Payload::CodeSectionEntry(body) => {
                let range = body.range().start as usize..body.range().end as usize;
                let (mut funcs, mut data) = (Vec::new(), Vec::new());
                let mut ops = body.get_operators_reader().map_err(err)?;
                while !ops.eof() {
                    let at = ops.original_position() as usize - range.start;
                    match ops.read().map_err(err)? {
                        // The index comes after the instruction's one byte.
                        O::Call { .. } | O::ReturnCall { .. } | O::RefFunc { .. } => funcs.push(at + 1),
                        O::MemoryInit { data_index, .. }
                        | O::DataDrop { data_index }
                        | O::ArrayNewData {
                            array_data_index: data_index,
                            ..
                        }
                        | O::ArrayInitData {
                            array_data_index: data_index,
                            ..
                        } => data.push(data_index),
                        _ => {}
                    }
                }
                data.sort_unstable();
                data.dedup();
                code.push((range, funcs, data));
            }
            Payload::DataSection(s) => {
                let range = s.range().start as usize..s.range().end as usize;
                let mut reader = wasmparser::BinaryReader::new(&module[range.clone()], range.start as u64);
                reader.read_var_u32().map_err(err)?;
                data_start = reader.original_position() as usize;
                for data in s {
                    let data = data.map_err(err)?;
                    datas.push((
                        data.range.start as usize,
                        data.range.end as usize,
                        matches!(data.kind, DataKind::Passive),
                    ));
                }
            }
            _ => {}
        }
    }
    rs.push_str("\n/// Each function the runtime defines.\npub const FUNCS: &[Func] = &[\n");
    for (ty, (range, funcs, datas)) in types.iter().zip(&code) {
        let _ = writeln!(
            rs,
            "    Func {{ ty: {ty}, start: {}, end: {}, funcs: &{funcs:?}, datas: &{datas:?} }},",
            range.start - code_start,
            range.end - code_start
        );
    }
    rs.push_str("];\n");
    let _ = writeln!(
        rs,
        "\n/// Each data segment: where it is in the data section's items, and\n/// whether it is passive (kept only if used)."
    );
    rs.push_str("pub const DATA: &[(usize, usize, bool)] = &[\n");
    for (start, end, passive) in &datas {
        let _ = writeln!(
            rs,
            "    ({}, {}, {passive}),",
            start - data_start,
            end - data_start
        );
    }
    rs.push_str("];\n");
    Ok(())
}

fn names_no_function(e: wasmparser::ConstExpr) -> Result<()> {
    let mut ops = e.get_operators_reader();
    while !ops.eof() {
        if let wasmparser::Operator::RefFunc { .. } = ops.read().map_err(err)? {
            return Err("the runtime names a function outside its code".into());
        }
    }
    Ok(())
}
