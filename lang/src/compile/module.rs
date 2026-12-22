//! The module a program compiles to: the runtime ([`rt`]) first, then what
//! the program adds. The runtime's sections are copied as they are, and
//! the program's items go after its items in each section, so nothing of
//! the runtime is renumbered: the compiler refers to it by the indices in
//! [`rt`], and its own types, functions, globals and data segments are
//! numbered after the runtime's.
//!
//! What nothing the module exports can reach is left out
//! ([`ModuleBuilder::finish`]): every program carries the whole runtime,
//! and most use a little of it (printing a string needs no float printer).
//! A function left out keeps its index, with a body that only traps, so
//! nothing is renumbered.
//!
//! The program's types are one recursive group, so they can refer to each
//! other in any order (a record can hold an option of itself).
//!
//! The module ends with a name section: the runtime's names, each starting
//! with `rt.`, and the program's (its functions, `fib` or
//! `List.map<Int, Str>`, their parameters and locals, its globals, and its
//! types and their fields). Engines show them in backtraces, and printing
//! the module as text shows them instead of indices.

use super::layout::Layout;
use super::rt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use wasm_encoder::{
    CodeSection, CompositeInnerType, CompositeType, ConstExpr, DataSection, ElementSection, Elements, Encode,
    ExportKind, ExportSection, FieldType, FuncType, Function, FunctionSection, GlobalSection, GlobalType,
    IndirectNameMap, Instruction, NameMap, NameSection, StructType, SubType, TypeSection, ValType,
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
    /// Functions: type, and body once generated.
    funcs: Vec<(u32, Option<FuncBody>)>,
    /// Functions that something other than code names (a global).
    roots: Vec<u32>,
    globals: Vec<(GlobalType, ConstExpr)>,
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

    /// Add a function of type `ty`, for its index; its body comes later.
    pub fn add_func(&mut self, ty: u32) -> u32 {
        self.funcs.push((ty, None));
        rt::count::funcs + self.funcs.len() as u32 - 1
    }

    pub fn define_func(&mut self, index: u32, body: FuncBody) {
        self.funcs[(index - rt::count::funcs) as usize].1 = Some(body);
    }

    /// Keep `func`: something other than code names it.
    pub fn keep(&mut self, func: u32) {
        self.roots.push(func);
    }

    pub fn add_global(&mut self, ty: GlobalType, init: ConstExpr) -> u32 {
        self.globals.push((ty, init));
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
            super::zero(super::reference(rt::ty::arr_str)),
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
        self.define_func(func, FuncBody::new([string], &code));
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

    /// The name section: the runtime's names and the program's, for the
    /// functions and data segments the module keeps (`live`, `live_data`:
    /// see [`Self::reached`]); one left out is a trap, with no name.
    fn name_section(&self, live: &[bool], live_data: &[bool]) -> NameSection {
        fn map<'a>(names: impl IntoIterator<Item = (u32, &'a str)>) -> NameMap {
            let mut map = NameMap::new();
            for (index, name) in names {
                map.append(index, name);
            }
            map
        }
        fn indirect(names: &BTreeMap<u32, BTreeMap<u32, String>>) -> IndirectNameMap {
            let mut out = IndirectNameMap::new();
            for (index, names) in names {
                out.append(*index, &map(names.iter().map(|(i, n)| (*i, n.as_str()))));
            }
            out
        }
        let rt_names = |names: &'static [(u32, &'static str)]| names.iter().map(|&(i, n)| (i, n));
        fn own(names: &BTreeMap<u32, String>) -> impl Iterator<Item = (u32, &str)> {
            names.iter().map(|(i, n)| (*i, n.as_str()))
        }
        let texts = self.text_func.map(|_| (rt::count::datas, "texts"));
        // The subsections in the order the spec gives them.
        // Every function the program adds has a name (a tool tells the
        // program's from the runtime's by it): `func.N` if none better.
        let mut funcs = self.names.funcs.clone();
        for i in 0..self.funcs.len() as u32 {
            let index = rt::count::funcs + i;
            funcs.entry(index).or_insert_with(|| format!("func.{index}"));
        }
        // The runtime's print, an import, is always there.
        let kept = |index: u32| index == 0 || live.get(index as usize) == Some(&true);
        funcs.retain(|&index, _| kept(index));
        let mut locals = self.names.locals.clone();
        locals.retain(|&index, _| kept(index));
        let rt_funcs = rt_names(rt::names::FUNCS).filter(|&(index, _)| kept(index));
        let rt_datas =
            rt_names(rt::names::DATAS).filter(|&(index, _)| live_data.get(index as usize) != Some(&false));
        let mut section = NameSection::new();
        section.functions(&map(rt_funcs.chain(own(&funcs))));
        section.locals(&indirect(&locals));
        section.types(&map(rt_names(rt::names::TYPES).chain(own(&self.names.types))));
        section.globals(&map(own(&self.names.globals)));
        section.data(&map(rt_datas.chain(texts)));
        section.fields(&indirect(&self.all_fields()));
        section.tags(&map(rt_names(rt::names::TAGS)));
        section
    }

    /// The finished module.
    pub fn finish(mut self) -> Result<Vec<u8>, String> {
        if let Some((_, made)) = self.text_func {
            self.globals[(made - rt::count::globals) as usize].1 = ConstExpr::extended([
                Instruction::I32Const(self.text_at.len() as i32),
                Instruction::ArrayNewDefault(rt::ty::arr_str),
            ]);
        }
        let (live, live_data) = self.reached()?;
        let names = self.name_section(&live, &live_data);
        let mut types = TypeSection::new();
        let group: Vec<SubType> = self
            .types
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
        let mut functions = FunctionSection::new();
        let mut code = CodeSection::new();
        let mut trap = Function::new([]);
        trap.instruction(&Instruction::Unreachable);
        trap.instruction(&Instruction::End);
        for (i, (ty, body)) in self.funcs.iter().enumerate() {
            functions.function(match ty.checked_sub(PLAIN) {
                Some(plain) => plain_base + plain,
                None => *ty,
            });
            let Some(body) = body else {
                return Err("a function was never generated".into());
            };
            code.function(if live[rt::count::funcs as usize + i] {
                &body.code
            } else {
                &trap
            });
        }
        // The runtime's code and data, but what nothing reaches.
        let mut rt_code = Vec::new();
        for (i, &(start, end, _, _)) in rt::CODE.iter().enumerate() {
            if live[1 + i] {
                rt_code.extend_from_slice(&rt_items(10)[start..end]);
            } else {
                trap.encode(&mut rt_code);
            }
        }
        let mut rt_data = Vec::new();
        for (i, &(start, end, _)) in rt::DATA.iter().enumerate() {
            if live_data[i] {
                rt_data.extend_from_slice(&rt_items(11)[start..end]);
            } else {
                // An empty passive segment.
                rt_data.extend_from_slice(&[0x01, 0x00]);
            }
        }
        let mut globals = GlobalSection::new();
        for (ty, init) in &self.globals {
            globals.global(*ty, init);
        }
        let mut exports = ExportSection::new();
        for (name, func) in &self.exports {
            exports.export(name, ExportKind::Func, *func);
        }
        let mut elements = ElementSection::new();
        if !self.declared.is_empty() {
            let funcs: Vec<u32> = self.declared.iter().copied().collect();
            elements.declared(Elements::Functions(funcs.into()));
        }
        let mut data = DataSection::new();
        if self.text_func.is_some() {
            data.passive(self.texts.iter().copied());
        }
        let mine: HashMap<u8, (u32, Vec<u8>)> = [
            (1, items(&types)),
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
            let rt_items = match id {
                10 => &rt_code[..],
                11 => &rt_data[..],
                _ => rt_items,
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
        wasm_encoder::Section::append_to(&names, &mut out);
        Ok(out)
    }
}

impl ModuleBuilder {
    /// Which functions (the runtime's and the program's) and which of the
    /// runtime's data segments what the module exports can reach.
    fn reached(&self) -> Result<(Vec<bool>, Vec<bool>), String> {
        let rt_funcs = rt::count::funcs as usize;
        let mut live = vec![false; rt_funcs + self.funcs.len()];
        // Active segments are always written.
        let mut live_data: Vec<bool> = rt::DATA.iter().map(|&(_, _, passive)| !passive).collect();
        let mut work: Vec<u32> = rt::ROOTS
            .iter()
            .copied()
            .chain(self.roots.iter().copied())
            .collect();
        work.extend(self.exports.iter().map(|(_, f)| *f));
        while let Some(func) = work.pop() {
            let func = func as usize;
            match live.get_mut(func) {
                Some(true) => continue,
                Some(l) => *l = true,
                None => return Err(format!("no function {func}")),
            }
            let (funcs, datas) = match func.checked_sub(rt_funcs) {
                Some(i) => match &self.funcs[i].1 {
                    Some(body) => (&body.funcs[..], &body.datas[..]),
                    None => return Err("a function was never generated".into()),
                },
                // The runtime's print is an import.
                None if func == 0 => (&[][..], &[][..]),
                None => {
                    let (_, _, funcs, datas) = rt::CODE[func - 1];
                    (funcs, datas)
                }
            };
            work.extend_from_slice(funcs);
            for &data in datas {
                if let Some(l) = live_data.get_mut(data as usize) {
                    *l = true;
                }
            }
        }
        Ok((live, live_data))
    }
}

/// The runtime's items of section `id`.
fn rt_items(id: u8) -> &'static [u8] {
    rt::SECTIONS.iter().find(|s| s.0 == id).map_or(&[], |s| s.2)
}

/// A function's code, and what it uses: the functions it calls or names,
/// and the data segments it reads.
pub struct FuncBody {
    code: Function,
    funcs: Vec<u32>,
    datas: Vec<u32>,
}

impl FuncBody {
    /// A function with `locals` and the instructions `code` (without the
    /// last `end`).
    pub fn new(locals: impl IntoIterator<Item = ValType>, code: &[Instruction]) -> FuncBody {
        let mut f = Function::new_with_locals_types(locals);
        let mut funcs = Vec::new();
        let mut datas = Vec::new();
        for i in code {
            match *i {
                Instruction::Call(func) | Instruction::ReturnCall(func) | Instruction::RefFunc(func) => {
                    funcs.push(func)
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
            f.instruction(i);
        }
        f.instruction(&Instruction::End);
        FuncBody {
            code: f,
            funcs,
            datas,
        }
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
