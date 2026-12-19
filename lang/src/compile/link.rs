//! The last steps of compiling: a file's world's imports ([`link`]), and
//! leaving out what a module never uses ([`prune`]).
//!
//! A world's imports: the compiler numbers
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

/// What `prune` keeps: each function's and data segment's new index, or
/// `None` if nothing reaches it.
struct Kept {
    funcs: Vec<Option<u32>>,
    datas: Vec<Option<u32>>,
}

impl Reencode for Kept {
    type Error = String;

    fn function_index(&mut self, func: u32) -> Result<u32, Error<String>> {
        self.funcs
            .get(func as usize)
            .copied()
            .flatten()
            .ok_or_else(|| Error::UserError(format!("function {func} was left out but is used")))
    }

    fn data_index(&mut self, data: u32) -> Result<u32, Error<String>> {
        self.datas
            .get(data as usize)
            .copied()
            .flatten()
            .ok_or_else(|| Error::UserError(format!("data segment {data} was left out but is used")))
    }
}

/// The functions and passive data segments `ops` names.
fn uses(
    mut ops: wasmparser::OperatorsReader,
    funcs: &mut Vec<u32>,
    datas: &mut Vec<u32>,
) -> Result<(), String> {
    use wasmparser::Operator as O;
    while !ops.eof() {
        match ops.read().map_err(err)? {
            O::Call { function_index } | O::ReturnCall { function_index } | O::RefFunc { function_index } => {
                funcs.push(function_index);
            }
            O::MemoryInit { data_index, .. }
            | O::DataDrop { data_index }
            | O::ArrayNewData {
                array_data_index: data_index,
                ..
            }
            | O::ArrayInitData {
                array_data_index: data_index,
                ..
            } => datas.push(data_index),
            _ => {}
        }
    }
    Ok(())
}

/// `module` without the functions and passive data segments that nothing
/// it exports or starts can reach: every program carries the whole
/// runtime, and most use a little of it (printing a string needs no
/// float printer). Imports, types, globals and active segments stay.
pub fn prune(module: &[u8]) -> Result<Vec<u8>, String> {
    let payloads: Vec<Payload> = Parser::new(0)
        .parse_all(module)
        .collect::<Result<_, _>>()
        .map_err(err)?;
    let mut imported = 0;
    let mut bodies = Vec::new();
    let mut passive = Vec::new();
    // Functions reached, from the roots: what is exported, started, in a
    // table or a global.
    let mut funcs = Vec::new();
    let mut datas = Vec::new();
    for payload in &payloads {
        match payload {
            Payload::ImportSection(s) => {
                for import in s.clone().into_imports() {
                    if matches!(import.map_err(err)?.ty, TypeRef::Func(_)) {
                        imported += 1;
                    }
                }
            }
            Payload::TableSection(s) => {
                for table in s.clone() {
                    if let wasmparser::TableInit::Expr(e) = table.map_err(err)?.init {
                        uses(e.get_operators_reader(), &mut funcs, &mut datas)?;
                    }
                }
            }
            Payload::GlobalSection(s) => {
                for global in s.clone() {
                    uses(
                        global.map_err(err)?.init_expr.get_operators_reader(),
                        &mut funcs,
                        &mut datas,
                    )?;
                }
            }
            Payload::ExportSection(s) => {
                for export in s.clone() {
                    let export = export.map_err(err)?;
                    if export.kind == wasmparser::ExternalKind::Func {
                        funcs.push(export.index);
                    }
                }
            }
            Payload::StartSection { func, .. } => funcs.push(*func),
            Payload::ElementSection(s) => {
                for element in s.clone() {
                    let element = element.map_err(err)?;
                    // A declared segment only allows `ref.func`: the
                    // functions it names are reached where that is.
                    if matches!(element.kind, wasmparser::ElementKind::Declared) {
                        continue;
                    }
                    match element.items {
                        wasmparser::ElementItems::Functions(f) => {
                            for func in f {
                                funcs.push(func.map_err(err)?);
                            }
                        }
                        wasmparser::ElementItems::Expressions(_, e) => {
                            for expr in e {
                                uses(expr.map_err(err)?.get_operators_reader(), &mut funcs, &mut datas)?;
                            }
                        }
                    }
                }
            }
            Payload::DataSection(s) => {
                for data in s.clone() {
                    passive.push(matches!(data.map_err(err)?.kind, wasmparser::DataKind::Passive));
                }
            }
            Payload::CodeSectionEntry(body) => bodies.push(body.clone()),
            _ => {}
        }
    }
    let total = imported + bodies.len();
    let mut live = vec![false; total];
    let mut live_data: Vec<bool> = passive.iter().map(|p| !p).collect();
    while let Some(func) = funcs.pop() {
        let func = func as usize;
        match live.get(func) {
            Some(false) => live[func] = true,
            Some(true) => continue,
            None => return Err(format!("no function {func}")),
        }
        if let Some(body) = func.checked_sub(imported).and_then(|i| bodies.get(i)) {
            uses(body.get_operators_reader().map_err(err)?, &mut funcs, &mut datas)?;
        }
        for data in datas.drain(..) {
            *live_data
                .get_mut(data as usize)
                .ok_or_else(|| format!("no data segment {data}"))? = true;
        }
    }
    // Imports stay, whether used or not: they are the world's.
    live[..imported].fill(true);
    let number = |live: &[bool]| {
        let mut next = 0;
        live.iter()
            .map(|&l| {
                l.then(|| {
                    next += 1;
                    next - 1
                })
            })
            .collect::<Vec<_>>()
    };
    let mut kept = Kept {
        funcs: number(&live),
        datas: number(&live_data),
    };

    let mut out = Module::new();
    let mut code = CodeSection::new();
    let mut entry = 0;
    for payload in &payloads {
        match payload {
            Payload::TypeSection(s) => {
                let mut section = TypeSection::new();
                kept.parse_type_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::ImportSection(s) => {
                let mut section = ImportSection::new();
                kept.parse_import_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::FunctionSection(s) => {
                let mut section = FunctionSection::new();
                for (i, ty) in s.clone().into_iter().enumerate() {
                    let ty = ty.map_err(err)?;
                    if live[imported + i] {
                        section.function(kept.type_index(ty).map_err(err)?);
                    }
                }
                out.section(&section);
            }
            Payload::TableSection(s) => {
                let mut section = TableSection::new();
                kept.parse_table_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::MemorySection(s) => {
                let mut section = MemorySection::new();
                kept.parse_memory_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::TagSection(s) => {
                let mut section = TagSection::new();
                kept.parse_tag_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::GlobalSection(s) => {
                let mut section = GlobalSection::new();
                kept.parse_global_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::ExportSection(s) => {
                let mut section = ExportSection::new();
                kept.parse_export_section(&mut section, s.clone()).map_err(err)?;
                out.section(&section);
            }
            Payload::StartSection { func, .. } => {
                out.section(&wasm_encoder::StartSection {
                    function_index: kept.function_index(*func).map_err(err)?,
                });
            }
            Payload::ElementSection(s) => {
                let mut section = ElementSection::new();
                for element in s.clone() {
                    let element = element.map_err(err)?;
                    match (&element.kind, &element.items) {
                        (wasmparser::ElementKind::Declared, wasmparser::ElementItems::Functions(f)) => {
                            let mut funcs = Vec::new();
                            for func in f.clone() {
                                let func = func.map_err(err)?;
                                if live.get(func as usize).copied().unwrap_or(false) {
                                    funcs.push(kept.function_index(func).map_err(err)?);
                                }
                            }
                            if !funcs.is_empty() {
                                section.declared(wasm_encoder::Elements::Functions(funcs.into()));
                            }
                        }
                        _ => kept.parse_element(&mut section, element).map_err(err)?,
                    }
                }
                out.section(&section);
            }
            Payload::DataCountSection { .. } => {
                let count = kept.datas.iter().flatten().count() as u32;
                out.section(&wasm_encoder::DataCountSection { count });
            }
            Payload::CodeSectionStart { .. } => {}
            Payload::CodeSectionEntry(body) => {
                if live[imported + entry] {
                    kept.parse_function_body(&mut code, body.clone()).map_err(err)?;
                }
                entry += 1;
                if entry == bodies.len() {
                    out.section(&code);
                }
            }
            Payload::DataSection(s) => {
                let mut section = DataSection::new();
                for (i, data) in s.clone().into_iter().enumerate() {
                    if live_data[i] {
                        kept.parse_data(&mut section, data.map_err(err)?).map_err(err)?;
                    }
                }
                out.section(&section);
            }
            Payload::Version { .. } | Payload::End(_) | Payload::CustomSection(_) => {}
            other => {
                return Err(format!(
                    "a compiled module has a section this cannot prune: {other:?}"
                ));
            }
        }
    }
    Ok(out.finish())
}
