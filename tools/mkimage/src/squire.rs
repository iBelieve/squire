//! Squire files as components: a `.sq` file in the image becomes a
//! component of the WIT world its first line names (see `lang::module`).
//!
//! By default the file is compiled (`lang::compile::world_module`, by way
//! of `lang::wit`): the component is the file's own WebAssembly GC code
//! and the compiler's runtime, with no interpreter in it.
//!
//! With `--squire-interpreter`, the component is instead the Squire
//! interpreter's core module (`lang/runtime`, built for WebAssembly) with
//! the file packed in: this turns the world into a
//! `lang::module::Descriptor` and checks the file against it, so a file
//! that does not type-check never makes an image; then it rewrites the
//! core module, adding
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

use lang::abi::{Abi, Core};
use lang::module::{CoreNames, Descriptor, Func, Module};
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

/// The component for the Squire file `file`, compiled, with the WIT files
/// in `wit_dir`.
pub fn compile(file: &Path, wit_dir: &Path) -> Result<Vec<u8>> {
    let source = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    lang::wit::component(&source, wit_dir).map_err(|e| Error::msg(format!("{}: {e}", file.display())))
}

/// The runtime's imports that this replaces.
const RUNTIME_MODULE: &str = "squire:module";

/// The component for the Squire file `file`, made with the interpreter's
/// core module `runtime` and the WIT files in `wit_dir`.
pub fn interpreted(file: &Path, runtime: &Path, wit_dir: &Path) -> Result<Vec<u8>> {
    let source = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let what = |e: String| Error::msg(format!("{}: {e}", file.display()));
    let (resolve, world, desc, names) = lang::wit::world(&source, wit_dir).map_err(what)?;
    Module::check(&desc).map_err(what)?;
    interpretable(&desc).map_err(what)?;
    let runtime = fs::read(runtime).with_context(|| format!("reading {}", runtime.display()))?;
    let core = rewrite(&runtime, &desc, &names).with_context(|| format!("packing {}", file.display()))?;
    lang::wit::componentize(core, &resolve, world).map_err(what)
}

/// Fail if the interpreter's component cannot run a file of this world:
/// it has no tables for resources, nor glue for their handles, so only a
/// compiled file can use them.
fn interpretable(desc: &Descriptor) -> Result<(), String> {
    match desc.types.iter().any(|t| matches!(t, lang::abi::TypeDef::Resource { .. })) {
        true => Err(
            "its world has resources, which only a compiled Squire file can use (leave out --squire-interpreter)"
                .into(),
        ),
        false => Ok(()),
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
    use lang::module::world_of;
    use lang::wit::{describe, load_wit};
    use wit_component::StringEncoding;

    fn repo() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
    }

    /// The Squire files in the repository, checked against their worlds
    /// and compiled, as `build` does.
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
            compile(&repo().join(file), &repo().join("wit")).unwrap_or_else(|e| panic!("{file}: {e:#}"));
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
    fn only_compiled_files_use_resources() {
        let (resolve, packages) = load_wit(&repo().join("wit")).unwrap();
        let world = resolve
            .select_world(&packages, Some("squire:ping/ping-app"))
            .unwrap();
        let (desc, _) = describe(&resolve, world, String::new()).unwrap();
        let err = interpretable(&desc).unwrap_err();
        assert!(err.contains("only a compiled Squire file"), "{err}");
    }
}
