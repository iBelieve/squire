//! A file that names a WIT world (`crate::module`), compiled: the glue
//! between its Squire functions and the component model's canonical ABI.
//! It does what `crate::abi` does for the interpreter's values.
//!
//! - Each import is a function taking and giving Squire's GC values,
//!   which the preamble's `__host(i, ...)` calls: it copies the arguments
//!   to core values and linear memory, calls the import, and copies its
//!   result back into GC values. The import itself is a stand-in function
//!   until `ModuleBuilder::finish` makes it a real import. An async import is
//!   called with the component model's async ABI: if the call is not done
//!   at once, the Squire task that made it suspends and the others run
//!   (`rt.wat`'s `wait_host`), so only they wait whose call it is.
//! - Each export is a function of the core signature the component model
//!   lifts, named as `wit-component` expects (`squire:todo/todos@0.1.0#add`):
//!   it copies its arguments into GC values, runs the file's top-level
//!   code the first time, calls the Squire function, and copies its
//!   result out. Its post-return function frees what the result took. An
//!   async export whose function can suspend is one of the component
//!   model's async functions instead: while its tasks wait, the component
//!   takes other calls, each with tasks of its own ([`Glue::export_tasks`]).
//!
//! - A resource the world imports is a struct holding its handle; one it
//!   exports goes in a table (a growing array, and a list of free slots)
//!   when a handle to it is handed out, its slot the handle's
//!   representation, and the destructor export takes it out and drops
//!   it. Each exported resource's `[resource-new]`, `[resource-rep]` and
//!   `[resource-drop]` are imports after the world's.
//!
//! Flat values pass through `i64` locals holding their bits, as the
//! interpreter's glue passes them through `u64` slots (`crate::abi`): an
//! `i32` or `f32` zero-extended, so a variant's cases can share a slot
//! with no conversion. Nothing stays in linear memory: what the glue puts
//! there for a call is a region, freed when the call is over, and what the
//! host puts there is freed as it is lifted (`rt/fmt.rs`).
//!
//! The top-level code runs as the instance starts: the kernel calls the
//! [`crate::module::LIFECYCLE`] export, whose error (the top-level code's)
//! fails the instance. As in the interpreter, a run-time error in an
//! export prints on the console, if the world imports it, and traps: a
//! Squire error is a bug, and the kernel restarts the component if its
//! graph says so.

use super::func::{FnGen, emit_zero};
use super::{CaseBody, Compiler, Constant, Lowered, reference, rt};
use crate::abi::{Abi, AbiType, Core, Parts, TypeDef};
use crate::ast::Holds;
use crate::module::{Descriptor, Func};
use crate::types::Ty;
use std::collections::HashMap;
use std::rc::Rc;
use wasm_encoder::{BlockType, Catch, HeapType, Instruction as I, MemArg, RefType, ValType};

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

fn core_vals(cores: &[Core]) -> Vec<ValType> {
    cores.iter().map(|core| core_val(*core)).collect()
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
            TypeDef::Record { .. } | TypeDef::Resource { .. } => unreachable!("not a variant"),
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
    /// The function, as tasks: it can suspend. And the stand-in for its
    /// `[task-return]` import, which takes the result.
    Tasks(super::AsTask, u32),
}

/// Generating glue: the world, and its types in Squire's and the ABI's
/// terms.
pub(super) struct Glue<'d> {
    pub desc: &'d Descriptor,
    /// For each resource the world exports, by its index in the world's
    /// types: the stand-ins for its `[resource-new]`, `[resource-rep]`
    /// and `[resource-drop]` imports.
    pub intrinsics: HashMap<u32, [u32; 3]>,
    /// For each kind of stream it passes, what makes and takes one.
    pub streams: Vec<super::wit_stream::Kind>,
}

/// A struct with a record's or tuple's parts, in a local: a record, a tuple,
/// or a case with named fields, whose tag comes before them.
#[derive(Clone, Copy)]
struct Struct {
    ty: u32,
    local: u32,
    /// Where its first field is.
    first: u32,
}

impl Struct {
    fn record(ty: u32, local: u32) -> Struct {
        Struct { ty, local, first: 0 }
    }

    /// Push its field `index`.
    fn get(self, f: &mut FnGen, index: usize) {
        f.emit(I::LocalGet(self.local));
        f.emit(I::StructGet {
            struct_type_index: self.ty,
            field_index: self.first + index as u32,
        });
    }
}

/// What a case being lowered holds.
enum Payload<'a> {
    None,
    /// A value of this type, in this local.
    One(&'a AbiType, u32),
    /// Named fields: those of this record type, in this struct.
    Fields(&'a AbiType, Struct),
}

/// A resource type's table's functions (see [`Glue::table`]).
#[derive(Clone, Copy)]
struct Table {
    /// (value) -> representation.
    put: u32,
    /// (representation) -> value, lent.
    get: u32,
    /// (representation) -> value, or null if it was taken already.
    take: u32,
}

impl<'d> Glue<'d> {
    pub(super) fn abi(&self) -> Abi<'d> {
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

    /// The core signature of an import: a result in memory is written
    /// where its last parameter points. An async one's result always is,
    /// and the call returns its status.
    pub fn lowered_signature(&self, func: &Func) -> (Vec<Core>, Vec<Core>) {
        let abi = self.abi();
        let (results, in_memory) = abi.flat_results(func.result.as_ref());
        if func.is_async {
            let (mut params, _) = abi.flat_async_params(&func.params);
            params.extend(func.result.as_ref().map(|_| Core::I32));
            return (params, vec![Core::I32]);
        }
        let (mut params, _) = abi.flat_params(&func.params);
        if in_memory {
            params.push(Core::I32);
            return (params, Vec::new());
        }
        (params, results)
    }

    /// The core parameters of an async export's `[task-return]` import: its
    /// result, or where it is in memory.
    pub fn returned_signature(&self, func: &Func) -> Vec<Core> {
        self.abi().flat_params(func.result.as_slice()).0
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
            Own(_) | Borrow(_) => {
                slot(f, 0);
                f.emit(I::I32WrapI64);
                self.lift_handle(c, f, ty)?;
            }
            Stream(k) => {
                slot(f, 0);
                slot(f, 1);
                f.emit(I::Call(self.streams[*k as usize].lift));
            }
            String | List(_) => {
                slot(f, 0);
                f.emit(I::I32WrapI64);
                slot(f, 1);
                f.emit(I::I32WrapI64);
                self.lift_buffer(c, f, ty)?;
            }
            _ if let Some(parts) = self.abi().parts(ty) => {
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record or tuple is a Squire one")
                };
                self.lift_fields(c, f, parts, slots)?;
                f.emit(I::StructNew(st));
            }
            _ => {
                let tag = f.local(ValType::I32);
                slot(f, 0);
                f.emit(I::I32WrapI64);
                f.emit(I::LocalSet(tag));
                let abi = self.abi();
                self.lift_case(c, f, ty, tag, &mut |glue, c, f, payload, named| {
                    let slots = &slots[1..1 + abi.flat(payload).len()];
                    match named {
                        true => glue.lift_fields(c, f, glue.fields(payload), slots),
                        false => glue.lift_flat(c, f, payload, slots),
                    }
                })?;
            }
        }
        Ok(())
    }

    /// Push the value of each of a record's or tuple's `parts`, which the
    /// slots hold.
    fn lift_fields(&self, c: &mut Compiler, f: &mut FnGen, parts: Parts, slots: &[u32]) -> Gen {
        let abi = self.abi();
        let mut at = 0;
        for t in parts.types() {
            let n = abi.flat(t).len();
            self.lift_flat(c, f, t, &slots[at..at + n])?;
            at += n;
        }
        Ok(())
    }

    /// The fields of the record `ty`, which holds a case's named fields.
    fn fields<'t>(&'t self, ty: &'t AbiType) -> Parts<'t> {
        self.abi().parts(ty).expect("a record")
    }

    /// Push the case of the variant `ty` whose ABI tag is in the local
    /// `tag`, its payload pushed by `payload` (the fields of the record it
    /// is, if told that the case has named fields); fail on a tag out of
    /// range, as the interpreter: "case 7 is out of range".
    fn lift_case(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        ty: &AbiType,
        tag: u32,
        payload: &mut dyn FnMut(&Self, &mut Compiler, &mut FnGen, &AbiType, bool) -> Gen,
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
            let tag = *squire_tag as i32;
            match (&squire[*squire_tag].1, held) {
                (Some(body), Some(t)) => {
                    f.emit(I::I32Const(tag));
                    payload(self, c, f, t, matches!(body.holds, Holds::Fields(_)))?;
                    f.emit(I::StructNew(body.ty));
                }
                // `Ok` and `Err` always hold a value in Squire: nil if
                // WIT's has none.
                (Some(body), None) => {
                    let value = c.constant_case(base, body.ty, tag, Constant::Small(0));
                    f.emit(I::GlobalGet(value));
                }
                (None, _) => {
                    let value = c.constant_case(base, base, tag, Constant::Nothing);
                    f.emit(I::GlobalGet(value));
                }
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

    /// With a string or list's address and length pushed, push its value,
    /// its memory then free.
    fn lift_buffer(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType) -> Gen {
        match ty {
            AbiType::String => f.emit(I::Call(rt::func::str_given)),
            AbiType::List(item) if **item == AbiType::U8 => f.emit(I::Call(rt::func::bytes_given)),
            AbiType::List(item) => {
                let lift = self.lift_list(c, item)?;
                f.emit(I::Call(lift));
            }
            _ => unreachable!("a string or list"),
        }
        Ok(())
    }

    /// The function lifting a list of `item`s: (address, length) to a
    /// Squire list, its memory then free.
    fn lift_list(&self, c: &mut Compiler, item: &AbiType) -> Result<u32, String> {
        let key = ("lift list", format!("{item:?}"));
        if let Some(&index) = c.wit_helpers.get(&key) {
            return Ok(index);
        }
        let item_ty = self.squire(item);
        let list_ty = Ty::list(item_ty.clone());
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
        if let Some((from_mem, _)) = held_alike(item).filter(|_| *item != AbiType::Char) {
            f.emit(I::LocalGet(0));
            f.emit(I::LocalGet(1));
            f.emit(I::Call(from_mem));
            f.emit(I::LocalSet(items));
        } else {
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
            f.array_set(array, &item_ty);
            f.emit(I::LocalGet(i));
            f.emit(I::I32Const(1));
            f.emit(I::I32Add);
            f.emit(I::LocalSet(i));
            f.br(next);
            f.close();
            f.close();
        }
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(1));
        f.emit(I::I32Const(size as i32));
        f.emit(I::I32Mul);
        f.emit(I::Call(rt::func::free));
        f.emit(I::LocalGet(1));
        f.emit(I::LocalGet(items));
        f.emit(I::I32Const(0));
        f.emit(I::StructNew(list));
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        Ok(index)
    }

    /// Push the value of `ty` in memory at the address in the local `ptr`
    /// plus `offset`.
    pub(super) fn load(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType, ptr: u32, offset: u32) -> Gen {
        use AbiType::*;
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
            Own(_) | Borrow(_) => {
                f.emit(I::I32Load(mem(offset, 2)));
                self.lift_handle(c, f, ty)?;
            }
            Stream(k) => {
                f.emit(I::I64Load32U(mem(offset, 2)));
                f.emit(I::LocalGet(ptr));
                f.emit(I::I64Load32U(mem(offset + 4, 2)));
                f.emit(I::Call(self.streams[*k as usize].lift));
            }
            String | List(_) => {
                f.emit(I::I32Load(mem(offset, 2)));
                f.emit(I::LocalGet(ptr));
                f.emit(I::I32Load(mem(offset + 4, 2)));
                self.lift_buffer(c, f, ty)?;
            }
            _ if let Some(parts) = self.abi().parts(ty) => {
                f.emit(I::Drop);
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record or tuple is a Squire one")
                };
                self.load_fields(c, f, parts, ptr, offset)?;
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
                self.lift_case(c, f, ty, tag, &mut |glue, c, f, payload, named| match named {
                    true => glue.load_fields(c, f, glue.fields(payload), ptr, payload_at),
                    false => glue.load(c, f, payload, ptr, payload_at),
                })?;
            }
        }
        Ok(())
    }

    /// Push the value of each of a record's or tuple's `parts`, in memory at
    /// the address in the local `ptr` plus `offset`.
    fn load_fields(&self, c: &mut Compiler, f: &mut FnGen, parts: Parts, ptr: u32, offset: u32) -> Gen {
        let abi = self.abi();
        let mut at = 0;
        for t in parts.types() {
            let (size, align) = abi.layout(t);
            at = align_to(at, align);
            self.load(c, f, t, ptr, offset + at)?;
            at += size;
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
            Own(_) | Borrow(_) => {
                self.lower_handle(c, f, ty)?;
                f.emit(I::I64ExtendI32U);
            }
            Stream(k) => {
                f.emit(I::Call(self.streams[*k as usize].lower));
                f.emit(I::LocalTee(slots[1]));
                f.emit(I::I64Const(32));
                f.emit(I::I64ShrU);
                f.emit(I::LocalGet(slots[1]));
                f.emit(I::I64Const(0xffff_ffff));
                f.emit(I::I64And);
                f.emit(I::LocalSet(slots[0]));
                f.emit(I::LocalSet(slots[1]));
                return Ok(());
            }
            String | List(_) => {
                self.lower_buffer(c, f, ty)?;
                f.emit(I::I64ExtendI32U);
                f.emit(I::LocalSet(slots[1]));
                f.emit(I::I64ExtendI32U);
            }
            _ if let Some(parts) = self.abi().parts(ty) => {
                f.emit(I::Drop);
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record or tuple is a Squire one")
                };
                return self.lower_fields(c, f, parts, Struct::record(st, value), slots);
            }
            _ => {
                f.emit(I::Drop);
                for &s in &slots[1..] {
                    f.emit(I::I64Const(0));
                    f.emit(I::LocalSet(s));
                }
                self.lower_case(c, f, ty, value, &mut |glue, c, f, case, payload| {
                    f.emit(I::I64Const(case as i64));
                    f.emit(I::LocalSet(slots[0]));
                    let slots = |t| &slots[1..1 + glue.abi().flat(t).len()];
                    match payload {
                        Payload::None => Ok(()),
                        Payload::One(t, held) => glue.lower_flat(c, f, t, held, slots(t)),
                        Payload::Fields(t, from) => glue.lower_fields(c, f, glue.fields(t), from, slots(t)),
                    }
                })?;
                return Ok(());
            }
        }
        f.emit(I::LocalSet(slots[0]));
        Ok(())
    }

    /// Set the slots to the flat values of a record's or tuple's `parts`, in
    /// the struct `from`.
    fn lower_fields(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        parts: Parts,
        from: Struct,
        slots: &[u32],
    ) -> Gen {
        let abi = self.abi();
        let mut at = 0;
        for (index, t) in parts.types().enumerate() {
            let n = abi.flat(t).len();
            let field = f.local(c.val(&self.squire(t)));
            from.get(f, index);
            f.emit(I::LocalSet(field));
            self.lower_flat(c, f, t, field, &slots[at..at + n])?;
            at += n;
        }
        Ok(())
    }

    /// Branch on the case of the variant `ty` in the local `value`: for
    /// each, `case` gets the ABI's tag and its payload.
    fn lower_case(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        ty: &AbiType,
        value: u32,
        case: &mut dyn FnMut(&Self, &mut Compiler, &mut FnGen, usize, Payload) -> Gen,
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
            let payload = match (&squire[tag].1, &abi_cases[abi_case].1) {
                (Some(CaseBody { ty: st, holds }), Some(t)) => {
                    f.emit(I::LocalGet(value));
                    f.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                    if let Holds::One(held) = holds {
                        let local = f.local(c.val(held));
                        f.emit(I::StructGet {
                            struct_type_index: *st,
                            field_index: 1,
                        });
                        f.emit(I::LocalSet(local));
                        Payload::One(t, local)
                    } else {
                        let local = f.local(reference(*st));
                        f.emit(I::LocalSet(local));
                        let from = Struct {
                            ty: *st,
                            local,
                            first: 1,
                        };
                        Payload::Fields(t, from)
                    }
                }
                _ => Payload::None,
            };
            case(self, c, f, abi_case, payload)?;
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
        let item_ty = self.squire(item);
        let list_ty = Ty::list(item_ty.clone());
        let Lowered::List { list, array } = c.lower(&list_ty) else {
            unreachable!("a list")
        };
        let func_ty = c.m.func_type(vec![reference(list)], vec![ValType::I32]);
        let index = c.m.add_func(func_ty);
        c.wit_helpers.insert(key, index);
        let mut f = FnGen::new(Rc::new([]), vec![reference(list)], Ty::Nil, false);
        let (size, _) = self.abi().layout(item);
        let len = f.local(ValType::I32);
        let ptr = f.local(ValType::I32);
        let i = f.local(ValType::I32);
        let at = f.local(ValType::I32);
        let items = f.local(reference(array));
        let value = f.local(c.val(&self.squire(item)));
        f.emit(I::LocalGet(0));
        f.emit(I::StructGet {
            struct_type_index: list,
            field_index: 0,
        });
        f.emit(I::LocalSet(len));
        // A list of 2^28 items, the most, only fits if each takes less than
        // 16 bytes.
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
        f.emit(I::Call(rt::func::alloc));
        f.emit(I::LocalSet(ptr));
        f.emit(I::LocalGet(0));
        f.emit(I::StructGet {
            struct_type_index: list,
            field_index: 1,
        });
        f.emit(I::LocalSet(items));
        if let Some((_, to_mem)) = held_alike(item) {
            f.emit(I::LocalGet(items));
            f.emit(I::LocalGet(len));
            f.emit(I::LocalGet(ptr));
            f.emit(I::Call(to_mem));
        } else {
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
            f.emit(I::LocalGet(items));
            f.emit(I::LocalGet(i));
            f.array_get(array, &item_ty);
            f.emit(I::LocalSet(value));
            self.store(c, &mut f, item, value, at, 0)?;
            f.emit(I::LocalGet(i));
            f.emit(I::I32Const(1));
            f.emit(I::I32Add);
            f.emit(I::LocalSet(i));
            f.br(next);
            f.close();
            f.close();
        }
        f.emit(I::LocalGet(ptr));
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        Ok(index)
    }

    /// Store the value of `ty` in the local `value` in memory at the
    /// address in the local `ptr` plus `offset`.
    pub(super) fn store(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        ty: &AbiType,
        value: u32,
        ptr: u32,
        offset: u32,
    ) -> Gen {
        use AbiType::*;
        match ty {
            _ if let Some(parts) = self.abi().parts(ty) => {
                let Lowered::Record { ty: st, .. } = c.lower(&self.squire(ty)) else {
                    unreachable!("a record or tuple is a Squire one")
                };
                return self.store_fields(c, f, parts, Struct::record(st, value), ptr, offset);
            }
            Option(_) | Result(..) | Named(_) => {
                let disc = discriminant_size(cases(self.desc, ty).len());
                let payload_at = offset + self.payload_offset(ty);
                return self.lower_case(c, f, ty, value, &mut |glue, c, f, case, payload| {
                    f.emit(I::LocalGet(ptr));
                    f.emit(I::I32Const(case as i32));
                    match disc {
                        1 => f.emit(I::I32Store8(mem(offset, 0))),
                        2 => f.emit(I::I32Store16(mem(offset, 1))),
                        _ => f.emit(I::I32Store(mem(offset, 2))),
                    }
                    match payload {
                        Payload::None => Ok(()),
                        Payload::One(t, held) => glue.store(c, f, t, held, ptr, payload_at),
                        Payload::Fields(t, from) => {
                            glue.store_fields(c, f, glue.fields(t), from, ptr, payload_at)
                        }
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
            Own(_) | Borrow(_) => {
                self.lower_handle(c, f, ty)?;
                f.emit(I::I32Store(mem(offset, 2)));
            }
            Stream(k) => {
                // Both handles at once, the stream's first.
                f.emit(I::Call(self.streams[*k as usize].lower));
                f.emit(I::I64Store(mem(offset, 2)));
            }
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

    /// Store a record's or tuple's `parts`, in the struct `from`, in memory at
    /// the address in the local `ptr` plus `offset`.
    fn store_fields(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        parts: Parts,
        from: Struct,
        ptr: u32,
        offset: u32,
    ) -> Gen {
        let abi = self.abi();
        let mut at = 0;
        for (index, t) in parts.types().enumerate() {
            let (size, align) = abi.layout(t);
            at = align_to(at, align);
            let field = f.local(c.val(&self.squire(t)));
            from.get(f, index);
            f.emit(I::LocalSet(field));
            self.store(c, f, t, field, ptr, offset + at)?;
            at += size;
        }
        Ok(())
    }

    // Resources.

    /// The resource type `t`: its Squire type, struct, and whether the
    /// world imports it.
    fn resource(&self, c: &mut Compiler, t: u32) -> (Ty, u32, bool) {
        let TypeDef::Resource { name, imported } = &self.desc.types[t as usize] else {
            unreachable!("a handle of a resource")
        };
        let ty = Ty::named(name, vec![]);
        let Lowered::Record { ty: st, .. } = c.lower(&ty) else {
            unreachable!("a resource is a struct")
        };
        (ty, st, *imported)
    }

    /// With a handle on the stack (an `i32`; for a resource the world
    /// exports, lent, its representation), push the resource: for an
    /// imported one, a new value holding the handle; for an exported one,
    /// the one in its table (owned: taken out, and the handle dropped).
    fn lift_handle(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType) -> Gen {
        let (t, own) = match ty {
            AbiType::Own(t) => (*t, true),
            AbiType::Borrow(t) => (*t, false),
            _ => unreachable!("a handle"),
        };
        let (_, st, imported) = self.resource(c, t);
        if imported {
            f.emit(I::I64ExtendI32U);
            f.emit(I::StructNew(st));
            return Ok(());
        }
        let table = self.table(c, t);
        if !own {
            f.emit(I::Call(table.get));
            return Ok(());
        }
        let key = ("lift own", format!("{t}"));
        let index = match c.wit_helpers.get(&key) {
            Some(&index) => index,
            None => {
                let [_, rep, drop] = self.intrinsics[&t];
                let func_ty = c.m.func_type(vec![ValType::I32], vec![reference(st)]);
                let index = c.m.add_func(func_ty);
                c.wit_helpers.insert(key, index);
                let mut g = FnGen::new(Rc::new([]), vec![ValType::I32], Ty::Nil, false);
                let value = g.local(reference(st));
                g.emit(I::LocalGet(0));
                g.emit(I::Call(rep));
                g.emit(I::Call(table.take));
                g.emit(I::LocalSet(value));
                // Its destructor runs now, and finds it taken.
                g.emit(I::LocalGet(0));
                g.emit(I::Call(drop));
                g.emit(I::LocalGet(value));
                let body = g.finish(c)?;
                c.m.define_func(index, body);
                index
            }
        };
        f.emit(I::Call(index));
        Ok(())
    }

    /// With a resource on the stack, push its handle (an `i32`): an
    /// imported one's own, or for an exported one (owned), a new handle
    /// owning it, which goes in its table.
    fn lower_handle(&self, c: &mut Compiler, f: &mut FnGen, ty: &AbiType) -> Gen {
        let (t, own) = match ty {
            AbiType::Own(t) => (*t, true),
            AbiType::Borrow(t) => (*t, false),
            _ => unreachable!("a handle"),
        };
        let (_, st, imported) = self.resource(c, t);
        if imported {
            f.emit(I::StructGet {
                struct_type_index: st,
                field_index: 0,
            });
            f.emit(I::I32WrapI64);
            return Ok(());
        }
        if !own {
            return Err(format!(
                "Squire cannot lend its own {} to another component yet",
                self.desc.types[t as usize].name()
            ));
        }
        let table = self.table(c, t);
        f.emit(I::Call(table.put));
        f.emit(I::Call(self.intrinsics[&t][0]));
        Ok(())
    }

    /// The table of the resources of the exported type `t` handed out: a
    /// growing array of them, a handle's representation the index of its
    /// slot, and a list of the free slots.
    fn table(&self, c: &mut Compiler, t: u32) -> Table {
        let key = ("table", format!("{t}"));
        if let Some(&put) = c.wit_helpers.get(&key) {
            return Table {
                put,
                get: put + 1,
                take: put + 2,
            };
        }
        let (ty, st, _) = self.resource(c, t);
        let Lowered::List { array, .. } = c.lower(&Ty::list(ty)) else {
            unreachable!("a list")
        };
        let global = |c: &mut Compiler, val: ValType| {
            c.m.add_global(
                wasm_encoder::GlobalType {
                    val_type: val,
                    mutable: true,
                    shared: false,
                },
                &[super::zero(val)],
            )
        };
        let items = global(c, reference(array));
        let len = global(c, ValType::I32);
        let free = global(c, reference(rt::ty::arr_int));
        let nfree = global(c, ValType::I32);
        let value = reference(st);
        let put_ty = c.m.func_type(vec![value], vec![ValType::I32]);
        let get_ty = c.m.func_type(vec![ValType::I32], vec![value]);
        let put = c.m.add_func(put_ty);
        let get = c.m.add_func(get_ty);
        let take = c.m.add_func(get_ty);
        assert_eq!((get, take), (put + 1, put + 2), "added in a row");
        c.wit_helpers.insert(key, put);

        // Grow the array in `global` (of `arr`, in which a slot is worth
        // `zero`) if `used` fills it.
        let grow = |f: &mut FnGen, global: u32, used: u32, arr: u32| {
            f.emit(I::GlobalGet(global));
            f.emit(I::RefIsNull);
            f.open(I::If(BlockType::Empty));
            f.emit(I::I32Const(8));
            f.emit(I::ArrayNewDefault(arr));
            f.emit(I::GlobalSet(global));
            f.close();
            f.emit(I::GlobalGet(used));
            f.emit(I::GlobalGet(global));
            f.emit(I::ArrayLen);
            f.emit(I::I32Eq);
            f.open(I::If(BlockType::Empty));
            let bigger = f.local(reference(arr));
            f.emit(I::GlobalGet(used));
            f.emit(I::I32Const(2));
            f.emit(I::I32Mul);
            f.emit(I::ArrayNewDefault(arr));
            f.emit(I::LocalTee(bigger));
            f.emit(I::I32Const(0));
            f.emit(I::GlobalGet(global));
            f.emit(I::I32Const(0));
            f.emit(I::GlobalGet(used));
            f.emit(I::ArrayCopy {
                array_type_index_dst: arr,
                array_type_index_src: arr,
            });
            f.emit(I::LocalGet(bigger));
            f.emit(I::GlobalSet(global));
            f.close();
        };

        // put: a free slot if there is one, else a new one at the end.
        let mut f = FnGen::new(Rc::new([]), vec![value], Ty::Nil, false);
        let rep = f.local(ValType::I32);
        f.emit(I::GlobalGet(nfree));
        f.open(I::If(BlockType::Empty));
        f.emit(I::GlobalGet(nfree));
        f.emit(I::I32Const(1));
        f.emit(I::I32Sub);
        f.emit(I::GlobalSet(nfree));
        f.emit(I::GlobalGet(free));
        f.emit(I::GlobalGet(nfree));
        f.emit(I::ArrayGet(rt::ty::arr_int));
        f.emit(I::I32WrapI64);
        f.emit(I::LocalSet(rep));
        f.emit(I::Else);
        grow(&mut f, items, len, array);
        f.emit(I::GlobalGet(len));
        f.emit(I::LocalSet(rep));
        f.emit(I::GlobalGet(len));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        f.emit(I::GlobalSet(len));
        f.close();
        f.emit(I::GlobalGet(items));
        f.emit(I::LocalGet(rep));
        f.emit(I::LocalGet(0));
        f.emit(I::ArraySet(array));
        f.emit(I::LocalGet(rep));
        let body = f.finish(c).expect("few locals");
        c.m.define_func(put, body);

        // get: the slot's value (a representation is always one handed
        // out, and not taken back while a handle has it).
        let mut f = FnGen::new(Rc::new([]), vec![ValType::I32], Ty::Nil, false);
        f.emit(I::GlobalGet(items));
        f.emit(I::LocalGet(0));
        f.emit(I::ArrayGet(array));
        let body = f.finish(c).expect("few locals");
        c.m.define_func(get, body);

        // take: the slot's value, the slot then free.
        let mut f = FnGen::new(Rc::new([]), vec![ValType::I32], Ty::Nil, false);
        let out = f.local(value);
        f.emit(I::GlobalGet(items));
        f.emit(I::LocalGet(0));
        f.emit(I::ArrayGet(array));
        f.emit(I::LocalTee(out));
        f.emit(I::RefIsNull);
        f.open(I::If(BlockType::Empty));
        f.emit(I::RefNull(HeapType::Concrete(st)));
        f.emit(I::Return);
        f.close();
        f.emit(I::GlobalGet(items));
        f.emit(I::LocalGet(0));
        f.emit(I::RefNull(HeapType::Concrete(st)));
        f.emit(I::ArraySet(array));
        grow(&mut f, free, nfree, rt::ty::arr_int);
        f.emit(I::GlobalGet(free));
        f.emit(I::GlobalGet(nfree));
        f.emit(I::LocalGet(0));
        f.emit(I::I64ExtendI32U);
        f.emit(I::ArraySet(rt::ty::arr_int));
        f.emit(I::GlobalGet(nfree));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        f.emit(I::GlobalSet(nfree));
        f.emit(I::LocalGet(out));
        let body = f.finish(c).expect("few locals");
        c.m.define_func(take, body);
        Table { put, get, take }
    }

    /// The destructor of the exported resource type `t`: the last handle
    /// to one is gone, so it drops, unless the file took it back already.
    /// A failure prints and traps, as the interpreter's.
    pub fn dtor(&self, c: &mut Compiler, t: u32) -> Result<u32, String> {
        let (ty, st, _) = self.resource(c, t);
        let table = self.table(c, t);
        let func_ty = c.m.plain_func_type(vec![ValType::I32], vec![]);
        let index = c.m.add_func(func_ty);
        let mut f = FnGen::new(Rc::new([]), vec![ValType::I32], Ty::Nil, false);
        let value = f.local(reference(st));
        f.emit(I::LocalGet(0));
        f.emit(I::Call(table.take));
        f.emit(I::LocalSet(value));
        if c.checker.affine(&ty) {
            let drop = super::helpers::drop(c, &ty)?;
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
            f.emit(I::LocalGet(value));
            f.emit(I::Call(drop));
            if let Some(settle) = settle_retired(c) {
                f.emit(I::Call(settle));
            }
            f.close();
            f.br(ok);
            f.close();
            report(
                c,
                &mut f,
                &format!("{}.drop: error: ", self.desc.types[t as usize].name()),
            );
            f.close();
        }
        self.tell(&mut f);
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        Ok(index)
    }

    /// Code that cannot wait ran: calls of async exports that look for
    /// something look again.
    fn tell(&self, f: &mut FnGen) {
        if self.desc.exports.iter().any(|func| func.is_async) {
            f.emit(I::I32Const(0));
            f.emit(I::Call(rt::func::tell));
        }
    }

    // The functions.

    /// Fail naming the import `name`, as the interpreter does, if what
    /// `code` does fails (an argument that does not fit its WIT type).
    fn naming(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        name: &str,
        code: impl FnOnce(&mut Compiler, &mut FnGen) -> Gen,
    ) -> Gen {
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
        code(c, f)?;
        f.close();
        f.br(ok);
        f.close();
        let message = f.local(bytes);
        f.emit(I::LocalSet(message));
        f.text(c, &format!("{name}: "));
        f.emit(I::LocalGet(message));
        f.emit(I::Call(rt::func::concat));
        f.emit(I::Call(rt::func::fail));
        f.close();
        Ok(())
    }

    /// Allocate room for a value of `layout` in the open region: a local
    /// holding its address.
    pub(super) fn room(&self, f: &mut FnGen, (size, _): (u32, u32)) -> u32 {
        let ptr = f.local(ValType::I32);
        f.emit(I::I32Const(size as i32));
        f.emit(I::Call(rt::func::alloc));
        f.emit(I::LocalSet(ptr));
        ptr
    }

    /// Lower the import `func`'s arguments, its first parameters, as
    /// `flat` values or, if there are too many, `in_memory`: slots holding
    /// what to call it with.
    fn lower_args(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        func: &Func,
        (flat, in_memory): (Vec<Core>, bool),
    ) -> Result<Vec<(u32, Core)>, String> {
        let abi = self.abi();
        if in_memory {
            let ptr = self.room(f, abi.params_layout(&func.params));
            let mut at = 0;
            for (i, t) in func.params.iter().enumerate() {
                let (size, align) = abi.layout(t);
                at = align_to(at, align);
                self.store(c, f, t, i as u32, ptr, at)?;
                at += size;
            }
            let slot = f.local(ValType::I64);
            f.emit(I::LocalGet(ptr));
            f.emit(I::I64ExtendI32U);
            f.emit(I::LocalSet(slot));
            return Ok(vec![(slot, Core::I32)]);
        }
        let slots: Vec<u32> = flat.iter().map(|_| f.local(ValType::I64)).collect();
        let mut at = 0;
        for (i, t) in func.params.iter().enumerate() {
            let n = abi.flat(t).len();
            self.lower_flat(c, f, t, i as u32, &slots[at..at + n])?;
            at += n;
        }
        Ok(slots.into_iter().zip(flat).collect())
    }

    /// The function the preamble's `__host(import, ...)` calls: Squire
    /// values in, the import's result as a Squire value out.
    pub fn import(&self, c: &mut Compiler, func: &Func, import: u32, index: u32) -> Gen {
        let params: Vec<ValType> = func.params.iter().map(|t| c.val(&self.squire(t))).collect();
        let mut f = FnGen::new(Rc::new([]), params, Ty::Nil, false);
        let value = f.local(c.val(&self.ret(func)));
        let region = f.local(ValType::I32);
        match func.is_async {
            true => self.call_async(c, &mut f, func, import, value, region)?,
            false => self.call_sync(c, &mut f, func, import, value, region)?,
        }
        f.emit(I::LocalGet(region));
        f.emit(I::Call(rt::func::region_free));
        f.emit(I::LocalGet(value));
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        Ok(())
    }

    /// Call the import `func`, setting the local `value` to its result,
    /// and `region` to what the call used of linear memory.
    fn call_sync(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        func: &Func,
        import: u32,
        value: u32,
        region: u32,
    ) -> Gen {
        let abi = self.abi();
        f.emit(I::Call(rt::func::region));
        f.emit(I::LocalSet(region));
        self.naming(c, f, &func.name, |c, f| {
            let args = self.lower_args(c, f, func, abi.flat_params(&func.params))?;
            let (results, in_memory) = abi.flat_results(func.result.as_ref());
            let out = match &func.result {
                Some(t) if in_memory => Some(self.room(f, abi.layout(t))),
                _ => None,
            };
            push_args(f, &args, out);
            f.emit(I::Call(import));
            match (&func.result, out) {
                (None, _) => emit_zero(f, ValType::I32),
                (Some(t), Some(out)) => self.load(c, f, t, out, 0)?,
                (Some(t), None) => {
                    let slot = f.local(ValType::I64);
                    to_slot(f, results[0]);
                    f.emit(I::LocalSet(slot));
                    self.lift_flat(c, f, t, &[slot])?;
                }
            }
            f.emit(I::LocalSet(value));
            Ok(())
        })?;
        f.emit(I::LocalGet(region));
        f.emit(I::Call(rt::func::region_end));
        f.emit(I::LocalSet(region));
        Ok(())
    }

    /// [`call_sync`](Self::call_sync) for an async import: if the call is
    /// not done at once, the running task suspends here (as `rt.wat`'s
    /// `yield_now` does), and the function runs again as the task resumes,
    /// the call done.
    fn call_async(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        func: &Func,
        import: u32,
        value: u32,
        region: u32,
    ) -> Gen {
        let abi = self.abi();
        f.emit(I::GlobalGet(rt::global::mode));
        f.emit(I::I32Const(super::suspend::REWINDING));
        f.emit(I::I32Eq);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Call(rt::func::resumed));
        f.emit(I::GlobalGet(rt::global::current));
        f.emit(I::StructGet {
            struct_type_index: rt::ty::task,
            field_index: super::suspend::TASK_MEMORY,
        });
        f.emit(I::LocalSet(region));
        if c.starts {
            f.emit(I::GlobalGet(rt::global::mode));
            f.open(I::If(BlockType::Empty));
            self.leave_call(c, f, func)?;
            f.emit(I::LocalGet(value));
            f.emit(I::Return);
            f.close();
        }
        f.emit(I::Else);
        f.emit(I::Call(rt::func::region));
        f.emit(I::LocalSet(region));
        let status = f.local(ValType::I32);
        self.naming(c, f, &func.name, |c, f| {
            let args = self.lower_args(c, f, func, abi.flat_async_params(&func.params))?;
            // The last buffer of the region, which names it: as the task
            // resumes, the result is there.
            let out = func.result.as_ref().map(|t| self.room(f, abi.layout(t)));
            f.emit(I::LocalGet(region));
            f.emit(I::Call(rt::func::region_end));
            f.emit(I::LocalSet(region));
            push_args(f, &args, out);
            f.emit(I::Call(import));
            f.emit(I::LocalSet(status));
            Ok(())
        })?;
        f.emit(I::LocalGet(status));
        f.emit(I::I32Const(RETURNED));
        f.emit(I::I32Ne);
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(status));
        f.emit(I::LocalGet(region));
        f.emit(I::Call(rt::func::wait_host));
        f.emit(I::LocalGet(value));
        f.emit(I::Return);
        f.close();
        f.close();
        if let Some(t) = &func.result {
            self.naming(c, f, &func.name, |c, f| {
                self.load(c, f, t, region, 0)?;
                f.emit(I::LocalSet(value));
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Export `func` as `name`, calling the Squire function `target` (after
    /// `start`): as the component model's async functions are if it can
    /// suspend, or else as one that runs from start to finish.
    pub fn export(&self, c: &mut Compiler, func: &Func, name: &str, target: Target, start: u32) -> Gen {
        match target {
            Target::Call(target) => self.export_call(c, func, name, target, start),
            Target::Tasks(task, returned) => self.export_tasks(c, func, name, &task, returned, start),
        }
    }

    /// The function that lifts the export `func`'s arguments, and then runs
    /// the file's top-level code (`start`), so far; its index; and the
    /// locals holding the arguments.
    fn export_start(
        &self,
        c: &mut Compiler,
        func: &Func,
        results: &[Core],
        start: u32,
    ) -> Result<(u32, FnGen, Vec<u32>), String> {
        let abi = self.abi();
        let (params, in_memory) = abi.flat_params(&func.params);
        let ty = c.m.plain_func_type(core_vals(&params), core_vals(results));
        let index = c.m.add_func(ty);
        c.m.name_func(index, format!("export.{}", func.name));
        let mut f = FnGen::new(Rc::new([]), core_vals(&params), Ty::Nil, false);
        let args: Vec<u32> = func
            .params
            .iter()
            .map(|t| f.local(c.val(&self.squire(t))))
            .collect();
        if in_memory {
            let mut at = 0;
            for (t, arg) in func.params.iter().zip(&args) {
                let (size, align) = abi.layout(t);
                at = align_to(at, align);
                self.load(c, &mut f, t, 0, at)?;
                f.emit(I::LocalSet(*arg));
                at += size;
            }
            f.emit(I::LocalGet(0));
            f.emit(I::I32Const(abi.params_layout(&func.params).0 as i32));
            f.emit(I::Call(rt::func::free));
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
        f.emit(I::Call(start));
        Ok((index, f, args))
    }

    /// The export `func`, for a function that cannot suspend, and its
    /// post-return.
    fn export_call(&self, c: &mut Compiler, func: &Func, name: &str, target: u32, start: u32) -> Gen {
        let abi = self.abi();
        let (results, in_memory) = abi.flat_results(func.result.as_ref());
        let (index, mut f, args) = self.export_start(c, func, &results, start)?;
        let value = f.local(c.val(&self.ret(func)));
        reported(c, &mut f, &format!("{}: error: ", func.name), |c, f| {
            for arg in &args {
                f.emit(I::LocalGet(*arg));
            }
            f.emit(I::Call(target));
            f.emit(I::LocalSet(value));
            // Imported resources lent to it: their handles drop, the last
            // first, as in the interpreter.
            for i in self.lent(func).into_iter().rev() {
                let drop = super::helpers::drop(c, &self.squire(&func.params[i]))?;
                f.emit(I::LocalGet(args[i]));
                f.emit(I::Call(drop));
            }
            // Globals the call gave new values drop what they held, as in
            // the interpreter.
            if let Some(settle) = settle_retired(c) {
                f.emit(I::Call(settle));
            }
            Ok(())
        })?;
        // The result, lowered: a value that does not fit its WIT type
        // fails, as in the interpreter.
        if let Some(t) = &func.result {
            let out = f.local(core_val(results[0]));
            reported(c, &mut f, &format!("{}: its result: ", func.name), |c, f| {
                if in_memory {
                    let region = open_region(f);
                    let ptr = self.room(f, abi.layout(t));
                    f.emit(I::LocalGet(ptr));
                    f.emit(I::LocalSet(out));
                    self.store(c, f, t, value, ptr, 0)?;
                    return_region(f, region);
                } else {
                    let slot = f.local(ValType::I64);
                    self.lower_flat(c, f, t, value, &[slot])?;
                    f.emit(I::LocalGet(slot));
                    from_slot(f, results[0]);
                    f.emit(I::LocalSet(out));
                }
                Ok(())
            })?;
            f.emit(I::LocalGet(out));
        }
        self.tell(&mut f);
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        c.m.export_func(name, index);

        // Post-return: what the result took is the caller's no more.
        let post_ty = c.m.plain_func_type(core_vals(&results), vec![]);
        let post = c.m.add_func(post_ty);
        c.m.name_func(post, format!("export.{}.post", func.name));
        let mut f = FnGen::new(Rc::new([]), core_vals(&results), Ty::Nil, false);
        f.emit(I::Call(rt::func::post_return));
        let body = f.finish(c)?;
        c.m.define_func(post, body);
        c.m.export_func(&format!("cabi_post_{name}"), post);
        Ok(())
    }

    /// The export `func`, for a function that can suspend. The component
    /// model starts a call with one function, and calls another back each
    /// time what the call waits for happened: both run the call's tasks as
    /// far as they go, and return what it waits for next (`rt.wat`'s
    /// `go_on`). Other calls run meanwhile. The result goes to an import,
    /// `returned`.
    fn export_tasks(
        &self,
        c: &mut Compiler,
        func: &Func,
        name: &str,
        task: &super::AsTask,
        returned: u32,
        start: u32,
    ) -> Gen {
        let code = [ValType::I32];
        let ended = self.end_tasks(c, func, task, returned)?;
        let failed = format!("{}: error: ", func.name);

        let (index, mut f, args) = self.export_start(c, func, &[Core::I32], start)?;
        let next = f.local(ValType::I32);
        reported(c, &mut f, &failed, |_, f| {
            for (arg, global) in args.iter().zip(&task.args) {
                f.emit(I::LocalGet(*arg));
                f.emit(I::GlobalSet(*global));
            }
            f.emit(I::RefFunc(task.run));
            let lent = self.lent(func);
            for i in &lent {
                f.emit(I::LocalGet(args[*i]));
            }
            f.emit(I::ArrayNewFixed {
                array_type_index: rt::ty::frames,
                array_size: lent.len() as u32,
            });
            f.emit(I::Call(rt::func::open_call));
            f.emit(I::LocalSet(next));
            Ok(())
        })?;
        f.emit(I::LocalGet(next));
        f.emit(I::Call(ended));
        f.emit(I::LocalTee(next));
        f.emit(I::Call(rt::func::tell));
        f.emit(I::LocalGet(next));
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        c.m.export_func(&format!("[async-lift]{name}"), index);

        // An event, and what it is about.
        let event = vec![ValType::I32; 3];
        let ty = c.m.plain_func_type(event.clone(), code.into());
        let index = c.m.add_func(ty);
        c.m.name_func(index, format!("export.{}.callback", func.name));
        let mut f = FnGen::new(Rc::new([]), event, Ty::Nil, false);
        let next = f.local(ValType::I32);
        reported(c, &mut f, &failed, |_, f| {
            for param in 0..3 {
                f.emit(I::LocalGet(param));
            }
            f.emit(I::Call(rt::func::resume));
            f.emit(I::LocalSet(next));
            Ok(())
        })?;
        f.emit(I::LocalGet(next));
        f.emit(I::Call(ended));
        f.emit(I::LocalTee(next));
        f.emit(I::Call(rt::func::tell));
        f.emit(I::LocalGet(next));
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        c.m.export_func(&format!("[callback][async-lift]{name}"), index);
        Ok(())
    }

    /// The function that ends a call of the export `func`, given what
    /// `go_on` returned: if the call is done, its result goes to
    /// `returned`. It returns what it is given.
    fn end_tasks(
        &self,
        c: &mut Compiler,
        func: &Func,
        task: &super::AsTask,
        returned: u32,
    ) -> Result<u32, String> {
        let abi = self.abi();
        let ty = c.m.func_type(vec![ValType::I32], vec![ValType::I32]);
        let index = c.m.add_func(ty);
        c.m.name_func(index, format!("export.{}.end", func.name));
        let mut f = FnGen::new(Rc::new([]), vec![ValType::I32], Ty::Nil, false);
        f.emit(I::LocalGet(0));
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(0));
        f.emit(I::Return);
        f.close();
        // The call ends once its result is given, and the streams it gave
        // away are written (`wit_stream`), and the tasks it started done.
        let streams = !self.desc.streams.is_empty() || c.starts;
        let close = |c: &mut Compiler, f: &mut FnGen| {
            f.emit(I::Call(rt::func::close_call));
            if let Some(settle) = settle_retired(c) {
                f.emit(I::Call(settle));
            }
        };
        if streams {
            f.emit(I::GlobalGet(rt::global::call));
            f.emit(I::StructGet {
                struct_type_index: rt::ty::call,
                field_index: CALL_DONE,
            });
            f.open(I::If(BlockType::Empty));
            reported(c, &mut f, &format!("{}: error: ", func.name), |c, f| {
                close(c, f);
                Ok(())
            })?;
            f.emit(I::I32Const(0));
            f.emit(I::Return);
            f.close();
        }
        let value = f.local(c.val(&self.ret(func)));
        f.emit(I::GlobalGet(task.result));
        f.emit(I::LocalSet(value));
        reported(c, &mut f, &format!("{}: error: ", func.name), |c, f| {
            // As in `export_call`: what was lent to it, then what globals
            // held.
            for (place, i) in self.lent(func).into_iter().enumerate().rev() {
                let t = self.squire(&func.params[i]);
                let drop = super::helpers::drop(c, &t)?;
                let ValType::Ref(resource) = c.val(&t) else {
                    unreachable!("a resource is a struct");
                };
                f.emit(I::GlobalGet(rt::global::call));
                f.emit(I::StructGet {
                    struct_type_index: rt::ty::call,
                    field_index: CALL_ARGS,
                });
                f.emit(I::I32Const(place as i32));
                f.emit(I::ArrayGet(rt::ty::frames));
                f.emit(I::RefCastNullable(resource.heap_type));
                if !resource.nullable {
                    f.emit(I::RefAsNonNull);
                }
                f.emit(I::Call(drop));
            }
            // What it started, or writes a stream it gave, goes on.
            match streams {
                true => {
                    if let Some(settle) = settle_retired(c) {
                        f.emit(I::Call(settle));
                    }
                }
                false => close(c, f),
            }
            Ok(())
        })?;
        let region = open_region(&mut f);
        if let Some(t) = &func.result {
            let (flat, in_memory) = abi.flat_params(std::slice::from_ref(t));
            let slots: Vec<u32> = flat.iter().map(|_| f.local(ValType::I64)).collect();
            reported(c, &mut f, &format!("{}: its result: ", func.name), |c, f| {
                if in_memory {
                    let ptr = self.room(f, abi.layout(t));
                    self.store(c, f, t, value, ptr, 0)?;
                    f.emit(I::LocalGet(ptr));
                    f.emit(I::I64ExtendI32U);
                    f.emit(I::LocalSet(slots[0]));
                    return Ok(());
                }
                self.lower_flat(c, f, t, value, &slots)
            })?;
            let slots: Vec<(u32, Core)> = slots.into_iter().zip(flat).collect();
            push_args(&mut f, &slots, None);
        }
        // It copies the result, whose memory is free after.
        f.emit(I::Call(returned));
        f.emit(I::LocalGet(region));
        f.emit(I::Call(rt::func::region_end));
        f.emit(I::Call(rt::func::region_free));
        if streams {
            let next = f.local(ValType::I32);
            reported(c, &mut f, &format!("{}: error: ", func.name), |c, f| {
                f.emit(I::Call(rt::func::go_on_spawned));
                f.emit(I::LocalTee(next));
                f.emit(I::I32Eqz);
                f.open(I::If(BlockType::Empty));
                close(c, f);
                f.close();
                Ok(())
            })?;
            f.emit(I::LocalGet(next));
        } else {
            f.emit(I::I32Const(0));
        }
        let body = f.finish(c)?;
        c.m.define_func(index, body);
        Ok(index)
    }

    /// The parameters of the export `func` that are imported resources lent
    /// to it.
    fn lent(&self, func: &Func) -> Vec<usize> {
        let lent = crate::module::lent_imported(self.desc, func);
        (0..lent.len()).filter(|&i| lent[i]).collect()
    }
}

/// Where `rt.wat`'s `$call` keeps an export's arguments.
const CALL_ARGS: u32 = 7;
/// And whether its result is given.
const CALL_DONE: u32 = 8;

/// Run `code`; if it fails, [`report`] that, after `prefix`.
fn reported(
    c: &mut Compiler,
    f: &mut FnGen,
    prefix: &str,
    code: impl FnOnce(&mut Compiler, &mut FnGen) -> Gen,
) -> Gen {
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
    code(c, f)?;
    f.close();
    f.br(ok);
    f.close();
    report(c, f, prefix);
    f.close();
    Ok(())
}

/// The state of an async call that is done, as its status says (with no
/// handle).
const RETURNED: i32 = 2;

/// Push what an import is called with: the slots of its arguments, and
/// where its result goes, if in memory.
fn push_args(f: &mut FnGen, args: &[(u32, Core)], out: Option<u32>) {
    for (slot, core) in args {
        f.emit(I::LocalGet(*slot));
        from_slot(f, *core);
    }
    if let Some(ptr) = out {
        f.emit(I::LocalGet(ptr));
    }
}

/// Open the region of an export's result: a local for
/// [`return_region`] to end it with.
fn open_region(f: &mut FnGen) -> u32 {
    let before = f.local(ValType::I32);
    f.emit(I::Call(rt::func::region));
    f.emit(I::LocalSet(before));
    before
}

/// End the region of an export's result, for its post-return to free.
fn return_region(f: &mut FnGen, before: u32) {
    f.emit(I::LocalGet(before));
    f.emit(I::Call(rt::func::region_end));
    f.emit(I::GlobalSet(rt::global::returned));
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

/// `try_start`: run the file's top-level code (`main`) the first time
/// it is called: the message it fails with, or null (as on every later
/// call). [`Glue::lifecycle`] calls it as the instance starts, and [`start`]
/// on each export call, in case nothing did.
fn try_start(c: &mut Compiler, main: u32) -> u32 {
    let started = c.m.add_global(
        wasm_encoder::GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &[super::zero(ValType::I32)],
    );
    c.m.name_global(started, "started");
    let message = ValType::Ref(RefType {
        nullable: true,
        heap_type: HeapType::Concrete(rt::ty::bytes),
    });
    let ty = c.m.func_type(vec![], vec![message]);
    let index = c.m.add_func(ty);
    c.m.name_func(index, "start");
    let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, false);
    f.emit(I::GlobalGet(started));
    f.open(I::If(BlockType::Empty));
    f.emit(I::RefNull(HeapType::Concrete(rt::ty::bytes)));
    f.emit(I::Return);
    f.close();
    f.emit(I::I32Const(1));
    f.emit(I::GlobalSet(started));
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
    f.emit(I::RefNull(HeapType::Concrete(rt::ty::bytes)));
    f.emit(I::Return);
    f.close();
    let body = f.finish(c).expect("few locals");
    c.m.define_func(index, body);
    index
}

/// `start`, which each export calls first: run the file's top-level code
/// ([`try_start`]) if nothing did yet. An error prints and traps, as the
/// interpreter's module fails then.
pub(super) fn start(c: &mut Compiler, main: u32) -> (u32, u32) {
    let try_start = try_start(c, main);
    let ty = c.m.func_type(vec![], vec![]);
    let index = c.m.add_func(ty);
    let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, false);
    let message = f.local(ValType::Ref(RefType {
        nullable: true,
        heap_type: HeapType::Concrete(rt::ty::bytes),
    }));
    f.emit(I::Call(try_start));
    f.emit(I::LocalTee(message));
    f.emit(I::RefIsNull);
    f.open(I::If(BlockType::Empty));
    f.emit(I::Return);
    f.close();
    f.emit(I::LocalGet(message));
    f.emit(I::RefAsNonNull);
    report(c, &mut f, "error: ");
    let body = f.finish(c).expect("few locals");
    c.m.define_func(index, body);
    (index, try_start)
}

impl Glue<'_> {
    /// The export of [`crate::module::LIFECYCLE`]'s `start`, which
    /// `try_start` runs: `result<_, string>`, the error being what the
    /// top-level code failed with. And its post-return.
    pub fn lifecycle(&self, c: &mut Compiler, try_start: u32) -> Result<(u32, u32), String> {
        let ty = c.m.plain_func_type(vec![], vec![ValType::I32]);
        let index = c.m.add_func(ty);
        let post_ty = c.m.plain_func_type(vec![ValType::I32], vec![]);
        let post = c.m.add_func(post_ty);
        let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, false);
        let message = f.local(ValType::Ref(RefType {
            nullable: true,
            heap_type: HeapType::Concrete(rt::ty::bytes),
        }));
        let text = f.local(reference(rt::ty::bytes));
        f.emit(I::Call(try_start));
        f.emit(I::LocalSet(message));
        // The result's room: its case, then the error's string.
        let region = open_region(&mut f);
        let out = self.room(&mut f, (12, 4));
        f.emit(I::LocalGet(message));
        f.emit(I::RefIsNull);
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(out));
        f.emit(I::I32Const(0));
        f.emit(I::I32Store8(mem(0, 0)));
        f.emit(I::Else);
        f.emit(I::LocalGet(out));
        f.emit(I::I32Const(1));
        f.emit(I::I32Store8(mem(0, 0)));
        f.emit(I::LocalGet(message));
        f.emit(I::RefAsNonNull);
        f.emit(I::LocalSet(text));
        self.store(c, &mut f, &AbiType::String, text, out, 4)?;
        f.close();
        return_region(&mut f, region);
        f.emit(I::LocalGet(out));
        let body = f.finish(c)?;
        c.m.define_func(index, body);

        // Post-return: what the result took is the caller's no more.
        let mut f = FnGen::new(Rc::new([]), vec![ValType::I32], Ty::Nil, false);
        f.emit(I::Call(rt::func::post_return));
        let body = f.finish(c)?;
        c.m.define_func(post, body);
        Ok((index, post))
    }
}

/// If the file has resources, the function dropping what globals held
/// before they were given new values (`helpers::Owed::Retired`), throwing
/// the first failure: as the interpreter's module does after its
/// top-level code and after each export call. A world's file never ends, so
/// what its globals hold now never drops.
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
    f.emit(I::Call(settle));
    f.emit(I::LocalSet(first));
    f.throw_first(first);
    let body = f.finish(c).expect("few locals");
    c.m.define_func(index, body);
    Some(index)
}

/// Import the function `name` of the core module `module`, of the core
/// signature that the component model gives it.
pub(super) fn import(c: &mut Compiler, module: &str, name: String, params: &[Core], results: &[Core]) -> u32 {
    let ty = c.m.plain_func_type(
        params.iter().map(|c| core_val(*c)).collect(),
        results.iter().map(|c| core_val(*c)).collect(),
    );
    let index = c.m.add_func(ty);
    c.m.import(index, module, name);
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

/// For `item`s that a list's array holds as linear memory does: the
/// functions copying many at once from there and to there.
fn held_alike(item: &AbiType) -> Option<(u32, u32)> {
    use rt::func::*;
    Some(match item {
        AbiType::U8 | AbiType::S8 => (from_mem, start_to_mem),
        AbiType::U16 | AbiType::S16 => (from_mem_16, to_mem_16),
        AbiType::U32 | AbiType::S32 | AbiType::Char => (from_mem_32, to_mem_32),
        AbiType::U64 | AbiType::S64 => (from_mem_int, to_mem_int),
        AbiType::F64 => (from_mem_float, to_mem_float),
        _ => return None,
    })
}
