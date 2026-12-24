//! What goes in the module a program compiles to, as the code generator adds
//! it, for `lang/parser/module.sq` to write: the runtime ([`rt`]) first,
//! whose types, globals and data segments keep the indices in [`rt`], then the
//! program's own, numbered after them.
//!
//! While code is generated, functions have stand-in indices: the runtime's
//! those in [`rt`], and the program's the ones after them. That module leaves
//! out the functions that nothing can reach, numbers the others, and writes
//! those numbers in the code, which says where it names a function ([`Code`]).
//!
//! The program's types are one recursive group, so they can refer to each
//! other in any order (a record can hold an option of itself).
//!
//! The names are those of the program's functions (`fib` or
//! `List.map<Int, Str>`), their parameters and locals, its globals, and its
//! types and their fields.

use super::layout::Layout;
use super::rt;
pub use crate::front::wire::Code;
use crate::front::{LONGEST, wire};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use wasm_encoder::{
    CompositeInnerType, CompositeType, Encode, FieldType, FuncType, Function, GlobalType, Instruction,
    StructType, SubType, TypeSection, ValType,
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
    imports: Vec<wire::HostFunc>,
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
        self.imports.push(wire::HostFunc {
            func: index,
            module: module.into(),
            name: name.into(),
        });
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

    /// The finished module, which ends with its names if `named`.
    pub fn finish(self, named: bool) -> Result<Vec<u8>, String> {
        crate::front::module(&self.parts(named)?)
    }

    /// What the module is written from.
    fn parts(mut self, named: bool) -> Result<wire::Parts, String> {
        if let Some((_, made)) = self.text_func {
            self.globals[(made - rt::count::globals) as usize].1 = Code::expr(&[
                Instruction::I32Const(self.text_at.len() as i32),
                Instruction::ArrayNewDefault(rt::ty::arr_str),
            ]);
        }
        // The component model calls it for room in memory.
        self.export_func("cabi_realloc", rt::func::cabi_realloc);
        let names = named.then(|| self.all_names());
        let group: Vec<SubType> = std::mem::take(&mut self.types)
            .into_iter()
            .map(|ty| ty.ok_or("a type was never defined"))
            .collect::<Result<_, _>>()?;
        let plain = rt::count::types + group.len() as u32;
        let type_of = |ty: u32| ty.checked_sub(PLAIN).map_or(ty, |i| plain + i);
        let mut types = TypeSection::new();
        if !group.is_empty() {
            types.ty().rec(group);
        }
        for (params, results) in &self.plain {
            types
                .ty()
                .function(params.iter().copied(), results.iter().copied());
        }
        let sections = rt::SECTIONS.iter().map(|&(id, count, items)| {
            let (count, items) = match id {
                1 => (count + types.len(), [items, &items_of(&types)].concat()),
                2 if matches!(self.print, Print::Console) => (count, items.to_vec()),
                // The runtime's functions and data are given one by one.
                2 | 3 | 10 | 11 | 12 => (0, Vec::new()),
                _ => (count, items.to_vec()),
            };
            wire::Section { id, count, items }
        });
        let rt_funcs = rt::FUNCS.iter().map(|func| wire::Func {
            ty: func.ty,
            code: Some(wire::Code {
                bytes: rt_items(10)[func.start..func.end].to_vec(),
                funcs: func.funcs.to_vec(),
                datas: func.datas.to_vec(),
            }),
        });
        let print = wire::Func {
            ty: rt::PRINT_TYPE,
            code: None,
        };
        let own_funcs = self.funcs.into_iter().map(|(ty, code)| wire::Func {
            ty: type_of(ty),
            code,
        });
        let globals = self.globals.into_iter().map(|(ty, init)| wire::Global {
            ty: encoded(&ty),
            init,
        });
        Ok(wire::Parts {
            sections: sections.collect(),
            print: match self.print {
                Print::Console => wire::Print::Console,
                Print::Func(func) => wire::Print::Func(func),
                Print::Nowhere => wire::Print::Nowhere,
            },
            funcs: std::iter::once(print).chain(rt_funcs).chain(own_funcs).collect(),
            runtime_funcs: rt::count::funcs,
            imports: self.imports,
            globals: globals.collect(),
            exports: self.exports,
            declared: self.declared.into_iter().collect(),
            segments: (rt::DATA.iter())
                .map(|&(start, end, is_passive)| wire::Segment {
                    bytes: rt_items(11)[start..end].to_vec(),
                    is_passive,
                })
                .collect(),
            texts: self
                .text_func
                .map(|_| self.texts.chunks(LONGEST).map(<[u8]>::to_vec).collect()),
            names,
        })
    }

    /// The program's names and the runtime's.
    fn all_names(&self) -> wire::Names {
        fn own(names: &BTreeMap<u32, String>) -> impl Iterator<Item = (u32, String)> {
            names.iter().map(|(index, name)| (*index, name.clone()))
        }
        fn inside(names: &BTreeMap<u32, BTreeMap<u32, String>>) -> Vec<(u32, Vec<(u32, String)>)> {
            (names.iter())
                .map(|(index, names)| (*index, own(names).collect()))
                .collect()
        }
        let rt_names = |names: &[(u32, &str)]| -> Vec<(u32, String)> {
            names.iter().map(|&(index, name)| (index, name.into())).collect()
        };
        wire::Names {
            funcs: own(&self.names.funcs).chain(rt_names(rt::names::FUNCS)).collect(),
            locals: inside(&self.names.locals),
            types: rt_names(rt::names::TYPES)
                .into_iter()
                .chain(own(&self.names.types))
                .collect(),
            globals: own(&self.names.globals).collect(),
            datas: rt_names(rt::names::DATAS),
            fields: inside(&self.all_fields()),
            tags: rt_names(rt::names::TAGS),
        }
    }
}

/// The runtime's items of section `id`.
fn rt_items(id: u8) -> &'static [u8] {
    rt::SECTIONS.iter().find(|s| s.0 == id).map_or(&[], |s| s.2)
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
}

fn encoded(it: &impl Encode) -> Vec<u8> {
    let mut bytes = Vec::new();
    it.encode(&mut bytes);
    bytes
}

/// The section's items, without its size and their count.
fn items_of(types: &TypeSection) -> Vec<u8> {
    let mut bytes = encoded(types);
    for _ in 0..2 {
        let end = bytes.iter().position(|byte| byte & 0x80 == 0);
        bytes.drain(..=end.expect("a number has an end"));
    }
    bytes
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A list or Bytes of the compiler's own hold at most 1 MiB.
    #[test]
    fn code_and_texts_can_be_long() {
        let mut m = ModuleBuilder::default();
        let ty = m.func_type(vec![], vec![]);
        let func = m.add_func(ty);
        let mut code = vec![Instruction::Nop; 3 << 20];
        code.push(Instruction::Call(func));
        m.define_func(func, Code::func([], &code));
        m.export_func("run", func);
        let text: Vec<u8> = (0..3 << 20).map(|i: u32| (i % 251) as u8).collect();
        m.text(&text);
        let wasm = m.finish(false).expect("it is written");
        let bodies = wasmparser::Parser::new(0).parse_all(&wasm).filter_map(|payload| {
            match payload.expect("it is a module") {
                wasmparser::Payload::CodeSectionEntry(body) => Some(body.range()),
                _ => None,
            }
        });
        assert!(bodies.map(|range| range.end - range.start).max() > Some(3 << 20));
        assert!(wasm.windows(1000).any(|part| part == &text[(2 << 20)..][..1000]));
    }
}
