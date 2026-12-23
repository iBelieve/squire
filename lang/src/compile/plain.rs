//! A module for browsers, and for jco, which puts a component there. It does
//! without two proposals:
//!
//! - Multibyte array access, which no browser has yet. Every load and store
//!   of several of an array's bytes at a time becomes a call of a function
//!   that reads or writes the array's items one by one.
//! - Exceptions, which jco does not take yet. A run-time error traps where it
//!   happens. That is what a component's caller sees of it anyway, but
//!   nothing can print its message.

use std::collections::{BTreeMap, HashMap};
use wasm_encoder::reencode::{Error, Reencode, utils};
use wasm_encoder::{
    CodeSection, Function, FunctionSection, HeapType, Instruction, InstructionSink, Module, RawSection,
    RefType, TypeSection, ValType,
};
use wasmparser::{
    CodeSectionReader, FunctionSectionReader, MemArg, MemArgTarget, Operator, Parser, Payload, StorageType,
    TypeRef, TypeSectionReader,
};

/// What an access does.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    Load16,
    Load32,
    Load64,
    Load128,
    Store16,
    Store32,
    Store64,
    Store128,
}

impl Op {
    /// The type of the value it loads or stores, how many bytes of it, and
    /// whether it stores.
    fn value(self) -> (ValType, u32, bool) {
        match self {
            Op::Load16 => (ValType::I32, 2, false),
            Op::Load32 => (ValType::I32, 4, false),
            Op::Load64 => (ValType::I64, 8, false),
            Op::Load128 => (ValType::V128, 16, false),
            Op::Store16 => (ValType::I32, 2, true),
            Op::Store32 => (ValType::I32, 4, true),
            Op::Store64 => (ValType::I64, 8, true),
            Op::Store128 => (ValType::V128, 16, true),
        }
    }
}

/// One kind of access: what it does, the array's type, and the offset it
/// adds to the index.
type Access = (Op, u32, u32);

/// The access `op` is, if it is one of an array.
fn access(op: &Operator) -> Result<Option<Access>, String> {
    let (kind, at) = match op {
        Operator::I32Load16U { memarg } => (Op::Load16, memarg),
        Operator::I32Load { memarg } => (Op::Load32, memarg),
        Operator::I32Store16 { memarg } => (Op::Store16, memarg),
        Operator::I32Store { memarg } => (Op::Store32, memarg),
        Operator::I64Load { memarg } => (Op::Load64, memarg),
        Operator::V128Load { memarg } => (Op::Load128, memarg),
        Operator::I64Store { memarg } => (Op::Store64, memarg),
        Operator::V128Store { memarg } => (Op::Store128, memarg),
        // The compiler and the runtime use no others: a new one has to be added here.
        op => {
            return match array_of(op) {
                Some(_) => Err(format!("no plain version of {op:?}")),
                None => Ok(None),
            };
        }
    };
    Ok(match at.target {
        MemArgTarget::Array(ty) => {
            let offset = u32::try_from(at.offset).map_err(|e| e.to_string())?;
            Some((kind, ty, offset))
        }
        MemArgTarget::Memory(_) => None,
    })
}

/// The array type an access of any other kind is of.
fn array_of(op: &Operator) -> Option<u32> {
    let at: &MemArg = match op {
        Operator::I32Load8U { memarg }
        | Operator::I32Load8S { memarg }
        | Operator::I32Load16S { memarg }
        | Operator::I64Load8U { memarg }
        | Operator::I64Load8S { memarg }
        | Operator::I64Load16U { memarg }
        | Operator::I64Load16S { memarg }
        | Operator::I64Load32U { memarg }
        | Operator::I64Load32S { memarg }
        | Operator::F32Load { memarg }
        | Operator::F64Load { memarg }
        | Operator::I32Store8 { memarg }
        | Operator::I64Store8 { memarg }
        | Operator::I64Store16 { memarg }
        | Operator::I64Store32 { memarg }
        | Operator::F32Store { memarg }
        | Operator::F64Store { memarg } => memarg,
        _ => return None,
    };
    match at.target {
        MemArgTarget::Array(ty) => Some(ty),
        MemArgTarget::Memory(_) => None,
    }
}

/// What an array holds.
#[derive(Clone, Copy)]
struct Item {
    bytes: u32,
    /// Whether it is an `f64`, not an integer.
    float: bool,
}

/// What the module has, and the functions to add to it, in their order.
#[derive(Default)]
struct Plain {
    types: u32,
    funcs: u32,
    /// An item, for each type that is an array of numbers.
    items: HashMap<u32, Item>,
    added: BTreeMap<Access, u32>,
}

/// `module` as such a module.
pub fn plain(module: &[u8]) -> Result<Vec<u8>, String> {
    let mut plain = Plain::default();
    plain.scan(module).map_err(|e| e.to_string())??;
    let mut out = Module::new();
    plain
        .parse_core_module(&mut out, Parser::new(0), module)
        .map_err(|e| e.to_string())?;
    without_tags(&out.finish()).map_err(|e| e.to_string())
}

/// `module`, which has no exceptions left, without their tags.
fn without_tags(module: &[u8]) -> wasmparser::Result<Vec<u8>> {
    let mut out = Module::new();
    for payload in Parser::new(0).parse_all(module) {
        let payload = payload?;
        if let Some((id, range)) = payload.as_section()
            && !matches!(payload, Payload::TagSection(_))
        {
            out.section(&RawSection {
                id,
                data: &module[range.start as usize..range.end as usize],
            });
        }
    }
    Ok(out.finish())
}

impl Plain {
    /// Find what the module has and does. The outer error is the parser's.
    fn scan(&mut self, module: &[u8]) -> wasmparser::Result<Result<(), String>> {
        for payload in Parser::new(0).parse_all(module) {
            match payload? {
                Payload::TypeSection(section) => {
                    for ty in section.into_iter() {
                        for ty in ty?.into_types() {
                            if let wasmparser::CompositeInnerType::Array(array) = &ty.composite_type.inner {
                                let (bytes, float) = match array.0.element_type {
                                    StorageType::I8 => (1, false),
                                    StorageType::I16 => (2, false),
                                    StorageType::Val(wasmparser::ValType::I32) => (4, false),
                                    StorageType::Val(wasmparser::ValType::I64) => (8, false),
                                    StorageType::Val(wasmparser::ValType::F64) => (8, true),
                                    _ => (0, false),
                                };
                                if bytes > 0 {
                                    self.items.insert(self.types, Item { bytes, float });
                                }
                            }
                            self.types += 1;
                        }
                    }
                }
                Payload::ImportSection(section) => {
                    for import in section.into_imports() {
                        self.funcs += u32::from(matches!(import?.ty, TypeRef::Func(_)));
                    }
                }
                Payload::FunctionSection(section) => self.funcs += section.count(),
                Payload::CodeSectionEntry(body) => {
                    for op in body.get_operators_reader()? {
                        match access(&op?) {
                            Ok(Some(access)) => {
                                self.added.insert(access, 0);
                            }
                            Ok(None) => {}
                            Err(e) => return Ok(Err(e)),
                        }
                    }
                }
                _ => {}
            }
        }
        for (i, func) in self.added.values_mut().enumerate() {
            *func = self.funcs + i as u32;
        }
        Ok(Ok(()))
    }
}

fn array(ty: u32) -> ValType {
    ValType::Ref(RefType {
        nullable: true,
        heap_type: HeapType::Concrete(ty),
    })
}

impl Reencode for Plain {
    type Error = String;

    fn parse_type_section(
        &mut self,
        types: &mut TypeSection,
        section: TypeSectionReader<'_>,
    ) -> Result<(), Error<String>> {
        utils::parse_type_section(self, types, section)?;
        for (op, ty, _) in self.added.keys() {
            let (value, _, stores) = op.value();
            let mut params = vec![array(*ty), ValType::I32];
            params.extend(stores.then_some(value));
            types.ty().function(params, (!stores).then_some(value));
        }
        Ok(())
    }

    fn parse_function_section(
        &mut self,
        functions: &mut FunctionSection,
        section: FunctionSectionReader<'_>,
    ) -> Result<(), Error<String>> {
        utils::parse_function_section(self, functions, section)?;
        for i in 0..self.added.len() as u32 {
            functions.function(self.types + i);
        }
        Ok(())
    }

    fn parse_code_section(
        &mut self,
        code: &mut CodeSection,
        section: CodeSectionReader<'_>,
    ) -> Result<(), Error<String>> {
        utils::parse_code_section(self, code, section)?;
        for (op, ty, offset) in self.added.keys() {
            let item = match self.items.get(ty) {
                Some(item) if item.bytes <= op.value().1 => item,
                _ => {
                    return Err(Error::UserError(format!(
                        "type {ty} is no array of small enough numbers"
                    )));
                }
            };
            code.function(&one_by_one(*op, *ty, *offset, *item));
        }
        Ok(())
    }

    fn instruction<'a>(&mut self, op: Operator<'a>) -> Result<Instruction<'a>, Error<String>> {
        if let Some(access) = access(&op).map_err(Error::UserError)? {
            return Ok(Instruction::Call(self.added[&access]));
        }
        match op {
            Operator::Throw { .. } | Operator::ThrowRef => Ok(Instruction::Unreachable),
            Operator::TryTable { try_table } => Ok(Instruction::Block(self.block_type(try_table.ty)?)),
            op => utils::instruction(self, op),
        }
    }
}

/// The function for an access of an array of type `ty`, which holds
/// `item`s: its parameters are the array, the index in bytes (of an
/// item's first), and for a store the value.
fn one_by_one(op: Op, ty: u32, offset: u32, item: Item) -> Function {
    let Item { bytes, float } = item;
    let (array, index, value) = (0, 1, 2);
    let mut f = Function::new([]);
    let mut code = f.instructions();
    let (val, size, _) = op.value();
    // An i32's bytes, or a half's (of 8 bytes) that starts at byte `from`.
    let narrow = val == ValType::I32;
    let load = |code: &mut InstructionSink, from: u32| {
        for item in 0..size.min(8) / bytes {
            place(code, array, index, (offset + from) / bytes + item, bytes);
            match bytes {
                1 | 2 => code.array_get_u(ty),
                _ if float => code.array_get(ty).i64_reinterpret_f64(),
                _ => code.array_get(ty),
            };
            if bytes < 8 && !narrow {
                code.i64_extend_i32_u();
            }
            let shift = item * bytes * 8;
            match (item, narrow) {
                (0, _) => {}
                (_, true) => {
                    code.i32_const(shift as i32).i32_shl().i32_or();
                }
                (_, false) => {
                    code.i64_const(i64::from(shift)).i64_shl().i64_or();
                }
            }
        }
    };
    let store = |code: &mut InstructionSink, from: u32| {
        for item in 0..size.min(8) / bytes {
            place(code, array, index, (offset + from) / bytes + item, bytes);
            code.local_get(value);
            if val == ValType::V128 {
                code.i64x2_extract_lane((from / 8) as u8);
            }
            let shift = item * bytes * 8;
            match (item, narrow) {
                (0, _) => {}
                (_, true) => {
                    code.i32_const(shift as i32).i32_shr_u();
                }
                (_, false) => {
                    code.i64_const(i64::from(shift)).i64_shr_u();
                }
            }
            if bytes < 8 && !narrow {
                code.i32_wrap_i64();
            } else if float {
                code.f64_reinterpret_i64();
            }
            code.array_set(ty);
        }
    };
    match op {
        Op::Load16 | Op::Load32 | Op::Load64 => load(&mut code, 0),
        Op::Load128 => {
            load(&mut code, 0);
            code.i64x2_splat();
            load(&mut code, 8);
            code.i64x2_replace_lane(1);
        }
        Op::Store16 | Op::Store32 | Op::Store64 => store(&mut code, 0),
        Op::Store128 => {
            store(&mut code, 0);
            store(&mut code, 8);
        }
    }
    code.end();
    f
}

/// The array and an item's index: `item` after the one at byte `index`.
fn place(code: &mut InstructionSink, array: u32, index: u32, item: u32, bytes: u32) {
    code.local_get(array).local_get(index);
    if bytes > 1 {
        code.i32_const(bytes.trailing_zeros() as i32).i32_shr_u();
    }
    if item > 0 {
        code.i32_const(item as i32).i32_add();
    }
}
