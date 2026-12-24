//! The module a program compiles to: the runtime ([`rt`]) first, then what
//! the program adds. The runtime's sections are copied as they are, and
//! the program's items go after its items in each section, so the runtime's
//! types, globals and data segments keep the indices in [`rt`], and the
//! program's own are numbered after them.
//!
//! Functions are another matter: every program carries the runtime, and most
//! use a little of it (printing a string needs no float printer), so what
//! nothing the module exports can reach is left out. While code is generated,
//! functions have stand-in indices: the runtime's those in [`rt`], and the
//! program's the ones after them. [`ModuleBuilder::finish`] numbers the
//! functions that the module has, its imports first, and writes those numbers
//! in the code, which says where it names a function ([`Code`]).
//!
//! A data segment of the runtime that is left out keeps its index, but is
//! empty.
//!
//! The program's types are one recursive group, so they can refer to each
//! other in any order (a record can hold an option of itself).
//!
//! A program's module ends with a name section: the runtime's names, each
//! starting with `rt.`, and the program's (its functions, `fib` or
//! `List.map<Int, Str>`, their parameters and locals, its globals, and its
//! types and their fields). Engines show them in backtraces, and printing
//! the module as text shows them instead of indices.

use super::layout::Layout;
use super::rt;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use wasm_encoder::{
    CodeSection, CompositeInnerType, CompositeType, ConstExpr, DataSection, ElementSection, Elements, Encode,
    EntityType, ExportKind, ExportSection, FieldType, FuncType, Function, FunctionSection, GlobalSection,
    GlobalType, ImportSection, IndirectNameMap, Instruction, NameMap, NameSection, StructType, SubType,
    TypeSection, ValType,
};

#[derive(Default)]
pub struct ModuleBuilder {
    /// The program's types, by index from the runtime's last: reserved
    /// (`None`) until defined, so a type can refer to itself.
    types: Vec<Option<SubType>>,
    /// The layouts of the structs whose fields are not kept as code
    /// handles them.
    layouts: HashMap<u32, Layout>,
    func_types: HashMap<(Vec<ValType>, Vec<ValType>), u32>,
    /// Functions: type, and code once generated.
    funcs: Vec<(u32, Option<Code>)>,
    /// The functions that are imports, with their module and name.
    imports: Vec<(u32, String, String)>,
    print: Print,
    /// Globals: type, and the code of the value they start with.
    globals: Vec<(GlobalType, Code)>,
    /// The program's texts, one after another: its one data segment.
    texts: Vec<u8>,
    /// Each distinct text's number, and where it starts in `texts`.
    text_at: HashMap<Vec<u8>, (u32, u32)>,
    /// The function that gives a text's string ([`Self::text`]), and the
    /// global with the strings made so far.
    text_func: Option<(u32, u32)>,
    /// Functions that `ref.func` names: they must be declared.
    declared: BTreeSet<u32>,
    exports: Vec<(String, u32)>,
    /// Function types each in a recursion group of their own, after the
    /// program's group: those of the functions the component model lifts
    /// and lowers (a file's exports and imports), whose types must be
    /// the plain ones it makes. Numbered from [`PLAIN`] until `finish`.
    plain: Vec<(Vec<ValType>, Vec<ValType>)>,
    names: Names,
}

/// What the runtime's `print` is, which is function 0 in [`rt`].
#[derive(Default)]
enum Print {
    /// The runtime's own import: a program's console.
    #[default]
    Console,
    /// This function: a world's console.
    Func(u32),
    /// A function that does nothing.
    Nowhere,
}

/// The program's names, by index.
#[derive(Default)]
struct Names {
    funcs: BTreeMap<u32, String>,
    locals: BTreeMap<u32, BTreeMap<u32, String>>,
    types: BTreeMap<u32, String>,
    fields: BTreeMap<u32, Vec<String>>,
    globals: BTreeMap<u32, String>,
}

/// Where [`ModuleBuilder::plain_func_type`]'s stand-in indices start.
const PLAIN: u32 = 0x4000_0000;

impl ModuleBuilder {
    /// Reserve a type's index, to [`define_type`](Self::define_type) later.
    pub fn reserve_type(&mut self) -> u32 {
        self.types.push(None);
        rt::count::types + self.types.len() as u32 - 1
    }

    pub fn define_type(&mut self, index: u32, ty: SubType) {
        self.types[(index - rt::count::types) as usize] = Some(ty);
    }

    /// Define the struct type `index`, whose fields are kept as `layout`
    /// says: final, or open to subtypes, and its supertype.
    pub fn define_struct(&mut self, index: u32, layout: Layout, is_final: bool, supertype: Option<u32>) {
        let fields = layout.stored().into();
        let ty = CompositeInnerType::Struct(StructType { fields });
        self.define_type(index, sub(ty, is_final, supertype));
        self.layouts.insert(index, layout);
    }

    /// The layouts of the structs that have one.
    pub fn layouts(&self) -> &HashMap<u32, Layout> {
        &self.layouts
    }

    pub fn add_type(&mut self, ty: SubType) -> u32 {
        let index = self.reserve_type();
        self.define_type(index, ty);
        index
    }

    /// A struct type: final, or open to subtypes, and its supertype.
    pub fn struct_type(&mut self, fields: Vec<FieldType>, is_final: bool, supertype: Option<u32>) -> u32 {
        self.add_type(sub(
            CompositeInnerType::Struct(StructType {
                fields: fields.into(),
            }),
            is_final,
            supertype,
        ))
    }

    /// A function type, made once for each signature.
    pub fn func_type(&mut self, params: Vec<ValType>, results: Vec<ValType>) -> u32 {
        let key = (params, results);
        if let Some(&index) = self.func_types.get(&key) {
            return index;
        }
        let index = self.add_type(sub(
            CompositeInnerType::Func(FuncType::new(key.0.iter().copied(), key.1.iter().copied())),
            true,
            None,
        ));
        self.func_types.insert(key, index);
        index
    }

    /// A function type in a recursion group of its own (see
    /// [`plain`](Self::plain)), for a function's type only: its index is a
    /// stand-in until [`finish`](Self::finish).
    pub fn plain_func_type(&mut self, params: Vec<ValType>, results: Vec<ValType>) -> u32 {
        let key = (params, results);
        let index = match self.plain.iter().position(|t| *t == key) {
            Some(i) => i,
            None => {
                self.plain.push(key);
                self.plain.len() - 1
            }
        };
        PLAIN + index as u32
    }

    /// Add a function of type `ty`, for its index; its code comes later.
    pub fn add_func(&mut self, ty: u32) -> u32 {
        self.funcs.push((ty, None));
        rt::count::funcs + self.funcs.len() as u32 - 1
    }

    pub fn define_func(&mut self, index: u32, code: Code) {
        self.funcs[(index - rt::count::funcs) as usize].1 = Some(code);
    }

    /// Make the function `index`, the runtime's or the program's, the import
    /// `name` of `module`: code it has is left out.
    pub fn import(&mut self, index: u32, module: impl Into<String>, name: impl Into<String>) {
        self.imports.push((index, module.into(), name.into()));
    }

    /// Print with `func`, or nowhere, in place of the runtime's own import.
    pub fn print_to(&mut self, func: Option<u32>) {
        self.print = func.map_or(Print::Nowhere, Print::Func);
    }

    /// Add a global that starts with the value `init` gives.
    pub fn add_global(&mut self, ty: GlobalType, init: &[Instruction]) -> u32 {
        self.globals.push((ty, Code::expr(init)));
        rt::count::globals + self.globals.len() as u32 - 1
    }

    /// The text `bytes` among the program's texts (one of each distinct
    /// text): its number and where it starts, and the function that gives
    /// its string, given those and its length.
    ///
    /// Every string constant calls that one function, which makes each
    /// string once and keeps it: strings never change, so a constant is not
    /// a new string each time code comes past it. `array.new_data` in its
    /// place would be shorter WebAssembly, but about 450 bytes of native
    /// code: an allocation, a copy, and a check for each way they can fail.
    pub fn text(&mut self, bytes: &[u8]) -> (u32, u32, u32) {
        let next = (self.text_at.len() as u32, self.texts.len() as u32);
        let (number, at) = match self.text_at.get(bytes) {
            Some(&place) => place,
            None => {
                self.texts.extend_from_slice(bytes);
                self.text_at.insert(bytes.to_vec(), next);
                next
            }
        };
        (number, at, self.text_func())
    }

    fn text_func(&mut self) -> u32 {
        // The global's array holds each text's string, by number, or null
        // until something first asks for it.
        if let Some((func, _)) = self.text_func {
            return func;
        }
        let string = super::reference(rt::ty::bytes);
        let made = self.add_global(
            GlobalType {
                val_type: super::reference(rt::ty::arr_str),
                mutable: false,
                shared: false,
            },
            // `finish` knows how many texts there are.
            &[super::zero(super::reference(rt::ty::arr_str))],
        );
        self.name_global(made, "texts");
        let ty = self.func_type(vec![ValType::I32; 3], vec![string]);
        let func = self.add_func(ty);
        let (number, at, len, text) = (0, 1, 2, 3);
        let code = [
            Instruction::GlobalGet(made),
            Instruction::LocalGet(number),
            Instruction::ArrayGet(rt::ty::arr_str),
            Instruction::LocalTee(text),
            Instruction::RefIsNull,
            Instruction::If(wasm_encoder::BlockType::Empty),
            Instruction::GlobalGet(made),
            Instruction::LocalGet(number),
            Instruction::LocalGet(at),
            Instruction::LocalGet(len),
            Instruction::ArrayNewData {
                array_type_index: rt::ty::bytes,
                array_data_index: rt::count::datas,
            },
            Instruction::LocalTee(text),
            Instruction::ArraySet(rt::ty::arr_str),
            Instruction::End,
            Instruction::LocalGet(text),
        ];
        self.define_func(func, Code::func([string], &code));
        self.name_func(func, "text");
        self.name_locals(
            func,
            [(number, "number"), (at, "at"), (len, "len"), (text, "text")]
                .map(|(local, name)| (local, name.to_string()))
                .into(),
        );
        self.text_func = Some((func, made));
        func
    }

    /// Note that `ref.func` names `func`.
    pub fn declare(&mut self, func: u32) {
        self.declared.insert(func);
    }

    pub fn export_func(&mut self, name: &str, func: u32) {
        self.exports.push((name.into(), func));
    }

    /// Name the function `index`.
    pub fn name_func(&mut self, index: u32, name: impl Into<String>) {
        self.names.funcs.insert(index, name.into());
    }

    /// Name the function `index`'s parameters and locals.
    pub fn name_locals(&mut self, index: u32, names: BTreeMap<u32, String>) {
        if !names.is_empty() {
            self.names.locals.insert(index, names);
        }
    }

    /// Name the type `index`, and its fields (a struct's, in the order
    /// the compiler lists them).
    pub fn name_type(&mut self, index: u32, name: impl Into<String>, fields: &[&str]) {
        self.names.types.insert(index, name.into());
        if !fields.is_empty() {
            let fields = fields.iter().map(|f| f.to_string()).collect();
            self.names.fields.insert(index, fields);
        }
    }

    pub fn name_global(&mut self, index: u32, name: impl Into<String>) {
        self.names.globals.insert(index, name.into());
    }

    /// The runtime's field names, then the program's, where its structs
    /// have those fields.
    fn all_fields(&self) -> BTreeMap<u32, BTreeMap<u32, String>> {
        let mut out: BTreeMap<u32, BTreeMap<u32, String>> = BTreeMap::new();
        for &(ty, field, name) in rt::names::FIELDS {
            out.entry(ty).or_default().insert(field, name.to_string());
        }
        for (&ty, names) in &self.names.fields {
            let names = names.iter().enumerate().map(|(i, name)| {
                let at = self.layouts.get(&ty).map_or(i as u32, |layout| layout.at(i));
                (at, name.clone())
            });
            out.insert(ty, names.collect());
        }
        out
    }

    /// The name section: the runtime's names and the program's, for what the
    /// module keeps.
    fn name_section(&self, kept: &Kept) -> NameSection {
        fn map<'a>(names: impl IntoIterator<Item = (u32, &'a str)>) -> NameMap {
            let mut map = NameMap::new();
            for (index, name) in names {
                map.append(index, name);
            }
            map
        }
        fn indirect<'a>(names: impl Iterator<Item = (u32, &'a BTreeMap<u32, String>)>) -> IndirectNameMap {
            let mut out = IndirectNameMap::new();
            for (index, names) in names {
                out.append(index, &map(names.iter().map(|(i, n)| (*i, n.as_str()))));
            }
            out
        }
        let rt_names = |names: &'static [(u32, &'static str)]| names.iter().map(|&(i, n)| (i, n));
        fn own(names: &BTreeMap<u32, String>) -> impl Iterator<Item = (u32, &str)> {
            names.iter().map(|(i, n)| (*i, n.as_str()))
        }
        // By the indices the module has. A world's console can be the
        // runtime's `print` too: its own name goes first.
        let mut funcs: BTreeMap<u32, String> = BTreeMap::new();
        for (index, name) in own(&self.names.funcs).chain(rt_names(rt::names::FUNCS)) {
            if let Some(index) = kept.funcs[index as usize] {
                funcs.entry(index).or_insert_with(|| name.to_string());
            }
        }
        // Every function has a name (a tool tells the program's from the
        // runtime's by it): `func.N` if none better.
        for &index in kept.funcs[rt::count::funcs as usize..].iter().flatten() {
            funcs.entry(index).or_insert_with(|| format!("func.{index}"));
        }
        // Imports have no locals, so these stay in order.
        let locals = self.names.locals.iter();
        let locals = locals.filter_map(|(&index, names)| Some((kept.funcs[index as usize]?, names)));
        let rt_datas = rt_names(rt::names::DATAS).filter(|&(index, _)| kept.datas[index as usize]);
        let texts = self.text_func.map(|_| (rt::count::datas, "texts"));
        // The subsections in the order the spec gives them.
        let mut section = NameSection::new();
        section.functions(&map(own(&funcs)));
        section.locals(&indirect(locals));
        section.types(&map(rt_names(rt::names::TYPES).chain(own(&self.names.types))));
        section.globals(&map(own(&self.names.globals)));
        section.data(&map(rt_datas.chain(texts)));
        section.fields(&indirect(
            self.all_fields().iter().map(|(&ty, names)| (ty, names)),
        ));
        section.tags(&map(rt_names(rt::names::TAGS)));
        section
    }

    /// The finished module, which ends with its names if `named`.
    pub fn finish(mut self, named: bool) -> Result<Vec<u8>, String> {
        if let Some((_, made)) = self.text_func {
            self.globals[(made - rt::count::globals) as usize].1 = Code::expr(&[
                Instruction::I32Const(self.text_at.len() as i32),
                Instruction::ArrayNewDefault(rt::ty::arr_str),
            ]);
        }
        // The component model calls it for room in memory.
        self.export_func("cabi_realloc", rt::func::cabi_realloc);
        let kept = self.kept()?;
        let names = named.then(|| self.name_section(&kept));
        let mut types = TypeSection::new();
        let group: Vec<SubType> = std::mem::take(&mut self.types)
            .into_iter()
            .map(|ty| ty.ok_or_else(|| "a type was never defined".to_string()))
            .collect::<Result<_, _>>()?;
        let plain_base = rt::count::types + group.len() as u32;
        if !group.is_empty() {
            types.ty().rec(group);
        }
        for (params, results) in &self.plain {
            types
                .ty()
                .function(params.iter().copied(), results.iter().copied());
        }
        // The type of the function `index`, as the module numbers it.
        let type_of = |index: u32| {
            let ty = self.function(index).0;
            match ty.checked_sub(PLAIN) {
                Some(plain) => plain_base + plain,
                None => ty,
            }
        };
        let mut imports = ImportSection::new();
        for (index, module, name) in &self.imports {
            imports.import(module, name, EntityType::Function(type_of(*index)));
        }
        let mut functions = FunctionSection::new();
        let mut code = CodeSection::new();
        for &index in &kept.defined {
            functions.function(type_of(index));
            match self.function(index).1 {
                Some(body) => code.raw(&body.numbered(&kept.funcs)?),
                // `print`, printing nowhere.
                None => code.raw(&Code::func([], &[]).bytes),
            };
        }
        // The runtime's data, but what nothing reaches.
        let mut rt_data = Vec::new();
        for (&(start, end, _), kept) in rt::DATA.iter().zip(&kept.datas) {
            if *kept {
                rt_data.extend_from_slice(&rt_items(11)[start..end]);
            } else {
                // An empty passive segment.
                rt_data.extend_from_slice(&[0x01, 0x00]);
            }
        }
        let mut globals = GlobalSection::new();
        for (ty, init) in &self.globals {
            globals.global(*ty, &ConstExpr::raw(init.as_ref().numbered(&kept.funcs)?));
        }
        let mut exports = ExportSection::new();
        for (name, func) in &self.exports {
            exports.export(name, ExportKind::Func, kept.func(*func)?);
        }
        let mut elements = ElementSection::new();
        let declared = self.declared.iter();
        let declared: Vec<u32> = declared.filter_map(|&func| kept.funcs[func as usize]).collect();
        if !declared.is_empty() {
            elements.declared(Elements::Functions(declared.into()));
        }
        let mut data = DataSection::new();
        if self.text_func.is_some() {
            data.passive(self.texts.iter().copied());
        }
        let mine: HashMap<u8, (u32, Vec<u8>)> = [
            (1, items(&types)),
            (2, items(&imports)),
            (3, items(&functions)),
            (6, items(&globals)),
            (7, items(&exports)),
            (9, items(&elements)),
            (10, items(&code)),
            (11, items(&data)),
            (12, (u32::from(self.text_func.is_some()), Vec::new())),
        ]
        .into_iter()
        .collect();

        let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let mut written = BTreeSet::new();
        // The runtime's sections, in its order, each with ours after.
        for &(id, count, rt_items) in rt::SECTIONS {
            written.insert(id);
            let (n, ours) = mine.get(&id).map_or((0, &[][..]), |(n, b)| (*n, &b[..]));
            let (count, rt_items) = match id {
                // The runtime's functions are among ours, and its import
                // is `print`.
                3 | 10 => (0, &[][..]),
                2 if !matches!(self.print, Print::Console) => (0, &[][..]),
                11 => (count, &rt_data[..]),
                _ => (count, rt_items),
            };
            let mut content = Vec::new();
            (count + n).encode(&mut content);
            content.extend_from_slice(rt_items);
            content.extend_from_slice(ours);
            out.push(id);
            content.len().encode(&mut out);
            out.extend_from_slice(&content);
        }
        // The runtime has every section the program adds to.
        for id in mine.keys() {
            if !written.contains(id) && mine[id].0 > 0 {
                return Err(format!("the runtime has no section {id} to add to"));
            }
        }
        if let Some(names) = names {
            wasm_encoder::Section::append_to(&names, &mut out);
        }
        Ok(out)
    }
}

/// What the module has of the functions and the runtime's data segments.
struct Kept {
    /// Each function's index in the module, by its stand-in, if it is there.
    funcs: Vec<Option<u32>>,
    /// The stand-ins of the functions the module defines, in their order.
    defined: Vec<u32>,
    datas: Vec<bool>,
}

impl Kept {
    fn func(&self, func: u32) -> Result<u32, String> {
        number(&self.funcs, func)
    }
}

/// The index in the module of the function with the stand-in `func`.
fn number(funcs: &[Option<u32>], func: u32) -> Result<u32, String> {
    let index = funcs.get(func as usize).copied().flatten();
    index.ok_or_else(|| format!("the module has no function {func}"))
}

impl ModuleBuilder {
    /// The type and the code of the function `index`; the runtime's `print`
    /// has no code.
    fn function(&self, index: u32) -> (u32, Option<CodeRef<'_>>) {
        if let Some(i) = index.checked_sub(rt::count::funcs) {
            let (ty, code) = &self.funcs[i as usize];
            return (*ty, code.as_ref().map(Code::as_ref));
        }
        match index.checked_sub(1) {
            None => (rt::PRINT_TYPE, None),
            Some(i) => {
                let func = &rt::FUNCS[i as usize];
                let code = CodeRef {
                    bytes: &rt_items(10)[func.start..func.end],
                    funcs: func.funcs,
                    datas: func.datas,
                };
                (func.ty, Some(code))
            }
        }
    }

    /// Number the module's functions: its imports, and what the module
    /// exports or its globals start with can reach.
    fn kept(&self) -> Result<Kept, String> {
        let count = rt::count::funcs + self.funcs.len() as u32;
        let imported: HashSet<u32> = self.imports.iter().map(|(index, ..)| *index).collect();
        for (i, (_, code)) in self.funcs.iter().enumerate() {
            if code.is_none() && !imported.contains(&(rt::count::funcs + i as u32)) {
                return Err("a function was never generated".into());
            }
        }
        let mut live = vec![false; count as usize];
        // Active segments are always written.
        let mut datas: Vec<bool> = rt::DATA.iter().map(|&(_, _, passive)| !passive).collect();
        let mut work: Vec<u32> = self.exports.iter().map(|(_, func)| *func).collect();
        for (_, init) in &self.globals {
            work.extend(init.as_ref().uses());
        }
        while let Some(func) = work.pop() {
            match live.get_mut(func as usize) {
                Some(true) => continue,
                Some(l) => *l = true,
                None => return Err(format!("no function {func}")),
            }
            if imported.contains(&func) {
                continue;
            }
            if let Some(code) = self.function(func).1 {
                work.extend(code.uses());
                for &data in code.datas {
                    // The program's texts come after the runtime's.
                    if let Some(kept) = datas.get_mut(data as usize) {
                        *kept = true;
                    }
                }
            }
        }

        let mut funcs = vec![None; count as usize];
        let mut next = 0;
        let mut add = |funcs: &mut Vec<Option<u32>>, func: u32| {
            funcs[func as usize] = Some(next);
            next += 1;
        };
        if matches!(self.print, Print::Console) {
            add(&mut funcs, 0);
        }
        for (func, ..) in &self.imports {
            add(&mut funcs, *func);
        }
        if let Print::Func(func) = self.print {
            funcs[0] = Some(number(&funcs, func)?);
        }
        let mut defined = Vec::new();
        for func in 0..count {
            if live[func as usize] && funcs[func as usize].is_none() {
                add(&mut funcs, func);
                defined.push(func);
            }
        }
        Ok(Kept {
            funcs,
            defined,
            datas,
        })
    }
}

/// The runtime's items of section `id`.
fn rt_items(id: u8) -> &'static [u8] {
    rt::SECTIONS.iter().find(|s| s.0 == id).map_or(&[], |s| s.2)
}

/// Code, and what it uses: a function's locals and instructions, or the
/// instructions that give a global its first value.
pub struct Code {
    /// Its functions are named by their stand-ins.
    bytes: Vec<u8>,
    /// Where in `bytes` the index of a function is.
    funcs: Vec<u32>,
    /// The data segments it reads.
    datas: Vec<u32>,
}

/// A [`Code`], or a function of the runtime ([`rt::Func`]).
struct CodeRef<'a> {
    bytes: &'a [u8],
    funcs: &'a [u32],
    datas: &'a [u32],
}

impl Code {
    /// A function with `locals` and the instructions `code` (without the
    /// last `end`).
    pub fn func(locals: impl IntoIterator<Item = ValType>, code: &[Instruction]) -> Code {
        let mut out = Code::of(Function::new_with_locals_types(locals).into_raw_body(), code);
        Instruction::End.encode(&mut out.bytes);
        out
    }

    /// The instructions `code`, which give a value, without an `end`.
    fn expr(code: &[Instruction]) -> Code {
        Code::of(Vec::new(), code)
    }

    /// `bytes`, and then the instructions `code`.
    fn of(mut bytes: Vec<u8>, code: &[Instruction]) -> Code {
        let mut funcs = Vec::new();
        let mut datas = Vec::new();
        for i in code {
            match *i {
                // The index comes after the instruction's one byte.
                Instruction::Call(_) | Instruction::ReturnCall(_) | Instruction::RefFunc(_) => {
                    funcs.push(bytes.len() as u32 + 1)
                }
                Instruction::MemoryInit { data_index, .. }
                | Instruction::DataDrop(data_index)
                | Instruction::ArrayNewData {
                    array_data_index: data_index,
                    ..
                }
                | Instruction::ArrayInitData {
                    array_data_index: data_index,
                    ..
                } => datas.push(data_index),
                _ => {}
            }
            i.encode(&mut bytes);
        }
        Code { bytes, funcs, datas }
    }

    fn as_ref(&self) -> CodeRef<'_> {
        CodeRef {
            bytes: &self.bytes,
            funcs: &self.funcs,
            datas: &self.datas,
        }
    }
}

impl CodeRef<'_> {
    /// The functions it calls or names, by their stand-ins.
    fn uses(&self) -> impl Iterator<Item = u32> {
        self.funcs.iter().map(|&at| leb(self.bytes, &mut (at as usize)))
    }

    /// Its bytes, with each function's index in the module (`funcs`, by
    /// stand-in).
    fn numbered(&self, funcs: &[Option<u32>]) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(self.bytes.len());
        let mut done = 0;
        for &at in self.funcs {
            let mut at = at as usize;
            out.extend_from_slice(&self.bytes[done..at]);
            number(funcs, leb(self.bytes, &mut at))?.encode(&mut out);
            done = at;
        }
        out.extend_from_slice(&self.bytes[done..]);
        Ok(out)
    }
}

/// A section's items, without its id, size or count, and their count.
fn items(section: &impl Encode) -> (u32, Vec<u8>) {
    let mut bytes = Vec::new();
    section.encode(&mut bytes);
    let mut at = 0;
    let _size = leb(&bytes, &mut at);
    let count = leb(&bytes, &mut at);
    (count, bytes[at..].to_vec())
}

fn leb(bytes: &[u8], at: &mut usize) -> u32 {
    let mut value = 0u32;
    let mut shift = 0;
    loop {
        let byte = bytes[*at];
        *at += 1;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

pub fn sub(inner: CompositeInnerType, is_final: bool, supertype: Option<u32>) -> SubType {
    SubType {
        is_final,
        supertype_idxs: supertype.into_iter().collect(),
        composite_type: CompositeType {
            inner,
            shared: false,
            descriptor: None,
            describes: None,
        },
    }
}
