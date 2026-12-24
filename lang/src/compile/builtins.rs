//! How each built-in compiles: the `compile` of its entry in
//! [`crate::builtins::BUILTINS`], beside how the interpreter
//! runs it, so that a built-in cannot be added to one and not
//! the other.
//!
//! Each takes the call's argument types and result type, with the
//! arguments' values on the stack (the receiver first for `x.f()`), and
//! leaves the result.

use super::func::FnGen;
use super::helpers;
use super::ints;
use super::secrets;
use super::{Compiler, Constant, Lowered, reference, rt};
use crate::ast::BinOp;
use crate::types::{Ty, Width};
use crate::value::Floats;
use wasm_encoder::{BlockType, HeapType, Instruction as I, MemArg, MemArgTarget, ValType};

type Gen = Result<(), String>;

/// A built-in's compiled form: see the module's documentation.
pub type Compile = fn(&mut FnGen, &mut Compiler, &[Ty], &Ty) -> Gen;

/// A call the checker would not have let through.
fn bad(name: &str, tys: &[Ty]) -> String {
    let tys: Vec<String> = tys.iter().map(Ty::to_string).collect();
    format!("{name}({}) does not type-check", tys.join(", "))
}

/// The width of an integer type.
fn width(name: &str, tys: &[Ty], ty: &Ty) -> Result<Width, String> {
    ty.width().ok_or_else(|| bad(name, tys))
}

/// Store the values on the stack (of `tys`) in new locals: the first first.
fn store(f: &mut FnGen, c: &mut Compiler, tys: &[Ty]) -> Vec<u32> {
    let locals: Vec<u32> = tys
        .iter()
        .map(|ty| {
            let val = c.val(ty);
            f.local(val)
        })
        .collect();
    for local in locals.iter().rev() {
        f.emit(I::LocalSet(*local));
    }
    locals
}

/// `print(a, b, ...)` and `str(x)`: each value as it shows, with spaces
/// between. Every argument is evaluated before any shows, so a list an
/// argument changes shows as it is after.
fn show_all(f: &mut FnGen, c: &mut Compiler, tys: &[Ty]) -> Gen {
    let values = store(f, c, tys);
    if tys.is_empty() {
        f.text(c, "");
    }
    for (i, (local, ty)) in values.into_iter().zip(tys).enumerate() {
        if i > 0 {
            f.text(c, " ");
            f.emit(I::Call(rt::func::concat));
        }
        f.emit(I::LocalGet(local));
        f.display(c, ty)?;
        if i > 0 {
            f.emit(I::Call(rt::func::concat));
        }
    }
    Ok(())
}

pub fn look(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], ret: &Ty) -> Gen {
    f.look(c, tys, ret)
}

pub fn yield_now(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], ret: &Ty) -> Gen {
    f.yield_now(c, tys, ret)
}

pub fn at_once(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], ret: &Ty) -> Gen {
    f.at_once(c, tys, ret)
}

pub fn print(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    show_all(f, c, tys)?;
    f.emit(I::Call(rt::func::print));
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn str(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    show_all(f, c, tys)
}

pub fn drop(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    // Nothing that is not a resource has anything to end.
    f.emit(I::Drop);
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn assert(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    let why = f.local(reference(rt::ty::bytes));
    f.emit(I::LocalSet(why));
    f.emit(I::I32Eqz);
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(why));
    f.emit(I::Call(rt::func::fail_assert));
    f.close();
    let _ = c;
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn hash(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    let value = store(f, c, tys)[0];
    f.emit(I::I64Const(0));
    f.emit(I::LocalGet(value));
    f.hash(c, &tys[0])
}

pub fn key_order(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    f.compare(c, &tys[0], Floats::Placed)?;
    f.emit(I::I64ExtendI32S);
    Ok(())
}

pub fn graft(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::graft));
    f.emit(I::I32Const(0));
    Ok(())
}

/// `todo()` or `todo(note)`: fail, as code not written yet. Nothing
/// after it runs, so the stack holds whatever its type is.
/// `embed_bytes` and `embed_text` run only in a const, whose value the
/// build worked out: no code calls them.
pub fn embedded(_: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    Err("embed_bytes and embed_text run only as the program is built, in a const".into())
}

pub fn todo(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    if tys.is_empty() {
        f.emit(I::RefNull(HeapType::Concrete(rt::ty::bytes)));
    }
    f.emit(I::Call(rt::func::fail_todo));
    Ok(())
}

/// The start and end of the range on the stack.
fn range_ends(f: &mut FnGen) {
    let r = f.local(reference(rt::ty::range));
    f.emit(I::LocalTee(r));
    f.emit(I::StructGet {
        struct_type_index: rt::ty::range,
        field_index: 0,
    });
    f.emit(I::LocalGet(r));
    f.emit(I::StructGet {
        struct_type_index: rt::ty::range,
        field_index: 1,
    });
}

/// The length field of a list or Bytes struct, as an Int.
fn len_field(f: &mut FnGen, st: u32) {
    f.emit(I::StructGet {
        struct_type_index: st,
        field_index: 0,
    });
    f.emit(I::I64ExtendI32U);
}

pub fn len(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        ty @ Ty::List(_) => {
            let Lowered::List { list, .. } = c.lower(ty) else {
                unreachable!("a list lowers to a list")
            };
            len_field(f, list);
        }
        Ty::Bytes => len_field(f, rt::ty::buf),
        Ty::Range => {
            range_ends(f);
            f.emit(I::Call(rt::func::range_len));
        }
        _ => return Err(bad("len", tys)),
    }
    Ok(())
}

pub fn byte_len(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::ArrayLen);
    f.emit(I::I64ExtendI32U);
    Ok(())
}

pub fn char_len(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::char_len));
    Ok(())
}

pub fn byte_at(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    let s = f.scratch(reference(rt::ty::bytes), 0);
    let i = f.scratch(ValType::I64, 0);
    f.emit(I::LocalSet(i));
    f.emit(I::LocalSet(s));
    // Unsigned, so a negative place is past the end.
    f.emit(I::LocalGet(i));
    f.emit(I::LocalGet(s));
    f.emit(I::ArrayLen);
    f.emit(I::I64ExtendI32U);
    f.emit(I::I64GeU);
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(s));
    f.emit(I::LocalGet(i));
    f.emit(I::Call(rt::func::fail_byte_at));
    f.close();
    f.emit(I::LocalGet(s));
    f.emit(I::LocalGet(i));
    f.emit(I::I32WrapI64);
    f.emit(I::ArrayGetU(rt::ty::bytes));
    f.emit(I::I64ExtendI32U);
    Ok(())
}

pub fn char_at(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::str_char_at));
    Ok(())
}

pub fn char_at_byte(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::str_char_at_byte));
    Ok(())
}

pub fn byte_slice(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::str_byte_slice));
    Ok(())
}

pub fn substring(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::str_substring));
    Ok(())
}

pub fn push(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        list @ Ty::List(_) => {
            let push = helpers::list_push(c, list);
            f.emit(I::Call(push));
        }
        Ty::Bytes => f.emit(I::Call(rt::func::bytes_push)),
        _ => return Err(bad("push", tys)),
    }
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn insert(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    let insert = helpers::list_insert(c, &tys[0]);
    f.emit(I::Call(insert));
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn push_str(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::bytes_push_str));
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn push_bytes(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::bytes_push_bytes));
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn set_bytes(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.text(c, "set_bytes");
    f.emit(I::Call(rt::func::bytes_set_bytes));
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn pop(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        list @ Ty::List(_) => {
            let pop = helpers::list_pop(c, list);
            f.emit(I::Call(pop));
        }
        Ty::Bytes => f.emit(I::Call(rt::func::bytes_pop)),
        _ => return Err(bad("pop", tys)),
    }
    Ok(())
}

pub fn pop_first(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        list @ Ty::List(_) => {
            let pop_first = helpers::list_pop_first(c, list);
            f.emit(I::Call(pop_first));
        }
        Ty::Bytes => f.emit(I::Call(rt::func::bytes_pop_first)),
        _ => return Err(bad("pop_first", tys)),
    }
    Ok(())
}

pub fn list(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        Ty::Range => {
            range_ends(f);
            f.emit(I::Call(rt::func::range_list));
        }
        Ty::Str => f.emit(I::Call(rt::func::chars)),
        Ty::Bytes => f.emit(I::Call(rt::func::bytes_list)),
        list @ Ty::List(_) => {
            // A slice of all of it.
            let Lowered::List { list: st, .. } = c.lower(list) else {
                unreachable!("a list lowers to a list")
            };
            let l = f.local(c.val(list));
            f.emit(I::LocalTee(l));
            f.emit(I::I64Const(0));
            f.emit(I::LocalGet(l));
            len_field(f, st);
            let slice = helpers::list_slice(c, list);
            f.emit(I::Call(slice));
        }
        _ => return Err(bad("list", tys)),
    }
    Ok(())
}

pub fn int(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        Ty::Float => f.emit(I::Call(rt::func::float_to_int)),
        Ty::Str => f.emit(I::Call(rt::func::parse_int)),
        _ => to_width(f, c, tys, Width::S64, "int")?,
    }
    Ok(())
}

pub fn float(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        Ty::Float => {}
        Ty::Str => f.emit(I::Call(rt::func::parse_float)),
        ty => ints::to_float(f, width("float", tys, ty)?),
    }
    Ok(())
}

pub fn join(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::join));
    Ok(())
}

pub fn split(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::split));
    Ok(())
}

pub fn abs(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        Ty::Float => f.emit(I::F64Abs),
        ty => ints::abs(c, f, width("abs", tys, ty)?)?,
    }
    Ok(())
}

pub fn secret(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    secrets::mark(f, c, &tys[0], secrets::Mark::Hide)
}

pub fn reveal(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    secrets::mark(f, c, &tys[0], secrets::Mark::Show)
}

pub fn pick(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    secrets::pick(f, c, &tys[1])
}

pub fn low_u8(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    ints::normalize(f, Width::U8);
    Ok(())
}

pub fn low_u16(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    ints::normalize(f, Width::U16);
    Ok(())
}

pub fn low_u32(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    ints::normalize(f, Width::U32);
    Ok(())
}

/// `min(a, b)` (`smaller`) or `max(a, b)`: `a <= b` picks a for min and b
/// for max.
fn one_of_two(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], smaller: bool) -> Gen {
    let ty = &tys[0];
    let val = c.val(ty);
    let b = f.local(val);
    let a = f.local(val);
    f.emit(I::LocalSet(b));
    f.emit(I::LocalSet(a));
    let (first, second) = if smaller { (a, b) } else { (b, a) };
    f.emit(I::LocalGet(first));
    f.emit(I::LocalGet(second));
    f.emit(I::LocalGet(a));
    f.emit(I::LocalGet(b));
    f.binary_op(c, BinOp::Le, ty, ty)?;
    f.emit(I::TypedSelect(val));
    // It has the name it was given by too.
    if let Some(second) = helpers::second_name(c, ty)? {
        f.emit(I::Call(second));
    }
    Ok(())
}

pub fn min(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    one_of_two(f, c, tys, true)
}

pub fn max(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    one_of_two(f, c, tys, false)
}

pub fn sqrt(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::F64Sqrt);
    Ok(())
}

pub fn sort(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    let Ty::List(_) = &tys[0] else {
        return Err(bad("sort", tys));
    };
    let sort = helpers::sort(c, &tys[0])?;
    f.emit(I::Call(sort));
    Ok(())
}

pub fn slice(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        Ty::Bytes => f.emit(I::Call(rt::func::bytes_slice)),
        list @ Ty::List(_) => {
            let slice = helpers::list_slice(c, list);
            f.emit(I::Call(slice));
        }
        _ => return Err(bad("slice", tys)),
    }
    Ok(())
}

/// A conversion to `to`, as the built-in `who`.
fn to_width(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], to: Width, who: &'static str) -> Gen {
    let from = match &tys[0] {
        // A code point fits a U32.
        Ty::Char => {
            f.emit(I::I64ExtendI32U);
            Width::U32
        }
        ty => width(who, tys, ty)?,
    };
    ints::convert(c, f, from, to, who)
}

pub fn u8(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::U8, "u8")
}

pub fn u16(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::U16, "u16")
}

pub fn u32(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::U32, "u32")
}

pub fn u64(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::U64, "u64")
}

pub fn s8(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::S8, "s8")
}

pub fn s16(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::S16, "s16")
}

pub fn s32(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::S32, "s32")
}

pub fn char(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    to_width(f, c, tys, Width::S64, "char")?;
    f.emit(I::Call(rt::func::to_char));
    Ok(())
}

/// `x.signed()` and `x.unsigned()`: the same bits, as the result's type.
pub fn reinterpret(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], result: &Ty) -> Gen {
    ints::reinterpret(f, width("signed", tys, result)?);
    Ok(())
}

fn wrapping(f: &mut FnGen, tys: &[Ty], op: BinOp) -> Gen {
    ints::wrapping(f, op, width("wrapping", tys, &tys[0])?);
    Ok(())
}

pub fn wrapping_add(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    wrapping(f, tys, BinOp::Add)
}

pub fn wrapping_sub(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    wrapping(f, tys, BinOp::Sub)
}

pub fn wrapping_mul(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    wrapping(f, tys, BinOp::Mul)
}

pub fn hex(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match &tys[0] {
        Ty::Bytes => f.emit(I::Call(rt::func::bytes_hex)),
        ty => ints::hex(f, width("hex", tys, ty)?),
    }
    Ok(())
}

pub fn bytes(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(match &tys[0] {
        Ty::Int => rt::func::bytes_zeros,
        Ty::Str => rt::func::bytes_of_str,
        Ty::Bytes => rt::func::bytes_copy,
        Ty::List(_) => rt::func::bytes_of_list,
        _ => return Err(bad("bytes", tys)),
    }));
    Ok(())
}

pub fn utf8(f: &mut FnGen, c: &mut Compiler, _: &[Ty], result: &Ty) -> Gen {
    let Lowered::Enum { base, cases } = c.lower(result) else {
        return Err("utf8 gives an Option".into());
    };
    // None, then Some.
    let [(_, None), (_, Some(some))] = &cases[..] else {
        return Err("utf8 gives an Option".into());
    };
    let s = f.local(reference(rt::ty::bytes));
    f.emit(I::Call(rt::func::bytes_utf8));
    f.emit(I::LocalTee(s));
    f.emit(I::RefIsNull);
    f.open(I::If(BlockType::Result(reference(base))));
    let none = c.constant_case(base, base, 0, Constant::Nothing);
    f.emit(I::GlobalGet(none));
    f.emit(I::Else);
    f.emit(I::I32Const(1));
    f.emit(I::LocalGet(s));
    f.emit(I::StructNew(some.ty));
    f.close();
    Ok(())
}

/// Take the place in Bytes on the stack, and check that `size` bytes are
/// there: if not, fail as the built-in `who`. Then push the array and the
/// index they start at. If the access `changes` the Bytes, that is an array
/// of their own.
fn place(f: &mut FnGen, c: &mut Compiler, size: u32, who: &str, changes: bool) {
    let (b, at) = (f.scratch(reference(rt::ty::buf), 0), f.scratch(ValType::I64, 0));
    f.emit(I::LocalSet(at));
    f.emit(I::LocalSet(b));
    let len = [
        I::LocalGet(b),
        I::StructGet {
            struct_type_index: rt::ty::buf,
            field_index: 0,
        },
    ];
    check_place(f, c, &len, at, size, who);
    if changes {
        helpers::bytes_changeable(f, b);
    }
    f.emit(I::LocalGet(b));
    f.emit(I::StructGet {
        struct_type_index: rt::ty::buf,
        field_index: 1,
    });
    f.emit(I::LocalGet(at));
    f.emit(I::I32WrapI64);
}

/// Check that `size` bytes are at the place in local `at`, where there are
/// as many as `len` pushes: if not, fail as the built-in `who`.
fn check_place(f: &mut FnGen, c: &mut Compiler, len: &[I<'static>], at: u32, size: u32, who: &str) {
    // Before the start, or with too little after it.
    f.emit(I::LocalGet(at));
    f.emit(I::I64Const(0));
    f.emit(I::I64LtS);
    for code in len {
        f.emit(code.clone());
    }
    f.emit(I::I64ExtendI32U);
    f.emit(I::LocalGet(at));
    f.emit(I::I64Sub);
    f.emit(I::I64Const(i64::from(size)));
    f.emit(I::I64LtS);
    f.emit(I::I32Or);
    f.open(I::If(BlockType::Empty));
    for code in len {
        f.emit(code.clone());
    }
    f.emit(I::LocalGet(at));
    f.emit(I::I32Const(size as i32));
    f.text(c, who);
    f.emit(I::Call(rt::func::fail_place));
    f.close();
}

/// An access of several of a byte array's bytes at once.
fn many() -> MemArg {
    MemArg {
        offset: 0,
        align: 0,
        ordering: None,
        target: MemArgTarget::Array(rt::ty::bytes),
    }
}

/// Turn the order of the bytes of the i32 in local `x` (its low 2, for
/// `size` 2) around, and push it.
fn swap_32(f: &mut FnGen, x: u32, size: u32) {
    if size == 2 {
        f.emit(I::LocalGet(x));
        f.emit(I::I32Const(8));
        f.emit(I::I32Shl);
        f.emit(I::I32Const(0xff00));
        f.emit(I::I32And);
        f.emit(I::LocalGet(x));
        f.emit(I::I32Const(8));
        f.emit(I::I32ShrU);
        f.emit(I::I32Const(0xff));
        f.emit(I::I32And);
        f.emit(I::I32Or);
        return;
    }
    // Every other byte moves up by one, and the rest down.
    f.emit(I::LocalGet(x));
    f.emit(I::I32Const(8));
    f.emit(I::I32Rotl);
    f.emit(I::I32Const(0x00ff_00ff));
    f.emit(I::I32And);
    f.emit(I::LocalGet(x));
    f.emit(I::I32Const(8));
    f.emit(I::I32Rotr);
    f.emit(I::I32Const(0xff00_ff00_u32 as i32));
    f.emit(I::I32And);
    f.emit(I::I32Or);
}

/// [`swap_32`] for the 8 bytes of the i64 in local `x`, which it changes.
fn swap_64(f: &mut FnGen, x: u32) {
    // Pairs of bytes in each half, then the bytes of each pair.
    for (by, mask) in [(16, 0x0000_ffff_0000_ffff_u64), (8, 0x00ff_00ff_00ff_00ff)] {
        f.emit(I::LocalGet(x));
        f.emit(I::I64Const(by));
        f.emit(I::I64ShrU);
        f.emit(I::I64Const(mask as i64));
        f.emit(I::I64And);
        f.emit(I::LocalGet(x));
        f.emit(I::I64Const(mask as i64));
        f.emit(I::I64And);
        f.emit(I::I64Const(by));
        f.emit(I::I64Shl);
        f.emit(I::I64Or);
        f.emit(I::LocalSet(x));
    }
    f.emit(I::LocalGet(x));
    f.emit(I::I64Const(32));
    f.emit(I::I64Rotl);
}

/// A read of a `width` (`U16`, `U32` or `U64`) at a place in Bytes, as the
/// built-in `who`.
fn read(f: &mut FnGen, c: &mut Compiler, width: Width, big: bool, who: &str) -> Gen {
    let size = width.bits() / 8;
    place(f, c, size, who, false);
    match size {
        8 => {
            f.emit(I::I64Load(many()));
            if big {
                let x = f.scratch(ValType::I64, 0);
                f.emit(I::LocalSet(x));
                swap_64(f, x);
            }
        }
        _ => {
            f.emit(if size == 2 {
                I::I32Load16U(many())
            } else {
                I::I32Load(many())
            });
            if big {
                let x = f.scratch(ValType::I32, 0);
                f.emit(I::LocalSet(x));
                swap_32(f, x, size);
            }
            f.emit(I::I64ExtendI32U);
        }
    }
    Ok(())
}

pub fn u16_be(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    read(f, c, Width::U16, true, "u16_be")
}

pub fn u16_le(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    read(f, c, Width::U16, false, "u16_le")
}

pub fn u32_be(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    read(f, c, Width::U32, true, "u32_be")
}

pub fn u32_le(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    read(f, c, Width::U32, false, "u32_le")
}

pub fn u64_be(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    read(f, c, Width::U64, true, "u64_be")
}

pub fn u64_le(f: &mut FnGen, c: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    read(f, c, Width::U64, false, "u64_le")
}

/// A write of an integer into Bytes, in as many bytes as its type has.
fn write(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], big: bool, who: &str) -> Gen {
    let size = width(who, tys, &tys[2])?.bits() / 8;
    let x = f.scratch(ValType::I64, 1);
    f.emit(I::LocalSet(x));
    place(f, c, size, who, true);
    if size == 8 {
        if big {
            swap_64(f, x);
        } else {
            f.emit(I::LocalGet(x));
        }
        f.emit(I::I64Store(many()));
    } else {
        f.emit(I::LocalGet(x));
        f.emit(I::I32WrapI64);
        if big && size > 1 {
            let x = f.scratch(ValType::I32, 0);
            f.emit(I::LocalSet(x));
            swap_32(f, x, size);
        }
        f.emit(match size {
            1 => I::ArraySet(rt::ty::bytes),
            2 => I::I32Store16(many()),
            _ => I::I32Store(many()),
        });
    }
    f.emit(I::I32Const(0));
    Ok(())
}

pub fn set_be(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    write(f, c, tys, true, "set_be")
}

pub fn set_le(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    write(f, c, tys, false, "set_le")
}

pub fn u8x16_at(f: &mut FnGen, c: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    match tys[0] {
        Ty::Bytes => place(f, c, 16, "u8x16_at", false),
        Ty::Str => {
            let (s, at) = (f.scratch(reference(rt::ty::bytes), 0), f.scratch(ValType::I64, 0));
            f.emit(I::LocalSet(at));
            f.emit(I::LocalSet(s));
            check_place(f, c, &[I::LocalGet(s), I::ArrayLen], at, 16, "u8x16_at");
            f.emit(I::LocalGet(s));
            f.emit(I::LocalGet(at));
            f.emit(I::I32WrapI64);
        }
        _ => return Err(bad("u8x16_at", tys)),
    }
    f.emit(I::V128Load(many()));
    Ok(())
}

/// `compare` each of the 16 bytes under the U8 on the stack with that.
fn mask(f: &mut FnGen, compare: I<'static>) -> Gen {
    f.emit(I::I32WrapI64);
    f.emit(I::I8x16Splat);
    f.emit(compare);
    Ok(())
}

pub fn equals(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    if tys[0] != Ty::U8x16 {
        secrets::equals(f, &tys[0]);
        return Ok(());
    }
    mask(f, I::I8x16Eq)
}

pub fn less_than(f: &mut FnGen, _: &mut Compiler, tys: &[Ty], _: &Ty) -> Gen {
    if tys[0] != Ty::U8x16 {
        secrets::less_than(f, width("less_than", tys, &tys[0])?);
        return Ok(());
    }
    mask(f, I::I8x16LtU)
}

pub fn any_set(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::V128AnyTrue);
    Ok(())
}

pub fn before_first(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::I8x16Bitmask);
    // The end counts as one that it holds for.
    f.emit(I::I32Const(1 << 16));
    f.emit(I::I32Or);
    f.emit(I::I32Ctz);
    f.emit(I::I64ExtendI32U);
    Ok(())
}
