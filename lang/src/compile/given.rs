//! What the code generator (`lang/parser/compiling.sq`) is given besides the
//! program that its checker has: the runtime, and what the parts of the
//! compiler that are in Rust found, the values of the program's `const`s and
//! the contracts that are proved.

use super::rt;
use crate::abi::{AbiType, TypeDef};
use crate::ast::{Block, FnDef};
use crate::comptime::Constants;
use crate::front::wire;
use crate::module::{CoreNames, Descriptor, Func};
use crate::prove::{Check, Proofs};
use crate::value::Value;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

/// The runtime every program has (`lang/parser/builder.sq` says what is what).
pub fn runtime() -> wire::Runtime {
    let sections = rt::SECTIONS.iter().map(|&(id, count, items)| {
        // The functions and the data are given one by one.
        let (count, items) = match id {
            3 | 10 | 11 | 12 => (0, Vec::new()),
            _ => (count, items.to_vec()),
        };
        wire::Section { id, count, items }
    });
    let print = wire::Func {
        ty: rt::PRINT_TYPE,
        code: None,
    };
    let funcs = rt::FUNCS.iter().map(|func| wire::Func {
        ty: func.ty,
        code: Some(wire::Code {
            bytes: items(10)[func.start..func.end].to_vec(),
            funcs: func.funcs.to_vec(),
            datas: func.datas.to_vec(),
        }),
    });
    let segments = rt::DATA.iter().map(|&(start, end, is_passive)| wire::Segment {
        bytes: items(11)[start..end].to_vec(),
        is_passive,
    });
    let by_name = |names: &[(&str, u32)]| -> Vec<(String, u32)> {
        names.iter().map(|&(name, n)| (name.into(), n)).collect()
    };
    let names = |names: &[(u32, &str)]| -> Vec<(u32, String)> {
        names.iter().map(|&(n, name)| (n, name.into())).collect()
    };
    wire::Runtime {
        sections: sections.collect(),
        funcs: std::iter::once(print).chain(funcs).collect(),
        segments: segments.collect(),
        types: rt::count::types,
        globals: rt::count::globals,
        func_names: by_name(rt::by_name::FUNCS),
        type_names: by_name(rt::by_name::TYPES),
        global_names: by_name(rt::by_name::GLOBALS),
        tag_names: by_name(rt::by_name::TAGS),
        names: wire::Names {
            funcs: names(rt::names::FUNCS),
            locals: Vec::new(),
            types: names(rt::names::TYPES),
            globals: Vec::new(),
            datas: names(rt::names::DATAS),
            fields: (rt::names::FIELDS.chunk_by(|a, b| a.0 == b.0))
                .map(|fields| (fields[0].0, fields.iter().map(|f| (f.1, f.2.into())).collect()))
                .collect(),
            tags: names(rt::names::TAGS),
        },
    }
}

/// The runtime's items of section `id`.
fn items(id: u8) -> &'static [u8] {
    rt::SECTIONS.iter().find(|s| s.0 == id).map_or(&[], |s| s.2)
}

/// What is proved of the program with the functions `fns` and the code `blocks`.
pub fn proofs(proofs: &Proofs, fns: &HashMap<Rc<str>, Rc<FnDef>>, blocks: &[&Block]) -> wire::Proofs {
    let named = |keep: &dyn Fn(&FnDef) -> bool| -> Vec<String> {
        (fns.iter().filter(|(_, def)| keep(def)))
            .map(|(name, _)| name.to_string())
            .collect()
    };
    let numbers = proofs.numbers(fns.values(), blocks);
    let list = |numbers: BTreeSet<u32>| numbers.into_iter().collect();
    wire::Proofs {
        proved: list(numbers.proved),
        fitting: list(numbers.fitting),
        indexes: list(numbers.indexes),
        set_indexes: list(numbers.set_indexes),
        math: list(numbers.math),
        set_math: list(numbers.set_math),
        right: proofs.right_calls(fns, blocks),
        kept: named(&|def| proofs.proved(Check::Kept(def))),
        covered: proofs.looked().then(|| named(&|def| proofs.covers(def))),
    }
}

/// The values of a program's `const`s.
pub fn consts(values: &Constants) -> Result<wire::Consts, String> {
    let mut out = Writer::default();
    out.numbers.push(values.len() as u32);
    // In order, so that a program is given the same each time.
    let mut values: Vec<_> = values.iter().collect();
    values.sort_by_key(|(name, _)| *name);
    for (name, value) in values {
        out.text(name);
        out.value(value)
            .map_err(|()| format!("the const {name} is not data a program can be built with"))?;
    }
    Ok(wire::Consts {
        numbers: out.numbers,
        texts: out.texts,
        bytes: out.bytes,
    })
}

/// Writes values as `Reader` in `lang/parser/compiling.sq` reads them.
#[derive(Default)]
struct Writer {
    numbers: Vec<u32>,
    texts: Vec<String>,
    bytes: Vec<Vec<u8>>,
}

impl Writer {
    fn text(&mut self, text: &str) {
        self.numbers.push(self.texts.len() as u32);
        self.texts.push(text.into());
    }

    fn bits(&mut self, tag: u32, bits: u64) {
        self.numbers.extend([tag, bits as u32, (bits >> 32) as u32]);
    }

    fn list(&mut self, tag: u32, items: &[Value]) -> Result<(), ()> {
        self.numbers.extend([tag, items.len() as u32]);
        items.iter().try_for_each(|item| self.value(item))
    }

    fn fields(&mut self, fields: &[(Rc<str>, Value)]) -> Result<(), ()> {
        self.numbers.extend([9, fields.len() as u32]);
        fields.iter().try_for_each(|(name, value)| {
            self.text(name);
            self.value(value)
        })
    }

    /// Fails for a value that a const cannot have.
    fn value(&mut self, value: &Value) -> Result<(), ()> {
        match value {
            Value::Nil => self.numbers.push(0),
            Value::Bool(b) => self.numbers.extend([1, u32::from(*b)]),
            Value::Int(n) => self.bits(2, *n as u64),
            Value::Sized(width, bits) => self.bits(2, width.value(*bits) as i64 as u64),
            Value::Float(x) => self.bits(3, x.to_bits()),
            Value::Char(ch) => self.numbers.extend([4, u32::from(*ch)]),
            Value::Str(text) => {
                self.numbers.push(5);
                self.text(text);
            }
            Value::Bytes(bytes) => {
                self.numbers.extend([6, self.bytes.len() as u32]);
                self.bytes.push(bytes.borrow().to_vec());
            }
            Value::List(list) => self.list(7, &list.items.borrow())?,
            Value::Tuple(tuple) => self.list(8, &tuple.parts)?,
            Value::Record(record) => self.fields(&record.fields)?,
            Value::Case(name, held) => {
                self.numbers.push(10);
                self.text(name.rsplit('.').next().unwrap_or(name));
                self.numbers.push(u32::from(held.is_some()));
                match held.as_ref().map(|held| (held.fields(), held)) {
                    Some((Some(record), _)) => self.fields(&record.fields)?,
                    Some((None, held)) => self.value(held.value())?,
                    None => {}
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }
}

/// The world of a file, for the code around it, with the core names in `names`.
pub fn boundary(desc: &Descriptor, names: &CoreNames) -> wire::Boundary {
    let mut types = Types::default();
    let imports = (desc.imports.iter().zip(&names.imports))
        .map(|(func, (module, name))| wire::WorldImport {
            func: types.func(func),
            module: module.clone(),
            name: name.clone(),
        })
        .collect();
    let exports = (desc.exports.iter().zip(&names.exports))
        .map(|(func, name)| wire::WorldExport {
            func: types.func(func),
            target: desc.export_name(func),
            name: name.clone(),
        })
        .collect();
    let resources = (names.resources.iter())
        .map(|resource| wire::WorldResource {
            number: resource.index,
            module: resource.module.clone(),
            name: resource.name.clone(),
            destructor: resource.dtor.clone(),
        })
        .collect();
    let streams = (names.streams.iter())
        .map(|names| wire::StreamNames {
            module: names.module.clone(),
            func: names.func.clone(),
            stream: names.stream as u32,
            future: names.future as u32,
        })
        .collect();
    wire::Boundary {
        imports,
        exports,
        resources,
        streams,
        console: crate::module::console(desc).map(|i| i as u32),
        lifecycle: names.lifecycle.clone(),
        known: types.known(desc),
    }
}

/// The tests at `places` among a file's statements. `desc` is its world, if it has
/// one, and `errors` what calling each of its imports is.
pub fn tests(places: &[usize], desc: Option<&Descriptor>, errors: &[String]) -> wire::Making {
    let mut types = Types::default();
    let imports = desc.map_or(&[][..], |desc| &desc.imports);
    let imports = (imports.iter().zip(errors))
        .map(|(func, error)| wire::WorldAbsent {
            params: func.params.iter().map(|ty| types.add(ty)).collect(),
            result: types.maybe(func.result.as_ref()),
            message: error.clone(),
        })
        .collect();
    let known = match desc {
        Some(desc) => types.known(desc),
        None => wire::WorldTypes {
            types: Vec::new(),
            defs: Vec::new(),
            streams: Vec::new(),
        },
    };
    wire::Making::Tests(wire::MakingTests {
        places: places.iter().map(|&i| i as u32).collect(),
        known,
        imports,
        marked: false,
    })
}

/// WIT types, each after those it holds.
#[derive(Default)]
struct Types(Vec<wire::WorldType>);

impl Types {
    fn add(&mut self, ty: &AbiType) -> u32 {
        use wire::WorldType as To;
        let ty = match ty {
            AbiType::Bool => To::Bool,
            AbiType::S8 => To::Signed(8),
            AbiType::S16 => To::Signed(16),
            AbiType::S32 => To::Signed(32),
            AbiType::S64 => To::Signed(64),
            AbiType::U8 => To::Unsigned(8),
            AbiType::U16 => To::Unsigned(16),
            AbiType::U32 => To::Unsigned(32),
            AbiType::U64 => To::Unsigned(64),
            AbiType::F32 => To::Float32,
            AbiType::F64 => To::Float64,
            AbiType::Char => To::Char,
            AbiType::String => To::Text,
            AbiType::List(item) => To::List(self.add(item)),
            AbiType::Option(held) => To::Option(self.add(held)),
            AbiType::Result(ok, err) => To::Result(wire::WorldTypeResult {
                ok: self.maybe(ok.as_deref()),
                err: self.maybe(err.as_deref()),
            }),
            AbiType::Tuple(parts) => To::Tuple(parts.iter().map(|part| self.add(part)).collect()),
            AbiType::Named(n) => To::Named(*n),
            AbiType::Own(n) => To::Own(*n),
            AbiType::Borrow(n) => To::Borrow(*n),
            AbiType::Stream(n) => To::Stream(*n),
        };
        self.0.push(ty);
        self.0.len() as u32 - 1
    }

    fn maybe(&mut self, ty: Option<&AbiType>) -> Option<u32> {
        ty.map(|ty| self.add(ty))
    }

    fn func(&mut self, func: &Func) -> wire::WorldFunc {
        wire::WorldFunc {
            name: func.name.clone(),
            params: func.params.iter().map(|ty| self.add(ty)).collect(),
            result: self.maybe(func.result.as_ref()),
            is_async: func.is_async,
        }
    }

    /// All of them, and the definitions they name.
    fn known(mut self, desc: &Descriptor) -> wire::WorldTypes {
        let defs = (desc.types.iter())
            .map(|def| match def {
                TypeDef::Record { name, fields } => wire::WorldDef::Record(wire::WorldDefRecord {
                    name: name.clone(),
                    fields: (fields.iter())
                        .map(|(name, ty)| (name.clone(), self.add(ty)))
                        .collect(),
                }),
                TypeDef::Enum { name, cases, .. } => wire::WorldDef::Enum(wire::WorldDefEnum {
                    name: name.clone(),
                    cases: (cases.iter())
                        .map(|(name, held)| (name.clone(), self.maybe(held.as_ref())))
                        .collect(),
                }),
                TypeDef::Resource { name, imported } => wire::WorldDef::Resource(wire::WorldDefResource {
                    name: name.clone(),
                    imported: *imported,
                }),
            })
            .collect();
        let streams = (desc.streams.iter())
            .map(|error| self.maybe(error.as_ref()))
            .collect();
        wire::WorldTypes {
            types: self.0,
            defs,
            streams,
        }
    }
}
