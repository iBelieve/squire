//! Sharing one JavaScript engine among TypeScript apps (`build --share`).
//!
//! A TypeScript app, as `tools/js/build.mjs` builds it with StarlingMonkey,
//! is a component whose biggest part is one core module: SpiderMonkey and
//! the runtime around it (about 14 MB of code), with the app's snapshot in
//! it (Wizer's: the memory and globals the app's top level left behind, about
//! 8 MB of data segments). The code is the same in every app built with the
//! same runtime; the data is not. Wasmtime compiles a module as a whole, so
//! each app would compile the engine again: minutes on the device.
//!
//! [`split`] takes the engine out of such a component:
//!
//! - The **engine** is the module with no snapshot in it: its active data
//!   segments gone, its mutable globals zero, its memory's minimum size
//!   rounded down to a power of two (see [`engine_pages`]), and its table
//!   only as big as its own element segments need. It exports what a
//!   snapshot needs to be put back: the memory, the table and the mutable
//!   globals (`snapshot:*` exports). Two apps built with the same runtime
//!   get byte-identical engines, whatever their worlds.
//! - The component **imports** the engine, as a core module named by its
//!   hash (`squire_runtime::shared::import_name`). The kernel gives it the
//!   engine it has by that hash, compiled once for every app that imports
//!   it, or precompiled in the boot image.
//! - A small **restore** module, the app's own, holds the snapshot: it is
//!   instantiated right after the engine, and its start function grows the
//!   engine's memory and table to the sizes the snapshot had, copies the
//!   snapshot's data in (from passive segments) and sets the globals, before
//!   anything else in the component runs.
//!
//! The shape it expects is StarlingMonkey's: the engine is the biggest core
//! module, in a component nested in the top-level one, which defines no
//! core modules or core types of its own. Anything else is an error.

use std::ops::Range;
use wasm_encoder::reencode::{Reencode, ReencodeComponent, RoundtripReencoder, component_utils};
use wasm_encoder::{
    Alias, ComponentImportSection, ComponentOuterAliasKind, ComponentSectionId, ComponentTypeRef, ConstExpr,
    CoreTypeSection, DataCountSection, DataSection, EntityType, ExportKind, ExportSection, Function,
    FunctionSection, GlobalSection, ImportSection, InstanceSection, Instruction, MemorySection, ModuleArg,
    ModuleType, RawSection, StartSection, TableSection, TypeSection, ValType,
};
use wasmparser::{
    Chunk, DataKind, ElementKind, ExternalKind, Operator, Parser, Payload, TableInit, TypeRef,
    ValType as PValType,
};
use wasmtime::{Result, bail, format_err};

/// A component split by [`split`].
pub struct Split {
    /// The component, importing the engine instead of carrying it.
    pub component: Vec<u8>,
    /// The engine, a core module.
    pub engine: Vec<u8>,
}

/// The module a component imports the engine from, and the instance of the
/// engine it passes to the restore module.
const ENGINE: &str = "engine";

/// What the engine exports for the restore module: its memory, table or
/// global number `i` (in its own index space) is `snapshot:memory{i}`,
/// `snapshot:table{i}` or `snapshot:global{i}`.
fn snapshot_export(kind: &str, index: u32) -> String {
    format!("snapshot:{kind}{index}")
}

/// Split the engine out of `component` (see the module docs).
pub fn split(component: &[u8]) -> Result<Split> {
    let top = sections(component)?;
    // The nested component with the biggest core module in it.
    let mut found: Option<(usize, Range<usize>, Range<usize>)> = None;
    for (i, payload) in top.iter().enumerate() {
        match payload {
            Payload::ModuleSection { .. } => bail!("the component defines a core module at its top level"),
            Payload::CoreTypeSection(_) => bail!("the component defines a core type at its top level"),
            Payload::ComponentSection { unchecked_range, .. } => {
                let range = usize_range(unchecked_range);
                let nested = &component[range.clone()];
                for payload in sections(nested)? {
                    if let Payload::ModuleSection {
                        unchecked_range: module,
                        ..
                    } = payload
                    {
                        let module = usize_range(&module);
                        if found.as_ref().is_none_or(|(_, _, m)| m.len() < module.len()) {
                            found = Some((i, range.clone(), module));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let Some((nested_at, nested_range, module_range)) = found else {
        bail!("the component has no nested component with a core module in it");
    };
    let nested = &component[nested_range];
    let snapshot = Snapshot::read(&nested[module_range.clone()])?;
    let engine = snapshot.engine()?;
    let restore = snapshot.restore()?;
    let import = squire_runtime::shared::import_name(&engine);

    // The top level: the engine's type and import first, then everything as
    // it was, but the nested component, rewritten.
    let mut out = wasm_encoder::Component::new();
    let mut types = CoreTypeSection::new();
    types.ty().module(&module_type(&engine)?);
    out.section(&types);
    let mut imports = ComponentImportSection::new();
    imports.import(import.as_str(), ComponentTypeRef::Module(0));
    out.section(&imports);
    for (i, payload) in top.iter().enumerate() {
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        if i == nested_at {
            let rewritten = rewrite_nested(nested, module_range.clone(), &restore)?;
            out.section(&RawSection {
                id: ComponentSectionId::Component as u8,
                data: &rewritten,
            });
        } else {
            out.section(&RawSection {
                id,
                data: &component[usize_range(&range)],
            });
        }
    }
    Ok(Split {
        component: out.finish(),
        engine,
    })
}

/// The payloads of one level of `data` (a module or a component), without
/// those of the modules, components and functions nested in it.
fn sections(data: &[u8]) -> Result<Vec<Payload<'_>>> {
    let mut parser = Parser::new(0);
    let mut offset = 0;
    let mut payloads = Vec::new();
    loop {
        let (consumed, payload) = match parser.parse(&data[offset..], true)? {
            Chunk::NeedMoreData(_) => bail!("truncated WebAssembly"),
            Chunk::Parsed { consumed, payload } => (consumed, payload),
        };
        offset += consumed;
        match &payload {
            // The parser skips nested modules and components itself; the
            // data has to follow.
            Payload::ModuleSection { unchecked_range, .. }
            | Payload::ComponentSection { unchecked_range, .. } => {
                offset = usize_range(unchecked_range).end;
            }
            Payload::CodeSectionStart { unchecked_range, .. } => {
                parser.skip_section();
                offset = usize_range(unchecked_range).end;
            }
            _ => {}
        }
        let end = matches!(payload, Payload::End(_));
        payloads.push(payload);
        if end {
            return Ok(payloads);
        }
    }
}

/// The size of the engine's memory, in pages, for a snapshot of `pages`:
/// the biggest power of two that is not bigger. The restore module grows it
/// to the snapshot's size.
///
/// It cannot be the snapshot's size, which differs from app to app, but it
/// had better not be small either: Cranelift checks an access whose static
/// offset is within the memory's minimum size more cheaply, and LLVM puts
/// the addresses of static data in offsets (`i32.load offset=1036656`). With
/// an empty memory, SpiderMonkey's code came out 75% bigger. Apps whose
/// snapshots are about the same size get the same engine (StarlingMonkey's
/// start at 256 pages, 16 MiB).
fn engine_pages(pages: u64) -> u64 {
    match pages {
        0 => 0,
        pages => 1 << pages.ilog2(),
    }
}

/// `range` as a range of indices into a slice.
fn usize_range(range: &Range<u64>) -> Range<usize> {
    range.start as usize..range.end as usize
}

/// A defined memory or table of the snapshot: its index, and its minimum
/// size in the snapshot and in the engine.
struct Resized {
    index: u32,
    snapshot: u64,
    engine: u64,
}

/// The most zero bytes between two of the snapshot's data segments that
/// [`Run`] fills to make one. Wizer leaves 10,000 segments (its limit), and
/// the restore module copies each with a `memory.init` of its own: merging
/// those at most 4 KiB apart leaves about 24, for 5% more data, and the
/// device compiles the restore module in a fraction of the time.
const MERGE_GAP: usize = 4096;

/// Data segments of the snapshot, one after the other in its memory, with
/// the zeros between them: what one passive segment of the restore module
/// holds.
struct Run {
    memory: u32,
    offset: u32,
    bytes: Vec<u8>,
}

impl Run {
    /// Whether a segment at `offset` can join it: it starts at most
    /// [`MERGE_GAP`] bytes after it ends, and not before.
    fn continues(&self, offset: u32) -> bool {
        let end = self.offset as usize + self.bytes.len();
        (end..=end + MERGE_GAP).contains(&(offset as usize))
    }
}

/// What [`split`] reads from the module with the snapshot in it.
struct Snapshot<'a> {
    module: &'a [u8],
    payloads: Vec<Payload<'a>>,
    memories: Vec<Resized>,
    tables: Vec<Resized>,
    /// Mutable defined globals: index, type and initial value (a constant
    /// expression, without its `end`).
    globals: Vec<(u32, PValType, &'a [u8])>,
    /// The active data segments, merged into runs (see [`MERGE_GAP`]).
    data: Vec<Run>,
    /// The data segments the engine keeps: as many as the last passive one
    /// needs (code refers to passive segments by index).
    kept_data: u32,
}

impl<'a> Snapshot<'a> {
    fn read(module: &'a [u8]) -> Result<Self> {
        let payloads = sections(module)?;
        let mut snapshot = Snapshot {
            module,
            payloads: Vec::new(),
            memories: Vec::new(),
            tables: Vec::new(),
            globals: Vec::new(),
            data: Vec::new(),
            kept_data: 0,
        };
        let (mut imported_memories, mut imported_tables, mut imported_globals) = (0, 0, 0);
        let mut table_sizes = Vec::new();
        for payload in &payloads {
            match payload {
                Payload::ImportSection(imports) => {
                    for import in imports.clone().into_imports() {
                        match import?.ty {
                            TypeRef::Memory(_) => imported_memories += 1,
                            TypeRef::Table(_) => imported_tables += 1,
                            TypeRef::Global(_) => imported_globals += 1,
                            _ => {}
                        }
                    }
                }
                Payload::MemorySection(memories) => {
                    for (i, memory) in memories.clone().into_iter().enumerate() {
                        let memory = memory?;
                        if memory.memory64 || memory.shared || memory.page_size_log2.is_some() {
                            bail!("the engine's memory is not a plain 32-bit memory");
                        }
                        snapshot.memories.push(Resized {
                            index: imported_memories + i as u32,
                            snapshot: memory.initial,
                            engine: engine_pages(memory.initial),
                        });
                    }
                }
                Payload::TableSection(tables) => {
                    for (i, table) in tables.clone().into_iter().enumerate() {
                        let table = table?;
                        if !matches!(table.init, TableInit::RefNull) || table.ty.table64 || table.ty.shared {
                            bail!("the engine's table {i} is not a plain table");
                        }
                        if table.ty.element_type != wasmparser::RefType::FUNCREF {
                            bail!("the engine's table {i} is not a funcref table");
                        }
                        table_sizes.push(table.ty.initial);
                    }
                }
                Payload::GlobalSection(globals) => {
                    for (i, global) in globals.clone().into_iter().enumerate() {
                        let global = global?;
                        if global.ty.mutable {
                            let reader = global.init_expr.get_binary_reader();
                            let bytes =
                                &module[reader.original_position() as usize..][..reader.bytes_remaining()];
                            let value = constant(&global.init_expr, bytes)?;
                            snapshot.globals.push((
                                imported_globals + i as u32,
                                global.ty.content_type,
                                value,
                            ));
                        }
                    }
                }
                Payload::ElementSection(elements) => {
                    for element in elements.clone() {
                        let element = element?;
                        if let ElementKind::Active {
                            table_index,
                            offset_expr,
                        } = element.kind
                        {
                            let table = table_index.unwrap_or(0);
                            let Some(defined) = table.checked_sub(imported_tables) else {
                                continue;
                            };
                            let end = u64::from(i32_constant(&offset_expr)?)
                                + u64::from(match &element.items {
                                    wasmparser::ElementItems::Functions(f) => f.count(),
                                    wasmparser::ElementItems::Expressions(_, e) => e.count(),
                                });
                            let index = defined as usize;
                            if index >= table_sizes.len() {
                                bail!("an element segment is for a table the engine does not define");
                            }
                            snapshot.tables.resize_with(table_sizes.len(), || Resized {
                                index: 0,
                                snapshot: 0,
                                engine: 0,
                            });
                            let resized = &mut snapshot.tables[index];
                            resized.engine = resized.engine.max(end);
                        }
                    }
                }
                Payload::DataSection(data) => {
                    for (i, segment) in data.clone().into_iter().enumerate() {
                        let segment = segment?;
                        match segment.kind {
                            DataKind::Passive => snapshot.kept_data = i as u32 + 1,
                            DataKind::Active {
                                memory_index,
                                offset_expr,
                            } => {
                                let offset = i32_constant(&offset_expr)?;
                                match snapshot.data.last_mut() {
                                    Some(run) if run.memory == memory_index && run.continues(offset) => {
                                        // The zeros between, then the segment.
                                        run.bytes.resize((offset - run.offset) as usize, 0);
                                        run.bytes.extend_from_slice(segment.data);
                                    }
                                    _ => snapshot.data.push(Run {
                                        memory: memory_index,
                                        offset,
                                        bytes: segment.data.to_vec(),
                                    }),
                                }
                            }
                        }
                    }
                }
                Payload::StartSection { .. } => bail!("the engine has a start function"),
                _ => {}
            }
        }
        snapshot.tables.resize_with(table_sizes.len(), || Resized {
            index: 0,
            snapshot: 0,
            engine: 0,
        });
        for (i, (table, size)) in snapshot.tables.iter_mut().zip(table_sizes).enumerate() {
            table.index = imported_tables + i as u32;
            table.snapshot = size;
        }
        snapshot.payloads = payloads;
        Ok(snapshot)
    }

    /// The engine: the module without the snapshot (see the module docs).
    fn engine(&self) -> Result<Vec<u8>> {
        let mut module = wasm_encoder::Module::new();
        let mut code = RoundtripReencoder;
        for payload in &self.payloads {
            match payload {
                Payload::MemorySection(memories) => {
                    let mut section = MemorySection::new();
                    for (memory, resized) in memories.clone().into_iter().zip(&self.memories) {
                        let mut memory = code.memory_type(memory?)?;
                        memory.minimum = resized.engine;
                        section.memory(memory);
                    }
                    module.section(&section);
                }
                Payload::TableSection(tables) => {
                    let mut section = TableSection::new();
                    for (table, resized) in tables.clone().into_iter().zip(&self.tables) {
                        let mut ty = code.table_type(table?.ty)?;
                        ty.minimum = resized.engine;
                        section.table(ty);
                    }
                    module.section(&section);
                }
                Payload::GlobalSection(globals) => {
                    let mut section = GlobalSection::new();
                    for global in globals.clone() {
                        let global = global?;
                        let ty = code.global_type(global.ty)?;
                        let init = match global.ty.mutable {
                            true => zero(global.ty.content_type)?,
                            false => code.const_expr(global.init_expr)?,
                        };
                        section.global(ty, &init);
                    }
                    module.section(&section);
                }
                Payload::ExportSection(exports) => {
                    let mut section = ExportSection::new();
                    for export in exports.clone() {
                        let export = export?;
                        section.export(export.name, code.export_kind(export.kind)?, export.index);
                    }
                    for memory in &self.memories {
                        section.export(
                            &snapshot_export("memory", memory.index),
                            ExportKind::Memory,
                            memory.index,
                        );
                    }
                    for table in &self.tables {
                        section.export(
                            &snapshot_export("table", table.index),
                            ExportKind::Table,
                            table.index,
                        );
                    }
                    for &(index, _, _) in &self.globals {
                        section.export(&snapshot_export("global", index), ExportKind::Global, index);
                    }
                    module.section(&section);
                }
                Payload::DataCountSection { .. } => {
                    module.section(&DataCountSection {
                        count: self.kept_data,
                    });
                }
                Payload::DataSection(data) => {
                    if self.kept_data > 0 {
                        let mut section = DataSection::new();
                        for segment in data.clone().into_iter().take(self.kept_data as usize) {
                            let segment = segment?;
                            match segment.kind {
                                DataKind::Passive => section.passive(segment.data.iter().copied()),
                                // In the snapshot now: an empty segment
                                // keeps the passive ones' indices.
                                DataKind::Active { .. } => section.passive([]),
                            };
                        }
                        module.section(&section);
                    }
                }
                Payload::End(_) | Payload::Version { .. } => {}
                payload => {
                    if let Some((id, range)) = payload.as_section() {
                        module.section(&RawSection {
                            id,
                            data: &self.module[usize_range(&range)],
                        });
                    }
                }
            }
        }
        if !self
            .payloads
            .iter()
            .any(|p| matches!(p, Payload::ExportSection(_)))
        {
            bail!("the engine exports nothing");
        }
        let engine = module.finish();
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
            .validate_all(&engine)
            .map_err(|e| format_err!("the engine is not valid: {e}"))?;
        Ok(engine)
    }

    /// The restore module: it imports the engine's memory, table and
    /// mutable globals, and its start function puts the snapshot back.
    fn restore(&self) -> Result<Vec<u8>> {
        let mut types = TypeSection::new();
        types.ty().function([], []);
        let mut imports = ImportSection::new();
        // Memories, tables and globals in the restore module's index
        // spaces, by the engine's index.
        let mut memories = Vec::new();
        for (i, memory) in self.memories.iter().enumerate() {
            imports.import(
                ENGINE,
                &snapshot_export("memory", memory.index),
                EntityType::Memory(wasm_encoder::MemoryType {
                    minimum: memory.engine,
                    maximum: None,
                    memory64: false,
                    shared: false,
                    page_size_log2: None,
                }),
            );
            memories.push((memory.index, i as u32));
        }
        let mut tables = Vec::new();
        for (i, table) in self.tables.iter().enumerate() {
            imports.import(
                ENGINE,
                &snapshot_export("table", table.index),
                EntityType::Table(wasm_encoder::TableType {
                    element_type: wasm_encoder::RefType::FUNCREF,
                    minimum: table.engine,
                    maximum: None,
                    table64: false,
                    shared: false,
                }),
            );
            tables.push(i as u32);
        }
        let mut code = RoundtripReencoder;
        for &(index, ty, _) in &self.globals {
            imports.import(
                ENGINE,
                &snapshot_export("global", index),
                EntityType::Global(wasm_encoder::GlobalType {
                    val_type: code.val_type(ty)?,
                    mutable: true,
                    shared: false,
                }),
            );
        }
        let local_memory = |engine: u32| {
            memories
                .iter()
                .find(|(e, _)| *e == engine)
                .map(|(_, local)| *local)
                .ok_or_else(|| format_err!("a data segment is for a memory the engine does not define"))
        };

        let mut start = Function::new([]);
        // Grow the memories and tables to the snapshot's sizes, from the
        // engine's (`memory.grow` and `table.grow` say -1 when they cannot).
        for (memory, (_, local)) in self.memories.iter().zip(&memories) {
            if memory.snapshot > memory.engine {
                start
                    .instruction(&Instruction::I32Const(memory.snapshot as i32))
                    .instruction(&Instruction::MemorySize(*local))
                    .instruction(&Instruction::I32Sub)
                    .instruction(&Instruction::MemoryGrow(*local));
                trap_if_minus_one(&mut start);
            }
        }
        for (table, local) in self.tables.iter().zip(&tables) {
            if table.snapshot > table.engine {
                start
                    .instruction(&Instruction::RefNull(wasm_encoder::HeapType::FUNC))
                    .instruction(&Instruction::I32Const(table.snapshot as i32))
                    .instruction(&Instruction::TableSize(*local))
                    .instruction(&Instruction::I32Sub)
                    .instruction(&Instruction::TableGrow(*local));
                trap_if_minus_one(&mut start);
            }
        }
        let mut data = DataSection::new();
        for (i, run) in self.data.iter().enumerate() {
            let i = i as u32;
            start
                .instruction(&Instruction::I32Const(run.offset as i32))
                .instruction(&Instruction::I32Const(0))
                .instruction(&Instruction::I32Const(run.bytes.len() as i32))
                .instruction(&Instruction::MemoryInit {
                    mem: local_memory(run.memory)?,
                    data_index: i,
                })
                .instruction(&Instruction::DataDrop(i));
            data.passive(run.bytes.iter().copied());
        }
        for (i, &(_, _, value)) in self.globals.iter().enumerate() {
            start.raw(value.iter().copied());
            start.instruction(&Instruction::GlobalSet(i as u32));
        }
        start.instruction(&Instruction::End);

        let mut module = wasm_encoder::Module::new();
        module.section(&types);
        module.section(&imports);
        let mut functions = FunctionSection::new();
        functions.function(0);
        module.section(&functions);
        module.section(&StartSection { function_index: 0 });
        module.section(&DataCountSection {
            count: self.data.len() as u32,
        });
        let mut codes = wasm_encoder::CodeSection::new();
        codes.function(&start);
        module.section(&codes);
        module.section(&data);
        Ok(module.finish())
    }
}

/// `if (x == -1) unreachable`, for the result of `memory.grow` or
/// `table.grow` on the stack.
fn trap_if_minus_one(f: &mut Function) {
    f.instruction(&Instruction::I32Const(-1))
        .instruction(&Instruction::I32Eq)
        .instruction(&Instruction::If(wasm_encoder::BlockType::Empty))
        .instruction(&Instruction::Unreachable)
        .instruction(&Instruction::End);
}

/// The bytes of the constant expression `expr` (`bytes`, its whole
/// encoding), without its `end`: a function body can run them to get the
/// same value, as long as they are plain constants.
fn constant<'a>(expr: &wasmparser::ConstExpr<'_>, bytes: &'a [u8]) -> Result<&'a [u8]> {
    let mut ops = expr.get_operators_reader();
    match ops.read()? {
        Operator::I32Const { .. }
        | Operator::I64Const { .. }
        | Operator::F32Const { .. }
        | Operator::F64Const { .. } => {}
        op => bail!("a mutable global of the engine starts as {op:?}, not a constant"),
    }
    if !matches!(ops.read()?, Operator::End) {
        bail!("a mutable global of the engine starts as an expression, not a constant");
    }
    Ok(&bytes[..bytes.len() - 1])
}

/// The value of an `i32.const` offset.
fn i32_constant(expr: &wasmparser::ConstExpr<'_>) -> Result<u32> {
    let mut ops = expr.get_operators_reader();
    match (ops.read()?, ops.read()?) {
        (Operator::I32Const { value }, Operator::End) => Ok(value as u32),
        _ => bail!("an offset in the engine is not an i32.const"),
    }
}

/// Zero, of type `ty`.
fn zero(ty: PValType) -> Result<ConstExpr> {
    Ok(match ty {
        PValType::I32 => ConstExpr::i32_const(0),
        PValType::I64 => ConstExpr::i64_const(0),
        PValType::F32 => ConstExpr::f32_const(0.0.into()),
        PValType::F64 => ConstExpr::f64_const(0.0.into()),
        ty => bail!("a mutable global of the engine has type {ty}"),
    })
}

/// The type of the core module `engine`, as a component imports it: its
/// imports and exports, with its function types.
fn module_type(engine: &[u8]) -> Result<ModuleType> {
    let mut ty = ModuleType::new();
    let mut code = RoundtripReencoder;
    let mut funcs: Vec<u32> = Vec::new();
    let mut entities = Vec::new();
    for payload in sections(engine)? {
        match payload {
            Payload::TypeSection(types) => {
                for group in types {
                    let group = group?;
                    if group.is_explicit_rec_group() {
                        bail!("the engine has a recursion group of types");
                    }
                    for sub in group.into_types() {
                        let func = match &sub.composite_type.inner {
                            wasmparser::CompositeInnerType::Func(func)
                                if sub.is_final && sub.supertype_idxs.is_empty() =>
                            {
                                func
                            }
                            _ => bail!("the engine has a type that is not a function type"),
                        };
                        let params: Vec<ValType> = func
                            .params()
                            .iter()
                            .map(|&t| code.val_type(t))
                            .collect::<Result<_, _>>()?;
                        let results: Vec<ValType> = func
                            .results()
                            .iter()
                            .map(|&t| code.val_type(t))
                            .collect::<Result<_, _>>()?;
                        ty.ty().function(params, results);
                    }
                }
            }
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    let import = import?;
                    if let TypeRef::Func(f) = import.ty {
                        funcs.push(f);
                    }
                    entities.push((Some(import.module), import.name, code.entity_type(import.ty)?));
                }
            }
            Payload::FunctionSection(functions) => {
                for f in functions {
                    funcs.push(f?);
                }
            }
            _ => {}
        }
    }
    // Exports need every kind's types: read them with a validator, which
    // knows them all.
    let types = wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
        .validate_all(engine)
        .map_err(|e| format_err!("the engine is not valid: {e}"))?;
    for (module, name, entity) in entities {
        ty.import(module.expect("an import"), name, entity);
    }
    for payload in sections(engine)? {
        if let Payload::ExportSection(exports) = payload {
            for export in exports {
                let export = export?;
                let entity = match export.kind {
                    ExternalKind::Func | ExternalKind::FuncExact => {
                        EntityType::Function(funcs[export.index as usize])
                    }
                    ExternalKind::Memory => {
                        EntityType::Memory(code.memory_type(types.as_ref().memory_at(export.index))?)
                    }
                    ExternalKind::Table => {
                        EntityType::Table(code.table_type(types.as_ref().table_at(export.index))?)
                    }
                    ExternalKind::Global => {
                        EntityType::Global(code.global_type(types.as_ref().global_at(export.index))?)
                    }
                    ExternalKind::Tag => bail!("the engine exports a tag"),
                };
                ty.export(export.name, entity);
            }
        }
    }
    Ok(ty)
}

/// The nested component `nested`, with its engine module (at
/// `module_range`) replaced by an alias of the top level's import, and the
/// `restore` module defined and instantiated right after the engine.
fn rewrite_nested(nested: &[u8], module_range: Range<usize>, restore: &[u8]) -> Result<Vec<u8>> {
    // Find the engine's module index and the core instance that
    // instantiates it, counting each index space at this level.
    let (mut modules, mut instances) = (0u32, 0u32);
    let mut engine_module = None;
    // The engine's instance, and the number of modules defined before the
    // section it is in ends (the restore module's index).
    let mut engine_instance: Option<(u32, u32)> = None;
    for payload in sections(nested)? {
        match payload {
            Payload::ModuleSection { unchecked_range, .. } => {
                if usize_range(&unchecked_range) == module_range {
                    engine_module = Some(modules);
                }
                modules += 1;
            }
            Payload::ComponentImportSection(imports) => {
                for import in imports {
                    if matches!(import?.ty, wasmparser::ComponentTypeRef::Module(_)) {
                        modules += 1;
                    }
                }
            }
            Payload::ComponentAliasSection(aliases) => {
                for alias in aliases {
                    match alias? {
                        wasmparser::ComponentAlias::Outer {
                            kind: wasmparser::ComponentOuterAliasKind::CoreModule,
                            ..
                        }
                        | wasmparser::ComponentAlias::InstanceExport {
                            kind: wasmparser::ComponentExternalKind::Module,
                            ..
                        } => modules += 1,
                        _ => {}
                    }
                }
            }
            Payload::InstanceSection(section) => {
                for instance in section {
                    if let wasmparser::Instance::Instantiate { module_index, .. } = instance?
                        && Some(module_index) == engine_module
                    {
                        if engine_instance.is_some() {
                            bail!("the engine is instantiated twice");
                        }
                        engine_instance = Some((instances, modules));
                    }
                    instances += 1;
                }
            }
            _ => {}
        }
    }
    let Some((engine_instance, restore_module)) = engine_instance else {
        bail!("the engine is never instantiated");
    };
    let mut rewriter = Rewriter {
        depth: 0,
        module_range,
        engine_instance,
        restore_module,
        restore,
        instances: 0,
    };
    let mut out = wasm_encoder::Component::new();
    rewriter
        .parse_component(&mut out, Parser::new(0), nested)
        .map_err(|e| format_err!("rewriting the engine's component: {e}"))?;
    Ok(out.finish())
}

/// Rewrites the nested component (see [`rewrite_nested`]): indices of core
/// instances after the engine's, and of modules from the restore module's
/// on, move up one, at the nested component's own level only.
struct Rewriter<'a> {
    /// How deep in the nested component it is: 0 at its own level.
    depth: u32,
    module_range: Range<usize>,
    engine_instance: u32,
    restore_module: u32,
    restore: &'a [u8],
    /// Core instances defined so far at the nested component's level.
    instances: u32,
}

impl Reencode for Rewriter<'_> {
    type Error = std::convert::Infallible;
}

impl ReencodeComponent for Rewriter<'_> {
    fn module_index(&mut self, index: u32) -> u32 {
        match self.depth == 0 && index >= self.restore_module {
            true => index + 1,
            false => index,
        }
    }

    fn outer_module_index(&mut self, count: u32, index: u32) -> u32 {
        match self.depth == count && index >= self.restore_module {
            true => index + 1,
            false => index,
        }
    }

    fn instance_index(&mut self, index: u32) -> u32 {
        match self.depth == 0 && index > self.engine_instance {
            true => index + 1,
            false => index,
        }
    }

    fn push_depth(&mut self) {
        self.depth += 1;
    }

    fn pop_depth(&mut self) {
        self.depth -= 1;
    }

    fn parse_component_submodule(
        &mut self,
        component: &mut wasm_encoder::Component,
        _parser: Parser,
        module: &[u8],
    ) -> Result<(), wasm_encoder::reencode::Error<Self::Error>> {
        // Modules go in as they are (they have no component indices).
        component.section(&RawSection {
            id: ComponentSectionId::CoreModule as u8,
            data: module,
        });
        Ok(())
    }

    fn parse_component_payload(
        &mut self,
        component: &mut wasm_encoder::Component,
        payload: Payload<'_>,
        whole: &[u8],
    ) -> Result<(), wasm_encoder::reencode::Error<Self::Error>> {
        if self.depth != 0 {
            return component_utils::parse_component_payload(self, component, payload, whole);
        }
        match payload {
            Payload::ModuleSection { unchecked_range, .. }
                if usize_range(&unchecked_range) == self.module_range =>
            {
                // The engine, from the top level's import (its core module 0).
                let mut aliases = wasm_encoder::ComponentAliasSection::new();
                aliases.alias(Alias::Outer {
                    kind: ComponentOuterAliasKind::CoreModule,
                    count: 1,
                    index: 0,
                });
                component.section(&aliases);
                Ok(())
            }
            Payload::InstanceSection(section) => {
                // Instances up to the engine's, the restore module and its
                // instance, then the rest.
                let first = self.instances;
                self.instances += section.count();
                let mut before = InstanceSection::new();
                let mut after = InstanceSection::new();
                for (i, instance) in section.into_iter().enumerate() {
                    let index = first + i as u32;
                    let target = match index <= self.engine_instance {
                        true => &mut before,
                        false => &mut after,
                    };
                    self.parse_instance(target, instance?)?;
                }
                let has_engine = (first..self.instances).contains(&self.engine_instance);
                if !before.is_empty() {
                    component.section(&before);
                }
                if has_engine {
                    component.section(&RawSection {
                        id: ComponentSectionId::CoreModule as u8,
                        data: self.restore,
                    });
                    let mut restore = InstanceSection::new();
                    restore.instantiate(
                        self.restore_module,
                        [(ENGINE, ModuleArg::Instance(self.engine_instance))],
                    );
                    component.section(&restore);
                }
                if !after.is_empty() {
                    component.section(&after);
                }
                Ok(())
            }
            payload => component_utils::parse_component_payload(self, component, payload, whole),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::split;
    use wasmtime::component::{Component, Linker};
    use wasmtime::{Config, Engine, Module, Store};

    /// A component shaped like a TypeScript app: a nested component with
    /// an engine module holding a snapshot (memory past the engine's size,
    /// a mutable global, active data, and a passive segment its code uses)
    /// and a bindings-like module that fills a table slot past the
    /// engine's own elements when it is instantiated. `sp`, `byte`,
    /// `pages` and `table` vary the snapshot (StarlingMonkey sizes the table
    /// for the world's bindings).
    fn app(sp: i32, byte: &str, pages: u32, table: u32) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(component
                (component $inner
                    (core module $main
                        (type $r (func (result i32)))
                        (memory (export "memory") {pages})
                        (table (export "table") {table} funcref)
                        (global $sp (mut i32) (i32.const {sp}))
                        (data (i32.const 16) "{byte}")
                        (data $tls "tls!")
                        (data (i32.const 140000) "far")
                        (elem (i32.const 0) $seven)
                        (func $seven (result i32) i32.const 7)
                        (func (export "read") (result i32)
                            global.get $sp
                            i32.const 16 i32.load8_u i32.add
                            i32.const 140000 i32.load8_u i32.add
                            i32.const 0 call_indirect (type $r) i32.add
                            i32.const 2 call_indirect (type $r) i32.add
                            memory.size i32.add)
                        (func (export "tls") (result i32)
                            i32.const 100 i32.const 0 i32.const 4 memory.init $tls
                            i32.const 102 i32.load8_u))
                    (core module $bindings
                        (import "env" "table" (table 1 funcref))
                        (elem (table 0) (i32.const 2) func $one)
                        (func $one (result i32) i32.const 1000))
                    (core instance $m (instantiate $main))
                    (core instance $b (instantiate $bindings (with "env" (instance $m))))
                    ;; Defined and instantiated after the engine: its index
                    ;; and its instance's move up one in the split.
                    (core module $late
                        (import "m" "read" (func $read (result i32)))
                        (func (export "late") (result i32) call $read i32.const 1 i32.add))
                    (core instance $l (instantiate $late (with "m" (instance $m))))
                    (func (export "read") (result u32) (canon lift (core func $l "late")))
                    (func (export "tls") (result u32) (canon lift (core func $m "tls"))))
                (instance $i (instantiate $inner))
                (export "read" (func $i "read"))
                (export "tls" (func $i "tls")))"#
        ))
        .unwrap()
    }

    /// What `read` and `tls` return in an instance of `component`, given
    /// `modules` (import name, core module) to link.
    fn run(engine: &Engine, component: &[u8], modules: &[(String, Vec<u8>)]) -> (u32, u32) {
        let component = Component::new(engine, component).unwrap();
        let mut linker = Linker::new(engine);
        for (name, module) in modules {
            let module = Module::new(engine, module).unwrap();
            linker.root().module(name, &module).unwrap();
        }
        let mut store = Store::new(engine, ());
        let instance = linker.instantiate(&mut store, &component).unwrap();
        let call = |store: &mut Store<()>, name: &str| {
            let f = instance.get_typed_func::<(), (u32,)>(&mut *store, name).unwrap();
            f.call(&mut *store, ()).unwrap().0
        };
        (call(&mut store, "read"), call(&mut store, "tls"))
    }

    #[test]
    fn split_apps_run_as_before_and_share_their_engine() {
        let mut config = Config::new();
        config.wasm_component_model(true);
        let engine = Engine::new(&config).unwrap();
        let a = app(1234, "A", 3, 3);
        let b = app(-5, "B", 3, 5);
        let (split_a, split_b) = (split(&a).unwrap(), split(&b).unwrap());
        assert_eq!(split_a.engine, split_b.engine, "both apps get the same engine");
        assert!(
            !split_a.engine.windows(3).any(|w| w == b"far"),
            "the engine has no snapshot data"
        );
        let name = squire_runtime::shared::import_name(&split_a.engine);
        // sp + 'A' + 'f' + 7 + 1000 + pages, + 1 from `late`
        let expected_a = (1234 + 65 + 102 + 7 + 1000 + 3 + 1, u32::from(b's'));
        assert_eq!(run(&engine, &a, &[]), expected_a);
        assert_eq!(
            run(
                &engine,
                &split_a.component,
                &[(name.clone(), split_a.engine.clone())]
            ),
            expected_a
        );
        let expected_b = ((-5i32 + 66 + 102 + 7 + 1000 + 3 + 1) as u32, u32::from(b's'));
        assert_eq!(run(&engine, &b, &[]), expected_b);
        assert_eq!(
            run(&engine, &split_b.component, &[(name, split_b.engine)]),
            expected_b
        );
    }

    #[test]
    fn components_without_a_nested_engine_are_refused() {
        let plain = wat::parse_str(r#"(component (core module (memory 1)))"#).unwrap();
        let err = split(&plain).err().unwrap();
        assert!(format!("{err}").contains("top level"), "{err}");
    }
}
