//! The last step for a file's world: its imports. The compiler numbers
//! its functions after the runtime's, which imports one function (the
//! console's `print`), so a world's imports start as stand-ins defined
//! with the program's functions (`wit::stub`). This rewrites the module
//! so that each stand-in is the import it stands for, renumbering every
//! function: the world's imports first, in its order, then the rest.
//!
//! The runtime's `print` is the world's console import if it has one
//! (`print` prints there, as in the interpreter), or else a function that
//! does nothing.

use wasm_encoder::reencode::{Error, Reencode, RoundtripReencoder};
use wasm_encoder::{
    CodeSection, DataSection, ElementSection, EntityType, ExportSection, Function, FunctionSection,
    GlobalSection, ImportSection, MemorySection, Module, TableSection, TagSection, TypeSection,
};
use wasmparser::{Parser, Payload, TypeRef};

/// What becomes an import: for each of the world's imports, its core
/// module and name, and the stand-in for it; and which of them is the
/// console's `print`, if any.
pub struct Imports<'a> {
    pub names: &'a [(String, String)],
    pub stubs: &'a [u32],
    pub console: Option<usize>,
}

struct Remap(Vec<u32>);

impl Reencode for Remap {
    type Error = String;

    fn function_index(&mut self, func: u32) -> Result<u32, Error<String>> {
        self.0
            .get(func as usize)
            .copied()
            .ok_or_else(|| Error::UserError(format!("no function {func}")))
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// `module` with its stand-ins as imports (see the module docs).
pub fn link(module: &[u8], imports: &Imports) -> Result<Vec<u8>, String> {
    let payloads: Vec<Payload> = Parser::new(0)
        .parse_all(module)
        .collect::<Result<_, _>>()
        .map_err(err)?;
    // What the module has: its one imported function and the types of
    // its defined ones.
    let mut print_ty = None;
    let mut defined: Vec<u32> = Vec::new();
    for payload in &payloads {
        match payload {
            Payload::ImportSection(s) => {
                for import in s.clone().into_imports() {
                    let import = import.map_err(err)?;
                    match import.ty {
                        TypeRef::Func(ty) if print_ty.is_none() => print_ty = Some(ty),
                        TypeRef::Func(_) => return Err("the runtime imports two functions".into()),
                        _ => {}
                    }
                }
            }
            Payload::FunctionSection(s) => {
                for ty in s.clone() {
                    defined.push(ty.map_err(err)?);
                }
            }
            _ => {}
        }
    }
    let print_ty = print_ty.ok_or("the runtime imports no print")?;
    let is_stub = |old: u32| imports.stubs.contains(&old);
    // New indices: the world's imports, then the defined functions but the
    // stand-ins, then the runtime's `print` if it is not an import.
    let k = imports.names.len() as u32;
    let mut map = vec![0u32; 1 + defined.len()];
    let mut next = k;
    for (i, _) in defined.iter().enumerate() {
        let old = 1 + i as u32;
        if !is_stub(old) {
            map[old as usize] = next;
            next += 1;
        }
    }
    for (i, stub) in imports.stubs.iter().enumerate() {
        map[*stub as usize] = i as u32;
    }
    map[0] = match imports.console {
        Some(i) => i as u32,
        None => next,
    };
    let mut remap = Remap(map);

    let mut out = Module::new();
    let mut code = CodeSection::new();
    let mut entry = 0u32;
    for payload in &payloads {
        match payload {
            Payload::TypeSection(s) => {
                let mut section = TypeSection::new();
                RoundtripReencoder
                    .parse_type_section(&mut section, s.clone())
                    .map_err(err)?;
                out.section(&section);
            }
            Payload::ImportSection(s) => {
                let mut section = ImportSection::new();
                for (i, (module, name)) in imports.names.iter().enumerate() {
                    let ty = match imports.console {
                        Some(c) if c == i => print_ty,
                        _ => defined[imports.stubs[i] as usize - 1],
                    };
                    section.import(module, name, EntityType::Function(ty));
                }
                // The rest: the runtime's memory, if imported.
                for import in s.clone().into_imports() {
                    let import = import.map_err(err)?;
                    if !matches!(import.ty, TypeRef::Func(_)) {
                        section.import(
                            import.module,
                            import.name,
                            RoundtripReencoder.entity_type(import.ty).map_err(err)?,
                        );
                    }
                }
                out.section(&section);
            }
            Payload::FunctionSection(_) => {
                let mut section = FunctionSection::new();
                for (i, ty) in defined.iter().enumerate() {
                    if !is_stub(1 + i as u32) {
                        section.function(*ty);
                    }
                }
                if imports.console.is_none() {
                    section.function(print_ty);
                }
                out.section(&section);
            }
            Payload::TableSection(s) => {
                let mut section = TableSection::new();
                remap.parse_table_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::MemorySection(s) => {
                let mut section = MemorySection::new();
                remap.parse_memory_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::TagSection(s) => {
                let mut section = TagSection::new();
                remap.parse_tag_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::GlobalSection(s) => {
                let mut section = GlobalSection::new();
                remap.parse_global_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::ExportSection(s) => {
                let mut section = ExportSection::new();
                remap.parse_export_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::ElementSection(s) => {
                let mut section = ElementSection::new();
                remap
                    .parse_element_section(&mut section, s.clone())
                    .map_err(err)?;
                out.section(&section);
            }
            Payload::DataCountSection { count, .. } => {
                out.section(&wasm_encoder::DataCountSection { count: *count });
            }
            Payload::CodeSectionStart { .. } => {}
            Payload::CodeSectionEntry(body) => {
                entry += 1;
                if !is_stub(entry) {
                    remap.parse_function_body(&mut code, body.clone()).map_err(err)?;
                }
                if entry as usize == defined.len() {
                    if imports.console.is_none() {
                        // `print`, printing nowhere.
                        let mut f = Function::new([]);
                        f.instruction(&wasm_encoder::Instruction::End);
                        code.function(&f);
                    }
                    out.section(&code);
                }
            }
            Payload::DataSection(s) => {
                let mut section = DataSection::new();
                remap.parse_data_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::Version { .. } | Payload::End(_) | Payload::CustomSection(_) => {}
            other => {
                return Err(format!(
                    "a compiled module has a section this cannot link: {other:?}"
                ));
            }
        }
    }
    Ok(out.finish())
}
