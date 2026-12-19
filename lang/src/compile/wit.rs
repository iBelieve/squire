//! A file that names a WIT world (`crate::module`), compiled: the glue
//! between its Squire functions and the component model's canonical ABI.
//! It does what `crate::abi` does for the interpreter's values.
//!
//! - Each import is a function taking and giving Squire's GC values,
//!   which the preamble's `__host(i, ...)` calls: it copies the arguments
//!   to core values and linear memory, calls the import, and copies its
//!   result back into GC values. The import itself is a stand-in function
//!   until [`super::link`] makes it a real import.
//! - Each export is a function of the core signature the component model
//!   lifts, named as `wit-component` expects (`squire:todo/todos@0.1.0#add`):
//!   it copies its arguments into GC values, runs the file's top-level
//!   code the first time, calls the Squire function, and copies its
//!   result out. Its post-return function frees what the result took.
//!
//! Flat values pass through `i64` locals holding their bits, as the
//! interpreter's glue passes them through `u64` slots (`crate::abi`): an
//! `i32` or `f32` zero-extended, so a variant's cases can share a slot
//! with no conversion. Linear memory is scratch: what a call took is
//! released when it ends (`rt.wat`'s `heap_mark` and `heap_release`).
//!
//! As in the interpreter, a run-time error in the top-level code or an
//! export prints on the console, if the world imports it, and traps: a
//! Squire error is a bug, and the kernel restarts the component if its
//! graph says so.

use super::func::{FnGen, emit_zero};
use super::{Compiler, Lowered, reference, rt};
use crate::abi::{Abi, AbiType, Core, TypeDef};
use crate::module::{Descriptor, Func};
use crate::types::Ty;
use std::rc::Rc;
use wasm_encoder::{BlockType, Catch, HeapType, Instruction as I, MemArg, ValType};

type Gen = Result<(), String>;

/// The core value type of a flat value.
fn core_val(core: Core) -> ValType {
    match core {
        Core::I32 => ValType::I32,
        Core::I64 => ValType::I64,
        Core::F32 => ValType::F32,
        Core::F64 => ValType::F64,
    }
}

/// A core value on the stack, as a slot's bits.
fn to_slot(f: &mut FnGen, core: Core) {
    match core {
        Core::I32 => f.emit(I::I64ExtendI32U),
        Core::I64 => {}
        Core::F32 => {
            f.emit(I::I32ReinterpretF32);
            f.emit(I::I64ExtendI32U);
        }
        Core::F64 => f.emit(I::I64ReinterpretF64),
    }
}

/// A slot's bits on the stack, as a core value.
fn from_slot(f: &mut FnGen, core: Core) {
    match core {
        Core::I32 => f.emit(I::I32WrapI64),
        Core::I64 => {}
        Core::F32 => {
            f.emit(I::I32WrapI64);
            f.emit(I::F32ReinterpretI32);
        }
        Core::F64 => f.emit(I::F64ReinterpretI64),
    }
}

fn mem(offset: u32, align: u32) -> MemArg {
    MemArg {
        offset: offset.into(),
        align,
        target: wasm_encoder::MemArgTarget::Memory(0),
        ordering: None,
    }
}

/// The cases of a variant-like type, with their payloads.
fn cases<'d>(desc: &'d Descriptor, ty: &'d AbiType) -> Vec<(&'d str, Option<&'d AbiType>)> {
    match ty {
        AbiType::Option(t) => vec![("None", None), ("Some", Some(&**t))],
        AbiType::Result(ok, err) => vec![("Ok", ok.as_deref()), ("Err", err.as_deref())],
        AbiType::Named(i) => match &desc.types[*i as usize] {
            TypeDef::Enum { cases, .. } => cases.iter().map(|(n, t)| (n.as_str(), t.as_ref())).collect(),
            TypeDef::Record { .. } => unreachable!("a record is not a variant"),
        },
        _ => unreachable!("not a variant"),
    }
}

fn discriminant_size(cases: usize) -> u32 {
    match cases {
        0..=256 => 1,
        257..=65536 => 2,
        _ => 4,
    }
}

fn align_to(n: u32, align: u32) -> u32 {
    n.div_ceil(align) * align
}

/// What an export's glue calls.
pub(super) enum Target {
    /// The function, directly.
    Call(u32),
    /// The function, as tasks: it can suspend.
    Tasks(super::AsTask),
}

/// Generating glue: the world, and its types in Squire's and the ABI's
/// terms.
pub(super) struct Glue<'d> {
    pub desc: &'d Descriptor,
}

impl<'d> Glue<'d> {
    fn abi(&self) -> Abi<'d> {
        Abi {
            defs: &self.desc.types,
        }
    }

    fn squire(&self, ty: &AbiType) -> Ty {
        self.desc.squire_type(ty)
    }

    fn ret(&self, func: &Func) -> Ty {
        func.result.as_ref().map_or(Ty::Nil, |t| self.squire(t))
    }

    /// The core signature a function has, lowered (an import: a result in
    /// memory is written where its last parameter points) or lifted (an
    /// export: it returns where its result is).
    pub fn core_signature(&self, func: &Func, lowered: bool) -> (Vec<Core>, Vec<Core>) {
        let abi = self.abi();
        let (mut params, _) = abi.flat_params(&func.params);
        let (results, in_memory) = abi.flat_results(func.result.as_ref());
        if lowered && in_memory {
            params.push(Core::I32);
            return (params, Vec::new());
        }
        (params, results)
    }

    // Lifting: flat values and memory to GC values.

    /// Push the value of `ty` that the slots (`i64` locals, as many as
    /// `ty` flattens to) hold.
    fn lift_flat(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType, slots: &[u32]) -> Gen {
        use AbiType::*;
        let slot = |f: &mut FnGen, i: usize| f.emit(I::LocalGet(slots[i]));
        match ty {
            Bool => {
                slot(f, 0);
                f.emit(I::I64Const(0));
                f.emit(I::I64Ne);
            }
            S8 | U8 | S16 | U16 | S32 | U32 | S64 | U64 => {
                slot(f, 0);
                int_from_bits(f, ty);
            }
            F32 => {
                slot(f, 0);
                f.emit(I::I32WrapI64);
                f.emit(I::F32ReinterpretI32);
                f.emit(I::F64PromoteF32);
            }
            F64 => {
                slot(f, 0);
                f.emit(I::F64ReinterpretI64);
            }
            Char => {
                slot(f, 0);
                f.emit(I::I32WrapI64);
                f.emit(I::Call(rt::func::check_char));
            }
            String | List(_) => {
                slot(f, 0);
                f.emit(I::I32WrapI64);
                slot(f, 1);
                f.emit(I::I32WrapI64);
                self.lift_buffer(c, f, ty)?;
            }
            Named(i) if let TypeDef::Record { fields, .. } = &self.desc.types[*i as usize] => {
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record is a Squire record")
                };
                let abi = self.abi();
                let mut at = 0;
                for (_, t) in fields {
                    let n = abi.flat(t).len();
                    self.lift_flat(c, f, t, &slots[at..at + n])?;
                    at += n;
                }
                f.emit(I::StructNew(st));
            }
            _ => {
                let tag = f.local(ValType::I32);
                slot(f, 0);
                f.emit(I::I32WrapI64);
                f.emit(I::LocalSet(tag));
                let abi = self.abi();
                self.lift_case(c, f, ty, tag, &mut |glue, c, f, payload| {
                    let n = abi.flat(payload).len();
                    glue.lift_flat(c, f, payload, &slots[1..1 + n])
                })?;
            }
        }
        Ok(())
    }

    /// Push the case of the variant `ty` whose ABI tag is in the local
    /// `tag`, its payload pushed by `payload`; fail on a tag out of range,
    /// as the interpreter: "case 7 is out of range".
    fn lift_case(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        ty: &AbiType,
        tag: u32,
        payload: &mut dyn FnMut(&Self, &mut Compiler, &mut FnGen, &AbiType) -> Gen,
    ) -> Gen {
        let (base, squire, abi_cases) = self.variant_parts(c, ty);
        let out = f.open(I::Block(BlockType::Result(reference(base))));
        let bad = f.open(I::Block(BlockType::Empty));
        let labels: Vec<u32> = (0..abi_cases.len())
            .map(|_| f.open(I::Block(BlockType::Empty)))
            .collect();
        f.emit(I::LocalGet(tag));
        // The innermost block's end is where case 0's code starts.
        let targets: Vec<u32> = labels.iter().rev().copied().collect();
        f.br_table(&targets, bad);
        // The innermost block is case 0's: each case follows its block.
        for (squire_tag, held) in &abi_cases {
            f.close();
            f.emit(I::I32Const(*squire_tag as i32));
            match (&squire[*squire_tag].1, held) {
                (Some((st, _)), Some(t)) => {
                    payload(self, c, f, t)?;
                    f.emit(I::StructNew(*st));
                }
                // `Ok` and `Err` always hold a value in Squire: nil if
                // WIT's has none.
                (Some((st, _)), None) => {
                    f.emit(I::I32Const(0));
                    f.emit(I::StructNew(*st));
                }
                (None, _) => f.emit(I::StructNew(base)),
            }
            f.br(out);
        }
        f.close();
        f.text(c, "case ");
        f.emit(I::LocalGet(tag));
        f.emit(I::I64ExtendI32U);
        f.emit(I::Call(rt::func::int_to_str));
        f.emit(I::Call(rt::func::concat));
        f.text(c, " is out of range");
        f.emit(I::Call(rt::func::concat));
        f.emit(I::Call(rt::func::fail));
        f.emit(I::Unreachable);
        f.close();
        Ok(())
    }

    /// The variant's tag struct, Squire's cases, and for each of the ABI's
    /// cases (in its order), Squire's tag and its payload.
    #[allow(clippy::type_complexity)]
    fn variant_parts(
        &self,
        c: &mut Compiler,
        ty: &AbiType,
    ) -> (u32, Vec<super::Case>, Vec<(usize, Option<AbiType>)>) {
        let Lowered::Enum { base, cases: squire } = c.lower(&self.squire(ty)) else {
            unreachable!("a variant is a Squire enum")
        };
        let abi_cases = cases(self.desc, ty)
            .into_iter()
            .map(|(name, payload)| {
                let tag = squire
                    .iter()
                    .position(|(n, _)| **n == *name)
                    .expect("the world's case is the enum's");
                (tag, payload.cloned())
            })
            .collect();
        (base, squire, abi_cases)
    }

    /// With a string or list's address and length pushed, push its value.
    fn lift_buffer(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType) -> Gen {
        match ty {
            AbiType::String => f.emit(I::Call(rt::func::from_mem)),
            AbiType::List(item) if **item == AbiType::U8 => f.emit(I::Call(rt::func::bytes_from_mem)),
            AbiType::List(item) => {
                let lift = self.lift_list(c, item)?;
                f.emit(I::Call(lift));
            }
            _ => unreachable!("a string or list"),
        }
        Ok(())
    }

    /// The function lifting a list of `item`s: (address, length) to a
    /// Squire list.
    fn lift_list(&self, c: &mut Compiler, item: &AbiType) -> Result<u32, String> {
        let key = ("lift list", format!("{item:?}"));
        if let Some(&index) = c.wit_helpers.get(&key) {
            return Ok(index);
        }
        let list_ty = Ty::list(self.squire(item));
        let Lowered::List { list, array } = c.lower(&list_ty) else {
            unreachable!("a list")
        };
        let func_ty =
            c.m.func_type(vec![ValType::I32, ValType::I32], vec![reference(list)]);
        let index = c.m.add_func(func_ty);
        c.wit_helpers.insert(key, index);
        let mut f = FnGen::new(Rc::new([]), vec![ValType::I32, ValType::I32], Ty::Nil, false);
        let (size, _) = self.abi().layout(item);
        let items = f.local(reference(array));
        let i = f.local(ValType::I32);
        let at = f.local(ValType::I32);
        f.emit(I::LocalGet(1));
        f.emit(I::ArrayNewDefault(array));
        f.emit(I::LocalSet(items));
        let done = f.open(I::Block(BlockType::Empty));
        let next = f.open(I::Loop(BlockType::Empty));
        f.emit(I::LocalGet(i));
        f.emit(I::LocalGet(1));
        f.emit(I::I32GeU);
        f.br_if(done);
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(i));
        f.emit(I::I32Const(size as i32));
        f.emit(I::I32Mul);
        f.emit(I::I32Add);
        f.emit(I::LocalSet(at));
        f.emit(I::LocalGet(items));
        f.emit(I::LocalGet(i));
        self.load(c, &mut f, item, at, 0)?;
        f.emit(I::ArraySet(array));
        f.emit(I::LocalGet(i));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        f.emit(I::LocalSet(i));
        f.br(next);
        f.close();
        f.close();
        f.emit(I::LocalGet(1));
        f.emit(I::LocalGet(items));
        f.emit(I::StructNew(list));
        c.m.define_func(index, f.finish()?);
        Ok(index)
    }

    /// Push the value of `ty` in memory at the address in the local `ptr`
    /// plus `offset`.
    fn load(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType, ptr: u32, offset: u32) -> Gen {
        use AbiType::*;
        let abi = self.abi();
        f.emit(I::LocalGet(ptr));
        match ty {
            Bool => {
                f.emit(I::I32Load8U(mem(offset, 0)));
                f.emit(I::I32Const(0));
                f.emit(I::I32Ne);
            }
            S8 => f.emit(I::I64Load8S(mem(offset, 0))),
            U8 => f.emit(I::I64Load8U(mem(offset, 0))),
            S16 => f.emit(I::I64Load16S(mem(offset, 1))),
            U16 => f.emit(I::I64Load16U(mem(offset, 1))),
            S32 => f.emit(I::I64Load32S(mem(offset, 2))),
            U32 => f.emit(I::I64Load32U(mem(offset, 2))),
            S64 | U64 => f.emit(I::I64Load(mem(offset, 3))),
            F32 => {
                f.emit(I::F32Load(mem(offset, 2)));
                f.emit(I::F64PromoteF32);
            }
            F64 => f.emit(I::F64Load(mem(offset, 3))),
            Char => {
                f.emit(I::I32Load(mem(offset, 2)));
                f.emit(I::Call(rt::func::check_char));
            }
            String | List(_) => {
                f.emit(I::I32Load(mem(offset, 2)));
                f.emit(I::LocalGet(ptr));
                f.emit(I::I32Load(mem(offset + 4, 2)));
                self.lift_buffer(c, f, ty)?;
            }
            Named(i) if let TypeDef::Record { fields, .. } = &self.desc.types[*i as usize] => {
                f.emit(I::Drop);
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record is a Squire record")
                };
                let mut at = 0;
                for (_, t) in fields {
                    let (size, align) = abi.layout(t);
                    at = align_to(at, align);
                    self.load(c, f, t, ptr, offset + at)?;
                    at += size;
                }
                f.emit(I::StructNew(st));
            }
            _ => {
                let all = cases(self.desc, ty);
                let tag = f.local(ValType::I32);
                match discriminant_size(all.len()) {
                    1 => f.emit(I::I32Load8U(mem(offset, 0))),
                    2 => f.emit(I::I32Load16U(mem(offset, 1))),
                    _ => f.emit(I::I32Load(mem(offset, 2))),
                }
                f.emit(I::LocalSet(tag));
                let payload_at = offset + self.payload_offset(ty);
                self.lift_case(c, f, ty, tag, &mut |glue, c, f, payload| {
                    glue.load(c, f, payload, ptr, payload_at)
                })?;
            }
        }
        Ok(())
    }

    /// Where a variant's payload is, from its start.
    fn payload_offset(&self, ty: &AbiType) -> u32 {
        let abi = self.abi();
        let all = cases(self.desc, ty);
        let align = all
            .iter()
            .filter_map(|(_, t)| t.map(|t| abi.layout(t).1))
            .max()
            .unwrap_or(1);
        align_to(discriminant_size(all.len()), align)
    }

    // Lowering: GC values to flat values and memory.

    /// Set the slots (`i64` locals) to the flat values of the value of
    /// `ty` in the local `value`.
    fn lower_flat(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType, value: u32, slots: &[u32]) -> Gen {
        use AbiType::*;
        let abi = self.abi();
        f.emit(I::LocalGet(value));
        match ty {
            Bool => f.emit(I::I64ExtendI32U),
            // A signed integer is an `i32` holding the same number.
            S8 | S16 | S32 => {
                f.emit(I::I64Const(0xffff_ffff));
                f.emit(I::I64And);
            }
            U8 | U16 | U32 | S64 | U64 => {}
            F32 => {
                f.emit(I::F32DemoteF64);
                f.emit(I::I32ReinterpretF32);
                f.emit(I::I64ExtendI32U);
            }
            F64 => f.emit(I::I64ReinterpretF64),
            Char => f.emit(I::I64ExtendI32U),
            String | List(_) => {
                self.lower_buffer(c, f, ty)?;
                f.emit(I::I64ExtendI32U);
                f.emit(I::LocalSet(slots[1]));
                f.emit(I::I64ExtendI32U);
            }
            Named(i) if let TypeDef::Record { fields, .. } = &self.desc.types[*i as usize] => {
                f.emit(I::Drop);
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record is a Squire record")
                };
                let mut at = 0;
                for (index, (_, t)) in fields.iter().enumerate() {
                    let n = abi.flat(t).len();
                    let field = f.local(c.val(&self.squire(t)));
                    f.emit(I::LocalGet(value));
                    f.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: index as u32,
                    });
                    f.emit(I::LocalSet(field));
                    self.lower_flat(c, f, t, field, &slots[at..at + n])?;
                    at += n;
                }
                return Ok(());
            }
            _ => {
                f.emit(I::Drop);
                for &s in &slots[1..] {
                    f.emit(I::I64Const(0));
                    f.emit(I::LocalSet(s));
                }
                self.lower_case(c, f, ty, value, &mut |glue, c, f, case, payload, held| {
                    f.emit(I::I64Const(case as i64));
                    f.emit(I::LocalSet(slots[0]));
                    match payload {
                        Some(t) => {
                            let n = glue.abi().flat(t).len();
                            glue.lower_flat(c, f, t, held, &slots[1..1 + n])
                        }
                        None => Ok(()),
                    }
                })?;
                return Ok(());
            }
        }
        f.emit(I::LocalSet(slots[0]));
        Ok(())
    }

    /// Branch on the case of the variant `ty` in the local `value`: for
    /// each, `case` gets the ABI's tag, its payload type and a local
    /// holding its payload (if it has one).
    #[allow(clippy::type_complexity)]
    fn lower_case(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        ty: &AbiType,
        value: u32,
        case: &mut dyn FnMut(&Self, &mut Compiler, &mut FnGen, usize, Option<&AbiType>, u32) -> Gen,
    ) -> Gen {
        let (base, squire, abi_cases) = self.variant_parts(c, ty);
        // Squire's tag to the ABI's case.
        let mut by_tag: Vec<Option<usize>> = vec![None; squire.len()];
        for (abi_case, (tag, _)) in abi_cases.iter().enumerate() {
            by_tag[*tag] = Some(abi_case);
        }
        let out = f.open(I::Block(BlockType::Empty));
        let labels: Vec<u32> = (0..squire.len())
            .map(|_| f.open(I::Block(BlockType::Empty)))
            .collect();
        f.emit(I::LocalGet(value));
        f.emit(I::StructGet {
            struct_type_index: base,
            field_index: 0,
        });
        let targets: Vec<u32> = labels.iter().rev().copied().collect();
        f.br_table(&targets, out);
        for tag in 0..squire.len() {
            f.close();
            let abi_case = by_tag[tag].expect("every Squire case is the world's");
            let payload = abi_cases[abi_case].1.clone();
            let held = match (&squire[tag].1, &payload) {
                (Some((st, held_ty)), Some(_)) => {
                    let local = f.local(c.val(held_ty));
                    f.emit(I::LocalGet(value));
                    f.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                    f.emit(I::StructGet {
                        struct_type_index: *st,
                        field_index: 1,
                    });
                    f.emit(I::LocalSet(local));
                    local
                }
                _ => 0,
            };
            case(self, c, f, abi_case, payload.as_ref(), held)?;
            f.br(out);
        }
        f.close();
        Ok(())
    }

    /// With a string or list on the stack, push its address and length
    /// in memory (copied there).
    fn lower_buffer(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType) -> Gen {
        // How to copy it, and the struct its length is the first field of
        // (none: a string's length is its array's).
        let (to_mem, len_of) = match ty {
            AbiType::String => (rt::func::str_to_mem, None),
            AbiType::List(item) if **item == AbiType::U8 => (rt::func::bytes_to_mem, Some(rt::ty::buf)),
            AbiType::List(item) => {
                let lower = self.lower_list(c, item)?;
                let Lowered::List { list, .. } = c.lower(&Ty::list(self.squire(item))) else {
                    unreachable!("a list")
                };
                (lower, Some(list))
            }
            _ => unreachable!("a string or list"),
        };
        let val = c.val(&self.squire(ty));
        let local = f.local(val);
        f.emit(I::LocalTee(local));
        f.emit(I::Call(to_mem));
        f.emit(I::LocalGet(local));
        f.emit(match len_of {
            Some(st) => I::StructGet {
                struct_type_index: st,
                field_index: 0,
            },
            None => I::ArrayLen,
        });
        Ok(())
    }

    /// The function lowering a list of `item`s: a Squire list to its
    /// address in memory (copied there).
    fn lower_list(&self, c: &mut Compiler, item: &AbiType) -> Result<u32, String> {
        let key = ("lower list", format!("{item:?}"));
        if let Some(&index) = c.wit_helpers.get(&key) {
            return Ok(index);
        }
        let list_ty = Ty::list(self.squire(item));
        let Lowered::List { list, array } = c.lower(&list_ty) else {
            unreachable!("a list")
        };
        let func_ty = c.m.func_type(vec![reference(list)], vec![ValType::I32]);
        let index = c.m.add_func(func_ty);
        c.wit_helpers.insert(key, index);
        let mut f = FnGen::new(Rc::new([]), vec![reference(list)], Ty::Nil, false);
        let (size, align) = self.abi().layout(item);
        let len = f.local(ValType::I32);
        let ptr = f.local(ValType::I32);
        let i = f.local(ValType::I32);
        let at = f.local(ValType::I32);
        let value = f.local(c.val(&self.squire(item)));
        f.emit(I::LocalGet(0));
        f.emit(I::StructGet {
            struct_type_index: list,
            field_index: 0,
        });
        f.emit(I::LocalSet(len));
        // Lists hold at most 2^20 items, so this fits unless an item is
        // over 4 KiB.
        f.emit(I::LocalGet(len));
        f.emit(I::I64ExtendI32U);
        f.emit(I::I64Const(size.into()));
        f.emit(I::I64Mul);
        f.emit(I::I64Const(u32::MAX.into()));
        f.emit(I::I64GtU);
        f.open(I::If(BlockType::Empty));
        f.text(c, "a list is too long");
        f.emit(I::Call(rt::func::fail));
        f.close();
        f.emit(I::LocalGet(len));
        f.emit(I::I32Const(size as i32));
        f.emit(I::I32Mul);
        f.emit(I::I32Const(align as i32));
        f.emit(I::Call(rt::func::alloc));
        f.emit(I::LocalSet(ptr));
        let done = f.open(I::Block(BlockType::Empty));
        let next = f.open(I::Loop(BlockType::Empty));
        f.emit(I::LocalGet(i));
        f.emit(I::LocalGet(len));
        f.emit(I::I32GeU);
        f.br_if(done);
        f.emit(I::LocalGet(ptr));
        f.emit(I::LocalGet(i));
        f.emit(I::I32Const(size as i32));
        f.emit(I::I32Mul);
        f.emit(I::I32Add);
        f.emit(I::LocalSet(at));
        f.emit(I::LocalGet(0));
        f.emit(I::StructGet {
            struct_type_index: list,
            field_index: 1,
        });
        f.emit(I::LocalGet(i));
        f.emit(I::ArrayGet(array));
        f.emit(I::LocalSet(value));
        self.store(c, &mut f, item, value, at, 0)?;
        f.emit(I::LocalGet(i));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        f.emit(I::LocalSet(i));
        f.br(next);
        f.close();
        f.close();
        f.emit(I::LocalGet(ptr));
        c.m.define_func(index, f.finish()?);
        Ok(index)
    }

    /// Store the value of `ty` in the local `value` in memory at the
    /// address in the local `ptr` plus `offset`.
    fn store(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType, value: u32, ptr: u32, offset: u32) -> Gen {
        use AbiType::*;
        let abi = self.abi();
        match ty {
            Named(i) if let TypeDef::Record { fields, .. } = &self.desc.types[*i as usize] => {
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record is a Squire record")
                };
                let mut at = 0;
                for (index, (_, t)) in fields.iter().enumerate() {
                    let (size, align) = abi.layout(t);
                    at = align_to(at, align);
                    let field = f.local(c.val(&self.squire(t)));
                    f.emit(I::LocalGet(value));
                    f.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: index as u32,
                    });
                    f.emit(I::LocalSet(field));
                    self.store(c, f, t, field, ptr, offset + at)?;
                    at += size;
                }
                return Ok(());
            }
            Option(_) | Result(..) | Named(_) => {
                let disc = discriminant_size(cases(self.desc, ty).len());
                let payload_at = offset + self.payload_offset(ty);
                return self.lower_case(c, f, ty, value, &mut |glue, c, f, case, payload, held| {
                    f.emit(I::LocalGet(ptr));
                    f.emit(I::I32Const(case as i32));
                    match disc {
                        1 => f.emit(I::I32Store8(mem(offset, 0))),
                        2 => f.emit(I::I32Store16(mem(offset, 1))),
                        _ => f.emit(I::I32Store(mem(offset, 2))),
                    }
                    match payload {
                        Some(t) => glue.store(c, f, t, held, ptr, payload_at),
                        None => Ok(()),
                    }
                });
            }
            _ => {}
        }
        f.emit(I::LocalGet(ptr));
        f.emit(I::LocalGet(value));
        match ty {
            Bool => f.emit(I::I32Store8(mem(offset, 0))),
            S8 | U8 => f.emit(I::I64Store8(mem(offset, 0))),
            S16 | U16 => f.emit(I::I64Store16(mem(offset, 1))),
            S32 | U32 => f.emit(I::I64Store32(mem(offset, 2))),
            S64 | U64 => f.emit(I::I64Store(mem(offset, 3))),
            F32 => {
                f.emit(I::F32DemoteF64);
                f.emit(I::F32Store(mem(offset, 2)));
            }
            F64 => f.emit(I::F64Store(mem(offset, 3))),
            Char => f.emit(I::I32Store(mem(offset, 2))),
            String | List(_) => {
                // Address and value pushed: the buffer's address, then
                // its length.
                self.lower_buffer(c, f, ty)?;
                let len = f.local(ValType::I32);
                f.emit(I::LocalSet(len));
                f.emit(I::I32Store(mem(offset, 2)));
                f.emit(I::LocalGet(ptr));
                f.emit(I::LocalGet(len));
                f.emit(I::I32Store(mem(offset + 4, 2)));
            }
            _ => unreachable!("handled above"),
        }
        Ok(())
    }

    // The functions.

    /// The function the preamble's `__host(import, ...)` calls: Squire
    /// values in, the import's result as a Squire value out.
    pub fn import(&self, c: &mut Compiler, func: &Func, stub: u32, index: u32) -> Gen {
        let abi = self.abi();
        let params: Vec<ValType> = func.params.iter().map(|t| c.val(&self.squire(t))).collect();
        let mut f = FnGen::new(Rc::new([]), params, Ty::Nil, false);
        let mark = f.local(ValType::I32);
        f.emit(I::Call(rt::func::heap_mark));
        f.emit(I::LocalSet(mark));
        let ret = self.ret(func);
        let value = f.local(c.val(&ret));
        // What fails here (an argument that does not fit its WIT type)
        // fails naming the import, as in the interpreter.
        let bytes = reference(rt::ty::bytes);
        let ok = f.open(I::Block(BlockType::Empty));
        f.open(I::Block(BlockType::Result(bytes)));
        f.open(I::TryTable(
            BlockType::Empty,
            vec![Catch::One {
                tag: rt::tag::fail,
                label: 0,
            }]
            .into(),
        ));
        let (flat, in_memory) = abi.flat_params(&func.params);
        let mut args: Vec<(u32, Core)> = Vec::new();
        if in_memory {
            let (size, align) = abi.params_layout(&func.params);
            let ptr = f.local(ValType::I32);
            f.emit(I::I32Const(size as i32));
            f.emit(I::I32Const(align as i32));
            f.emit(I::Call(rt::func::alloc));
            f.emit(I::LocalSet(ptr));
            let mut at = 0;
            for (i, t) in func.params.iter().enumerate() {
                let (size, align) = abi.layout(t);
                at = align_to(at, align);
                self.store(c, &mut f, t, i as u32, ptr, at)?;
                at += size;
            }
            let slot = f.local(ValType::I64);
            f.emit(I::LocalGet(ptr));
            f.emit(I::I64ExtendI32U);
            f.emit(I::LocalSet(slot));
            args.push((slot, Core::I32));
        } else {
            let slots: Vec<u32> = flat.iter().map(|_| f.local(ValType::I64)).collect();
            let mut at = 0;
            for (i, t) in func.params.iter().enumerate() {
                let n = abi.flat(t).len();
                self.lower_flat(c, &mut f, t, i as u32, &slots[at..at + n])?;
                at += n;
            }
            args.extend(slots.into_iter().zip(flat));
        }
        let (results, ret_in_memory) = abi.flat_results(func.result.as_ref());
        let ret_area = match (&func.result, ret_in_memory) {
            (Some(t), true) => {
                let (size, align) = abi.layout(t);
                let ptr = f.local(ValType::I32);
                f.emit(I::I32Const(size as i32));
                f.emit(I::I32Const(align as i32));
                f.emit(I::Call(rt::func::alloc));
                f.emit(I::LocalSet(ptr));
                Some(ptr)
            }
            _ => None,
        };
        for (slot, core) in &args {
            f.emit(I::LocalGet(*slot));
            from_slot(&mut f, *core);
        }
        if let Some(ptr) = ret_area {
            f.emit(I::LocalGet(ptr));
        }
        f.emit(I::Call(stub));
        match (&func.result, ret_area) {
            (None, _) => emit_zero(&mut f, ValType::I32),
            (Some(t), Some(ptr)) => self.load(c, &mut f, t, ptr, 0)?,
            (Some(t), None) => {
                let slot = f.local(ValType::I64);
                to_slot(&mut f, results[0]);
                f.emit(I::LocalSet(slot));
                self.lift_flat(c, &mut f, t, &[slot])?;
            }
        }
        f.emit(I::LocalSet(value));
        f.close();
        f.br(ok);
        f.close();
        let message = f.local(bytes);
        f.emit(I::LocalSet(message));
        f.emit(I::LocalGet(mark));
        f.emit(I::Call(rt::func::heap_release));
        f.text(c, &format!("{}: ", func.name));
        f.emit(I::LocalGet(message));
        f.emit(I::Call(rt::func::concat));
        f.emit(I::Call(rt::func::fail));
        f.close();
        // What the arguments and result took, now copied.
        f.emit(I::LocalGet(mark));
        f.emit(I::Call(rt::func::heap_release));
        f.emit(I::LocalGet(value));
        c.m.define_func(index, f.finish()?);
        Ok(())
    }

    /// The export `func`, calling the Squire function `target` (after
    /// `start`), and its post-return function: their indices.
    pub fn export(
        &self,
        c: &mut Compiler,
        func: &Func,
        target: Target,
        start: u32,
    ) -> Result<(u32, u32), String> {
        let abi = self.abi();
        let (params, results) = self.core_signature(func, false);
        let vals = |cores: &[Core]| cores.iter().map(|c| core_val(*c)).collect::<Vec<_>>();
        let ty = c.m.plain_func_type(vals(&params), vals(&results));
        let index = c.m.add_func(ty);
        c.m.name_func(index, format!("export.{}", func.name));
        let post_ty = c.m.plain_func_type(vals(&results), vec![]);
        let post = c.m.add_func(post_ty);
        c.m.name_func(post, format!("export.{}.post", func.name));

        let mut f = FnGen::new(Rc::new([]), vals(&params), Ty::Nil, false);
        // The arguments, lifted.
        let args: Vec<u32> = func
            .params
            .iter()
            .map(|t| f.local(c.val(&self.squire(t))))
            .collect();
        let (_, in_memory) = abi.flat_params(&func.params);
        if in_memory {
            let mut at = 0;
            for (t, arg) in func.params.iter().zip(&args) {
                let (size, align) = abi.layout(t);
                at = align_to(at, align);
                self.load(c, &mut f, t, 0, at)?;
                f.emit(I::LocalSet(*arg));
                at += size;
            }
        } else {
            let slots: Vec<u32> = params
                .iter()
                .enumerate()
                .map(|(i, core)| {
                    let slot = f.local(ValType::I64);
                    f.emit(I::LocalGet(i as u32));
                    to_slot(&mut f, *core);
                    f.emit(I::LocalSet(slot));
                    slot
                })
                .collect();
            let mut at = 0;
            for (t, arg) in func.params.iter().zip(&args) {
                let n = abi.flat(t).len();
                self.lift_flat(c, &mut f, t, &slots[at..at + n])?;
                f.emit(I::LocalSet(*arg));
                at += n;
            }
        }
        // What the arguments took, now copied.
        f.emit(I::I32Const(0));
        f.emit(I::Call(rt::func::heap_release));
        f.emit(I::Call(start));
        // The call, reporting what it fails with.
        let ret = self.ret(func);
        let ret_val = c.val(&ret);
        let bytes = reference(rt::ty::bytes);
        let value = f.local(ret_val);
        let ok = f.open(I::Block(BlockType::Empty));
        f.open(I::Block(BlockType::Result(bytes)));
        f.open(I::TryTable(
            BlockType::Empty,
            vec![Catch::One {
                tag: rt::tag::fail,
                label: 0,
            }]
            .into(),
        ));
        match &target {
            Target::Call(target) => {
                for arg in &args {
                    f.emit(I::LocalGet(*arg));
                }
                f.emit(I::Call(*target));
            }
            Target::Tasks(task) => {
                for (arg, global) in args.iter().zip(&task.args) {
                    f.emit(I::LocalGet(*arg));
                    f.emit(I::GlobalSet(*global));
                }
                f.emit(I::RefFunc(task.run));
                f.emit(I::Call(rt::func::run_program));
                f.emit(I::GlobalGet(task.result));
            }
        }
        f.emit(I::LocalSet(value));
        // Globals the call gave new values drop what they held, as in
        // the interpreter.
        if let Some(settle) = settle_retired(c) {
            f.emit(I::Call(settle));
        }
        f.close();
        f.br(ok);
        f.close();
        report(c, &mut f, &format!("{}: error: ", func.name));
        f.close();
        // The result, lowered: a value that does not fit its WIT type
        // fails, as in the interpreter.
        if let Some(t) = &func.result {
            let (_, in_memory) = abi.flat_results(Some(t));
            let out = f.local(core_val(results[0]));
            let ok = f.open(I::Block(BlockType::Empty));
            f.open(I::Block(BlockType::Result(bytes)));
            f.open(I::TryTable(
                BlockType::Empty,
                vec![Catch::One {
                    tag: rt::tag::fail,
                    label: 0,
                }]
                .into(),
            ));
            if in_memory {
                let (size, align) = abi.layout(t);
                f.emit(I::I32Const(size as i32));
                f.emit(I::I32Const(align as i32));
                f.emit(I::Call(rt::func::alloc));
                f.emit(I::LocalSet(out));
                self.store(c, &mut f, t, value, out, 0)?;
            } else {
                let slot = f.local(ValType::I64);
                self.lower_flat(c, &mut f, t, value, &[slot])?;
                f.emit(I::LocalGet(slot));
                from_slot(&mut f, results[0]);
                f.emit(I::LocalSet(out));
            }
            f.close();
            f.br(ok);
            f.close();
            report(c, &mut f, &format!("{}: its result: ", func.name));
            f.close();
            f.emit(I::LocalGet(out));
        }
        c.m.define_func(index, f.finish()?);

        // Post-return: what the result took is the caller's no more.
        let mut f = FnGen::new(Rc::new([]), vals(&results), Ty::Nil, false);
        f.emit(I::I32Const(0));
        f.emit(I::Call(rt::func::heap_release));
        c.m.define_func(post, f.finish()?);
        Ok((index, post))
    }
}

/// With a message on the stack, print `prefix` and it on the console and
/// trap.
fn report(c: &mut Compiler, f: &mut FnGen, prefix: &str) {
    let message = f.local(reference(rt::ty::bytes));
    f.emit(I::LocalSet(message));
    f.text(c, prefix);
    f.emit(I::LocalGet(message));
    f.emit(I::Call(rt::func::concat));
    f.emit(I::Call(rt::func::print));
    f.emit(I::Unreachable);
}

/// `start`: run the file's top-level code (`main`) the first time an
/// export is called, as the interpreter loads the file then. An error
/// prints and traps, as there.
pub(super) fn start(c: &mut Compiler, main: u32) -> u32 {
    let started = c.m.add_global(
        wasm_encoder::GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        wasm_encoder::ConstExpr::i32_const(0),
    );
    c.m.name_global(started, "started");
    let ty = c.m.func_type(vec![], vec![]);
    let index = c.m.add_func(ty);
    c.m.name_func(index, "start");
    let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, false);
    f.emit(I::GlobalGet(started));
    f.open(I::If(BlockType::Empty));
    f.emit(I::Return);
    f.close();
    f.emit(I::I32Const(1));
    f.emit(I::GlobalSet(started));
    let ok = f.open(I::Block(BlockType::Empty));
    f.open(I::Block(BlockType::Result(reference(rt::ty::bytes))));
    f.open(I::TryTable(
        BlockType::Empty,
        vec![Catch::One {
            tag: rt::tag::fail,
            label: 0,
        }]
        .into(),
    ));
    f.emit(I::Call(main));
    // Globals given new values drop what they held.
    if let Some(settle) = settle_retired(c) {
        f.emit(I::Call(settle));
    }
    f.close();
    f.br(ok);
    f.close();
    report(c, &mut f, "error: ");
    f.close();
    c.m.define_func(index, f.finish().expect("few locals"));
    index
}

/// If the file has resources, the function dropping what globals held
/// before they were given new values (`helpers::Owed::Retired`), throwing
/// the first failure: as the interpreter's module does after its
/// top-level code and after each export call. A world's file never ends,
/// so what its globals hold now never drops.
fn settle_retired(c: &mut Compiler) -> Option<u32> {
    if !c.resources {
        return None;
    }
    let key = ("settle retired", String::new());
    if let Some(&index) = c.wit_helpers.get(&key) {
        return Some(index);
    }
    let settle = super::helpers::settle(c, super::helpers::Owed::Retired);
    let ty = c.m.func_type(vec![], vec![]);
    let index = c.m.add_func(ty);
    c.wit_helpers.insert(key, index);
    let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, false);
    let first = f.local(reference(rt::ty::bytes));
    f.emit(I::I32Const(0));
    f.emit(I::Call(settle));
    f.emit(I::LocalSet(first));
    f.throw_first(first);
    c.m.define_func(index, f.finish().expect("few locals"));
    Some(index)
}

/// A stand-in for an import, of its lowered core signature: [`super::link`]
/// makes it the import.
pub(super) fn stub(c: &mut Compiler, params: &[Core], results: &[Core]) -> u32 {
    let ty = c.m.plain_func_type(
        params.iter().map(|c| core_val(*c)).collect(),
        results.iter().map(|c| core_val(*c)).collect(),
    );
    let index = c.m.add_func(ty);
    let mut f = wasm_encoder::Function::new([]);
    f.instruction(&I::Unreachable);
    f.instruction(&I::End);
    c.m.define_func(index, f);
    index
}

/// An integer's bits (a slot) on the stack, as the `i64` holding the
/// value of WIT's integer type `ty`.
fn int_from_bits(f: &mut FnGen, ty: &AbiType) {
    match ty {
        AbiType::S8 => f.emit(I::I64Extend8S),
        AbiType::U8 => {
            f.emit(I::I64Const(0xff));
            f.emit(I::I64And);
        }
        AbiType::S16 => f.emit(I::I64Extend16S),
        AbiType::U16 => {
            f.emit(I::I64Const(0xffff));
            f.emit(I::I64And);
        }
        AbiType::S32 => f.emit(I::I64Extend32S),
        AbiType::U32 => {
            f.emit(I::I64Const(0xffff_ffff));
            f.emit(I::I64And);
        }
        _ => {}
    }
}
