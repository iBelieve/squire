//! Squire files as components: a `.sq` file in the image becomes a
//! component of the WIT world its first line names (see `lang::module`).
//!
//! The component is the Squire interpreter's core module
//! (`lang/runtime`, built for WebAssembly) with the file packed in: this
//! turns the world into a `lang::module::Descriptor` and checks the file
//! against it, so a file that does not type-check never makes an image;
//! then it rewrites the core module, adding
//!
//! - the descriptor, as a passive data segment that `descriptor_read`
//!   copies out (`descriptor_len` gives its length);
//! - an import for each function the world imports, and `call`, which
//!   calls one of them with its core parameters taken from the runtime's
//!   slots, and puts its result in slot 0;
//! - an export for each function the world exports, named as
//!   `wit-component` expects (`squire:todo/todos@0.1.0#add`), which puts
//!   its core parameters in the slots, calls `squire_export` with its
//!   index and returns slot 0; and its post-return function, which calls
//!   `squire_post`.
//!
//! The runtime's three `squire:module` imports become those functions, so
//! the module imports only what the world does. Then the world goes in as
//! a `component-type` section and `wit-component` makes the component, as
//! for any other core module. All of this is packaging, not compilation:
//! the device compiles the component like any other.

use lang::abi::{Abi, AbiType, Core, TypeDef};
use lang::module::{Descriptor, Func, Module, type_name, value_name, world_of};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use wasm_encoder::reencode::{Reencode, RoundtripReencoder};
use wasm_encoder::{
    CodeSection, DataCountSection, DataSection, ElementSection, EntityType, ExportKind, ExportSection,
    Function, FunctionSection, GlobalSection, ImportSection, Instruction, MemArg, MemorySection,
    StartSection, TableSection, TypeSection, ValType,
};
use wasmparser::{Payload, TypeRef};
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};
use wit_component::StringEncoding;
use wit_parser::{FunctionKind, Resolve, Type, TypeDefKind, TypeId, WorldItem, WorldKey};

/// The runtime's imports that this replaces.
const RUNTIME_MODULE: &str = "squire:module";

/// The component for the Squire file `file`, made with the runtime core
/// module `runtime` and the WIT files in `wit_dir`.
pub fn componentize(file: &Path, runtime: &Path, wit_dir: &Path) -> Result<Vec<u8>> {
    let source = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let (world_name, _) = world_of(&source).map_err(|e| Error::msg(format!("{}: {e}", file.display())))?;
    let world_name = world_name.to_string();
    let resolve_and_world = || -> Result<(Resolve, wit_parser::WorldId)> {
        let (resolve, packages) = load_wit(wit_dir)?;
        let world = resolve
            .select_world(&packages, Some(&world_name))
            .map_err(|e| Error::msg(format!("{e:#}")))?;
        Ok((resolve, world))
    };
    let (resolve, world) =
        resolve_and_world().with_context(|| format!("{}: finding world {world_name}", file.display()))?;
    let (desc, names) = describe(&resolve, world, source)
        .with_context(|| format!("{}: world {world_name}", file.display()))?;
    Module::check(&desc).map_err(|e| Error::msg(format!("{}: {e}", file.display())))?;

    let runtime = fs::read(runtime).with_context(|| format!("reading {}", runtime.display()))?;
    let mut core = rewrite(&runtime, &desc, &names).with_context(|| format!("packing {}", file.display()))?;
    wit_component::embed_component_metadata(&mut core, &resolve, world, StringEncoding::UTF8, false)
        .map_err(|e| Error::msg(format!("{e:#}")))?;
    let component = wit_component::ComponentEncoder::default()
        .module(&core)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| Error::msg(format!("{e:#}")))
        .with_context(|| format!("making a component of {}", file.display()))?;
    Ok(component)
}

/// Every WIT file in `dir`, each a package, pushed once the packages it
/// uses are in.
fn load_wit(dir: &Path) -> Result<(Resolve, Vec<wit_parser::PackageId>)> {
    let mut pending: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    // Packages from elsewhere, such as WASI's (wit/wasi), are a folder
    // down.
    for folder in pending.clone().iter().filter(|p| p.is_dir()) {
        for entry in fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))? {
            pending.push(entry?.path());
        }
    }
    pending.retain(|p| p.extension().is_some_and(|e| e == "wit"));
    pending.sort();
    let mut resolve = Resolve::default();
    let mut packages = Vec::new();
    while !pending.is_empty() {
        let mut last_error = None;
        let before = pending.len();
        pending.retain(|path| {
            let mut attempt = resolve.clone();
            match attempt.push_file(path) {
                Ok(id) => {
                    resolve = attempt;
                    packages.push(id);
                    false
                }
                Err(e) => {
                    last_error = Some(format!("{}: {e:#}", path.display()));
                    true
                }
            }
        });
        if pending.len() == before {
            bail!("{}", last_error.unwrap_or_default());
        }
    }
    Ok((resolve, packages))
}

/// The core names of a world's functions: each import's module and
/// field, and each export's name.
struct CoreNames {
    imports: Vec<(String, String)>,
    exports: Vec<String>,
}

/// The world in Squire's terms.
fn describe(
    resolve: &Resolve,
    world: wit_parser::WorldId,
    source: String,
) -> Result<(Descriptor, CoreNames)> {
    let mut types = Types {
        resolve,
        defs: Vec::new(),
        ids: HashMap::new(),
    };
    let mut desc = Descriptor {
        source,
        ..Descriptor::default()
    };
    let mut names = CoreNames {
        imports: Vec::new(),
        exports: Vec::new(),
    };
    let world = &resolve.worlds[world];
    for (imports, items) in [(true, &world.imports), (false, &world.exports)] {
        for (key, item) in items {
            let (interface, funcs): (Option<String>, Vec<&wit_parser::Function>) = match item {
                WorldItem::Interface { id, .. } => {
                    let iface = &resolve.interfaces[*id];
                    let name = match key {
                        WorldKey::Name(name) => name.clone(),
                        WorldKey::Interface(_) => iface.name.clone().context("an anonymous interface")?,
                    };
                    (Some(name), iface.functions.values().collect())
                }
                WorldItem::Function(f) => (None, vec![f]),
                // Types come along with the functions that use them.
                WorldItem::Type { .. } => continue,
            };
            let module = match item {
                WorldItem::Interface { .. } => resolve.name_world_key(key),
                _ => "$root".to_string(),
            };
            for f in funcs {
                if !matches!(
                    f.kind,
                    FunctionKind::Freestanding | FunctionKind::AsyncFreestanding
                ) {
                    bail!(
                        "{} is a resource's function: Squire modules cannot use resources yet",
                        f.name
                    );
                }
                let func = Func {
                    interface: interface
                        .as_deref()
                        .map(value_name)
                        .transpose()
                        .map_err(Error::msg)?,
                    name: value_name(&f.name).map_err(Error::msg)?,
                    params: f.params.iter().map(|p| types.abi(&p.ty)).collect::<Result<_>>()?,
                    result: f.result.as_ref().map(|t| types.abi(t)).transpose()?,
                };
                if imports {
                    desc.imports.push(func);
                    names.imports.push((module.clone(), f.name.clone()));
                } else {
                    if desc.exports.iter().any(|e| e.name == func.name) {
                        bail!("the world exports two functions named {}", f.name);
                    }
                    desc.exports.push(func);
                    names.exports.push(match item {
                        WorldItem::Interface { .. } => format!("{module}#{}", f.name),
                        _ => f.name.clone(),
                    });
                }
            }
        }
    }
    desc.types = types.defs;
    Ok((desc, names))
}

/// WIT types to [`AbiType`]s, each record and variant once.
struct Types<'a> {
    resolve: &'a Resolve,
    defs: Vec<TypeDef>,
    ids: HashMap<TypeId, u32>,
}

impl Types<'_> {
    fn abi(&mut self, ty: &Type) -> Result<AbiType> {
        Ok(match ty {
            Type::Bool => AbiType::Bool,
            Type::U8 => AbiType::U8,
            Type::U16 => AbiType::U16,
            Type::U32 => AbiType::U32,
            Type::U64 => AbiType::U64,
            Type::S8 => AbiType::S8,
            Type::S16 => AbiType::S16,
            Type::S32 => AbiType::S32,
            Type::S64 => AbiType::S64,
            Type::F32 => AbiType::F32,
            Type::F64 => AbiType::F64,
            Type::Char => AbiType::Char,
            Type::String => AbiType::String,
            Type::ErrorContext => bail!("Squire modules cannot use error-context yet"),
            Type::Id(id) => {
                if let Some(index) = self.ids.get(id) {
                    return Ok(AbiType::Named(*index));
                }
                let def = &self.resolve.types[*id];
                let name = || def.name.as_deref().map(type_name).context("a type with no name");
                let new = match &def.kind {
                    TypeDefKind::Type(t) => return self.abi(t),
                    TypeDefKind::Option(t) => return Ok(AbiType::Option(Box::new(self.abi(t)?))),
                    TypeDefKind::List(t) => return Ok(AbiType::List(Box::new(self.abi(t)?))),
                    TypeDefKind::Result(r) => {
                        let ok = r.ok.as_ref().map(|t| self.abi(t).map(Box::new)).transpose()?;
                        let err = r.err.as_ref().map(|t| self.abi(t).map(Box::new)).transpose()?;
                        return Ok(AbiType::Result(ok, err));
                    }
                    TypeDefKind::Record(r) => TypeDef::Record {
                        name: name()?,
                        fields: r
                            .fields
                            .iter()
                            .map(|f| Ok((value_name(&f.name).map_err(Error::msg)?, self.abi(&f.ty)?)))
                            .collect::<Result<_>>()?,
                    },
                    TypeDefKind::Variant(v) => TypeDef::Enum {
                        name: name()?,
                        cases: v
                            .cases
                            .iter()
                            .map(|c| {
                                Ok((
                                    type_name(&c.name),
                                    c.ty.as_ref().map(|t| self.abi(t)).transpose()?,
                                ))
                            })
                            .collect::<Result<_>>()?,
                    },
                    TypeDefKind::Enum(e) => TypeDef::Enum {
                        name: name()?,
                        cases: e.cases.iter().map(|c| (type_name(&c.name), None)).collect(),
                    },
                    kind => bail!(
                        "{}: Squire modules cannot use {} types yet",
                        def.name.as_deref().unwrap_or("a type"),
                        kind.as_str()
                    ),
                };
                let index = self.defs.len() as u32;
                self.defs.push(new);
                self.ids.insert(*id, index);
                AbiType::Named(index)
            }
        })
    }
}

fn val_type(core: Core) -> ValType {
    match core {
        Core::I32 => ValType::I32,
        Core::I64 => ValType::I64,
        Core::F32 => ValType::F32,
        Core::F64 => ValType::F64,
    }
}

/// A function's core signature, lowered (imports) or lifted (exports):
/// parameters and results.
fn core_signature(abi: Abi, func: &Func, lowered: bool) -> (Vec<Core>, Vec<Core>) {
    let (mut params, _) = abi.flat_params(&func.params);
    let (results, in_memory) = abi.flat_results(func.result.as_ref());
    if lowered && in_memory {
        // The caller passes where the result goes.
        params.push(Core::I32);
        return (params, Vec::new());
    }
    (params, results)
}

fn slot(index: usize) -> MemArg {
    MemArg {
        offset: 8 * index as u64,
        align: 3,
        target: wasm_encoder::MemArgTarget::Memory(0),
        ordering: None,
    }
}

/// Load slot `index` (its address on the stack) as a `core` value.
fn load_slot(f: &mut Function, index: usize, core: Core) {
    match core {
        Core::I32 => f
            .instruction(&Instruction::I64Load(slot(index)))
            .instruction(&Instruction::I32WrapI64),
        Core::I64 => f.instruction(&Instruction::I64Load(slot(index))),
        Core::F32 => f.instruction(&Instruction::F32Load(MemArg {
            align: 2,
            ..slot(index)
        })),
        Core::F64 => f.instruction(&Instruction::F64Load(slot(index))),
    };
}

/// Store a `core` value (address and value on the stack) in slot `index`,
/// zero-extended to 64 bits.
fn store_slot(f: &mut Function, index: usize, core: Core) {
    match core {
        Core::I32 => f.instruction(&Instruction::I64ExtendI32U),
        Core::I64 => f,
        Core::F32 => f
            .instruction(&Instruction::I32ReinterpretF32)
            .instruction(&Instruction::I64ExtendI32U),
        Core::F64 => f.instruction(&Instruction::I64ReinterpretF64),
    };
    f.instruction(&Instruction::I64Store(slot(index)));
}

/// Remaps function indices: old imports kept, old imports replaced by new
/// functions, and old functions after the new imports.
struct Remap {
    map: Vec<u32>,
}

impl Reencode for Remap {
    type Error = std::convert::Infallible;

    fn function_index(&mut self, func: u32) -> Result<u32, wasm_encoder::reencode::Error<Self::Error>> {
        Ok(self.map[func as usize])
    }
}

/// The runtime core module with the descriptor, the world's imports and
/// exports, and their glue (see the module docs).
fn rewrite(runtime: &[u8], desc: &Descriptor, names: &CoreNames) -> Result<Vec<u8>> {
    let abi = Abi { defs: &desc.types };
    let payloads: Vec<Payload> = wasmparser::Parser::new(0)
        .parse_all(runtime)
        .collect::<Result<_, _>>()
        .map_err(|e| Error::msg(format!("{e}")))?;

    // First pass: what the module has.
    let mut type_count = 0u32;
    let mut imports: Vec<wasmparser::Import> = Vec::new();
    let mut defined = 0u32;
    let mut data_count = 0u32;
    let mut exports: HashMap<String, u32> = HashMap::new();
    for payload in &payloads {
        match payload {
            Payload::TypeSection(s) => {
                for group in s.clone() {
                    type_count += group?.types().len() as u32;
                }
            }
            Payload::ImportSection(s) => {
                for import in s.clone().into_imports() {
                    imports.push(import?);
                }
            }
            Payload::FunctionSection(s) => defined = s.count(),
            Payload::DataSection(s) => data_count = s.count(),
            Payload::ExportSection(s) => {
                for export in s.clone() {
                    let export = export?;
                    if export.kind == wasmparser::ExternalKind::Func {
                        exports.insert(export.name.to_string(), export.index);
                    }
                }
            }
            _ => {}
        }
    }
    let kept: Vec<&wasmparser::Import> = imports.iter().filter(|i| i.module != RUNTIME_MODULE).collect();
    let kept_funcs = kept.iter().filter(|i| matches!(i.ty, TypeRef::Func(_))).count() as u32;
    let new_imported = kept_funcs + desc.imports.len() as u32;
    // The new functions, after the old ones.
    let base = new_imported + defined;
    let (call_fn, len_fn, read_fn) = (base, base + 1, base + 2);
    let glue_fn = |export: usize| base + 3 + 2 * export as u32;

    let mut map = Vec::new();
    let mut kept_index = 0;
    for import in &imports {
        if let TypeRef::Func(_) = import.ty {
            map.push(match (import.module, import.name) {
                (RUNTIME_MODULE, "call") => call_fn,
                (RUNTIME_MODULE, "descriptor_len") => len_fn,
                (RUNTIME_MODULE, "descriptor_read") => read_fn,
                (RUNTIME_MODULE, name) => bail!("the runtime imports {name}, which is not glue"),
                _ => {
                    kept_index += 1;
                    kept_index - 1
                }
            });
        }
    }
    map.extend((0..defined).map(|i| new_imported + i));
    let runtime_fn = |name: &str| -> Result<u32> {
        let old = exports
            .get(name)
            .with_context(|| format!("the runtime has no export {name}"))?;
        Ok(map[*old as usize])
    };
    let (slots_fn, export_fn, post_fn) = (
        runtime_fn("squire_slots")?,
        runtime_fn("squire_export")?,
        runtime_fn("squire_post")?,
    );
    let mut remap = Remap { map };

    // New types, after the old ones.
    let mut new_types: Vec<(Vec<ValType>, Vec<ValType>)> = Vec::new();
    let mut type_of = |params: Vec<ValType>, results: Vec<ValType>| -> u32 {
        let signature = (params, results);
        let index = match new_types.iter().position(|t| *t == signature) {
            Some(i) => i,
            None => {
                new_types.push(signature);
                new_types.len() - 1
            }
        };
        type_count + index as u32
    };
    let lowered: Vec<_> = desc
        .imports
        .iter()
        .map(|f| core_signature(abi, f, true))
        .collect();
    let lifted: Vec<_> = desc
        .exports
        .iter()
        .map(|f| core_signature(abi, f, false))
        .collect();
    let vals = |cores: &[Core]| cores.iter().map(|c| val_type(*c)).collect::<Vec<_>>();
    let import_types: Vec<u32> = lowered.iter().map(|(p, r)| type_of(vals(p), vals(r))).collect();
    let call_type = type_of(vec![ValType::I32, ValType::I32], vec![]);
    let len_type = type_of(vec![], vec![ValType::I32]);
    let read_type = type_of(vec![ValType::I32], vec![]);
    let glue_types: Vec<(u32, u32)> = lifted
        .iter()
        .map(|(p, r)| (type_of(vals(p), vals(r)), type_of(vals(r), vec![])))
        .collect();

    // The new functions' code.
    let descriptor = desc.encode();
    let descriptor_len = u32::try_from(descriptor.len()).context("the Squire file is too big")?;
    let mut new_code = Vec::new();
    // call(import, slots)
    let mut f = Function::new([(1, ValType::I32)]);
    for _ in 0..=desc.imports.len() {
        f.instruction(&Instruction::Block(wasm_encoder::BlockType::Empty));
    }
    f.instruction(&Instruction::LocalGet(0));
    let targets: Vec<u32> = (0..desc.imports.len() as u32).collect();
    f.instruction(&Instruction::BrTable(
        Cow::Owned(targets),
        desc.imports.len() as u32,
    ));
    for (import, (params, results)) in lowered.iter().enumerate() {
        f.instruction(&Instruction::End);
        if let Some(result) = results.first() {
            // Slot 0's address, under the result.
            f.instruction(&Instruction::LocalGet(1));
            for (i, core) in params.iter().enumerate() {
                f.instruction(&Instruction::LocalGet(1));
                load_slot(&mut f, i, *core);
            }
            f.instruction(&Instruction::Call(kept_funcs + import as u32));
            store_slot(&mut f, 0, *result);
        } else {
            for (i, core) in params.iter().enumerate() {
                f.instruction(&Instruction::LocalGet(1));
                load_slot(&mut f, i, *core);
            }
            f.instruction(&Instruction::Call(kept_funcs + import as u32));
        }
        f.instruction(&Instruction::Return);
    }
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::Unreachable);
    f.instruction(&Instruction::End);
    new_code.push(f);
    // descriptor_len() -> i32
    let mut f = Function::new([]);
    f.instruction(&Instruction::I32Const(descriptor_len as i32));
    f.instruction(&Instruction::End);
    new_code.push(f);
    // descriptor_read(dst)
    let mut f = Function::new([]);
    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::I32Const(0));
    f.instruction(&Instruction::I32Const(descriptor_len as i32));
    f.instruction(&Instruction::MemoryInit {
        mem: 0,
        data_index: data_count,
    });
    f.instruction(&Instruction::End);
    new_code.push(f);
    // Each export, and its post-return function.
    for (export, (params, results)) in lifted.iter().enumerate() {
        let slots_local = params.len() as u32;
        let mut f = Function::new([(1, ValType::I32)]);
        f.instruction(&Instruction::Call(slots_fn));
        f.instruction(&Instruction::LocalSet(slots_local));
        for (i, core) in params.iter().enumerate() {
            f.instruction(&Instruction::LocalGet(slots_local));
            f.instruction(&Instruction::LocalGet(i as u32));
            store_slot(&mut f, i, *core);
        }
        f.instruction(&Instruction::I32Const(export as i32));
        f.instruction(&Instruction::Call(export_fn));
        if let Some(result) = results.first() {
            f.instruction(&Instruction::LocalGet(slots_local));
            load_slot(&mut f, 0, *result);
        }
        f.instruction(&Instruction::End);
        new_code.push(f);
        let mut f = Function::new([]);
        f.instruction(&Instruction::Call(post_fn));
        f.instruction(&Instruction::End);
        new_code.push(f);
    }

    // Second pass: write the module.
    let mut module = wasm_encoder::Module::new();
    let mut code_written = false;
    let mut data_written = false;
    let mut types = TypeSection::new();
    let mut functions = FunctionSection::new();
    let mut code = CodeSection::new();
    let write_code = |module: &mut wasm_encoder::Module, code: &mut CodeSection| {
        module.section(&DataCountSection {
            count: data_count + 1,
        });
        for f in &new_code {
            code.function(f);
        }
        module.section(code);
    };
    for payload in &payloads {
        match payload {
            Payload::TypeSection(s) => {
                RoundtripReencoder.parse_type_section(&mut types, s.clone())?;
            }
            Payload::ImportSection(_) => {
                // The types first, with the new ones.
                for (params, results) in &new_types {
                    types
                        .ty()
                        .function(params.iter().copied(), results.iter().copied());
                }
                module.section(&types);
                let mut section = ImportSection::new();
                for import in &kept {
                    section.import(
                        import.module,
                        import.name,
                        RoundtripReencoder.entity_type(import.ty)?,
                    );
                }
                for ((module_name, field), ty) in names.imports.iter().zip(&import_types) {
                    section.import(module_name, field, EntityType::Function(*ty));
                }
                module.section(&section);
            }
            Payload::FunctionSection(s) => {
                RoundtripReencoder.parse_function_section(&mut functions, s.clone())?;
                functions
                    .function(call_type)
                    .function(len_type)
                    .function(read_type);
                for (glue, post) in &glue_types {
                    functions.function(*glue).function(*post);
                }
                module.section(&functions);
            }
            Payload::TableSection(s) => {
                let mut section = TableSection::new();
                remap.parse_table_section(&mut section, s.clone())?;
                module.section(&section);
            }
            Payload::MemorySection(s) => {
                let mut section = MemorySection::new();
                RoundtripReencoder.parse_memory_section(&mut section, s.clone())?;
                module.section(&section);
            }
            Payload::GlobalSection(s) => {
                let mut section = GlobalSection::new();
                remap.parse_global_section(&mut section, s.clone())?;
                module.section(&section);
            }
            Payload::ExportSection(s) => {
                let mut section = ExportSection::new();
                for export in s.clone() {
                    let export = export?;
                    match (export.kind, export.name) {
                        (wasmparser::ExternalKind::Memory, "memory") => {
                            section.export("memory", ExportKind::Memory, export.index);
                        }
                        (wasmparser::ExternalKind::Func, "cabi_realloc") => {
                            section.export(
                                "cabi_realloc",
                                ExportKind::Func,
                                remap.function_index(export.index)?,
                            );
                        }
                        // The rest are the runtime's own, for the glue.
                        _ => {}
                    }
                }
                for (export, name) in names.exports.iter().enumerate() {
                    section.export(name, ExportKind::Func, glue_fn(export));
                    section.export(
                        &format!("cabi_post_{name}"),
                        ExportKind::Func,
                        glue_fn(export) + 1,
                    );
                }
                module.section(&section);
            }
            Payload::StartSection { func, .. } => {
                module.section(&StartSection {
                    function_index: remap.function_index(*func)?,
                });
            }
            Payload::ElementSection(s) => {
                let mut section = ElementSection::new();
                remap.parse_element_section(&mut section, s.clone())?;
                module.section(&section);
            }
            Payload::DataCountSection { .. } => {}
            Payload::CodeSectionStart { .. } => {}
            Payload::CodeSectionEntry(body) => {
                remap.parse_function_body(&mut code, body.clone())?;
            }
            Payload::DataSection(s) => {
                if !code_written {
                    write_code(&mut module, &mut code);
                    code_written = true;
                }
                let mut section = DataSection::new();
                remap.parse_data_section(&mut section, s.clone())?;
                section.passive(descriptor.iter().copied());
                module.section(&section);
                data_written = true;
            }
            Payload::End(_) => {
                if !code_written {
                    write_code(&mut module, &mut code);
                    code_written = true;
                }
                if !data_written {
                    let mut section = DataSection::new();
                    section.passive(descriptor.iter().copied());
                    module.section(&section);
                }
            }
            // Custom sections (names, producers) go: their indices would
            // be wrong now.
            Payload::Version { .. } | Payload::CustomSection(_) => {}
            other => bail!("the runtime has a section this cannot rewrite: {other:?}"),
        }
    }
    let bytes = module.finish();
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
        .validate_all(&bytes)
        .map_err(|e| Error::msg(format!("the rewritten runtime is not valid: {e}")))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
    }

    /// The Squire files in the repository, checked against their worlds,
    /// as `build` checks them.
    #[test]
    fn squire_files_check_against_their_worlds() {
        let (resolve, packages) = load_wit(&repo().join("wit")).unwrap();
        for file in ["components/todo.sq", "system/tests/todo-client.sq"] {
            let source = fs::read_to_string(repo().join(file)).unwrap();
            let (world, _) = world_of(&source).unwrap();
            let world = resolve.select_world(&packages, Some(world)).unwrap();
            let (desc, names) = describe(&resolve, world, source.clone()).unwrap();
            Module::check(&desc).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(names.exports.len(), desc.exports.len());
        }
    }

    /// A stand-in for the runtime: its imports, and exports that record
    /// what the glue passes.
    const RUNTIME: &str = r#"(module
        (import "squire:module" "call" (func $call (param i32 i32)))
        (import "squire:module" "descriptor_len" (func $len (result i32)))
        (import "squire:module" "descriptor_read" (func $read (param i32)))
        (memory (export "memory") 1)
        (func (export "squire_slots") (result i32) i32.const 1024)
        (func (export "squire_export") (param i32)
            (call $read (i32.const 2048))
            (call $call (i32.const 0) (i32.const 1024)))
        (func (export "squire_post"))
        (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096)
        (data (i32.const 8) "data"))"#;

    #[test]
    fn the_runtime_becomes_a_component_of_the_world() {
        let (resolve, packages) = load_wit(&repo().join("wit")).unwrap();
        let world = resolve
            .select_world(&packages, Some("squire:todo/service"))
            .unwrap();
        let source = fs::read_to_string(repo().join("components/todo.sq")).unwrap();
        let (desc, names) = describe(&resolve, world, source).unwrap();
        assert_eq!(
            names.imports,
            [("squire:console/console@0.1.0".to_string(), "print".to_string())]
        );
        assert_eq!(
            names.exports,
            [
                "squire:todo/todos@0.1.0#add",
                "squire:todo/todos@0.1.0#finish",
                "squire:todo/todos@0.1.0#all"
            ]
        );
        let runtime = wat::parse_str(RUNTIME).unwrap();
        let mut core = rewrite(&runtime, &desc, &names).unwrap();
        // Only the world's imports are left, and the descriptor is in.
        let module_imports: Vec<String> = wasmparser::Parser::new(0)
            .parse_all(&core)
            .filter_map(|p| match p.unwrap() {
                Payload::ImportSection(s) => Some(
                    s.into_imports()
                        .map(|i| i.unwrap().module.to_string())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(module_imports, ["squire:console/console@0.1.0"]);
        let encoded = desc.encode();
        assert!(core.windows(encoded.len()).any(|w| w == encoded));
        wit_component::embed_component_metadata(&mut core, &resolve, world, StringEncoding::UTF8, false)
            .unwrap();
        wit_component::ComponentEncoder::default()
            .module(&core)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap();
    }

    /// Async functions are lifted and lowered without the async ABI: a
    /// Squire module's calls simply wait.
    #[test]
    fn async_imports_and_exports_are_called_plainly() {
        let (resolve, packages) = load_wit(&repo().join("wit")).unwrap();
        let world = resolve.select_world(&packages, Some("squire:demo/beat")).unwrap();
        let (desc, names) = describe(&resolve, world, String::new()).unwrap();
        assert!(
            names
                .imports
                .contains(&("squire:clock/timer@0.1.0".to_string(), "wait-for".to_string()))
        );
        assert_eq!(names.exports, ["run"]);
        let mut core = rewrite(&wat::parse_str(RUNTIME).unwrap(), &desc, &names).unwrap();
        wit_component::embed_component_metadata(&mut core, &resolve, world, StringEncoding::UTF8, false)
            .unwrap();
        wit_component::ComponentEncoder::default()
            .module(&core)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap();
    }

    #[test]
    fn worlds_squire_cannot_use_yet_are_refused() {
        let (resolve, packages) = load_wit(&repo().join("wit")).unwrap();
        let world = resolve
            .select_world(&packages, Some("squire:ping/ping-app"))
            .unwrap();
        let err = describe(&resolve, world, String::new()).err().unwrap();
        assert!(format!("{err:#}").contains("resources yet"), "{err:#}");
    }
}
