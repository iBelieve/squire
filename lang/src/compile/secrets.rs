//! Secrets: what compares them and picks one of them, in code whose time is
//! the same whatever they are. So it is sums and masks: no branch, no
//! `select` (an engine may make a branch of one), and no comparison.

use super::func::FnGen;
use super::{Compiler, Lowered, helpers, rt};
use crate::types::{Ty, Width};
use wasm_encoder::{Instruction as I, ValType};

type Gen = Result<(), String>;

/// Emit `code` in order.
fn all(f: &mut FnGen, code: &[I<'static>]) {
    for i in code {
        f.emit(i.clone());
    }
}

/// Which way a value goes: into a secret, or out of one.
#[derive(Clone, Copy)]
pub enum Mark {
    Hide,
    Show,
}

/// `secret(x)` and `x.reveal()`, for the value of type `ty` on the stack. In compiled code a secret is
/// what it is a secret of, so this is nothing, but for a build that marks secrets
/// ([`super::test_module`]). Bytes are then a copy, as those they came from are what they were.
pub fn mark(f: &mut FnGen, c: &mut Compiler, ty: &Ty, mark: Mark) -> Gen {
    let Some(marks) = c.marks else { return Ok(()) };
    let import = I::Call(marks[mark as usize]);
    match ty {
        Ty::Bytes => {
            let name = match mark {
                Mark::Hide => "hide",
                Mark::Show => "show",
            };
            let val = c.val(ty);
            let copy = helpers::helper(c, name, ty, vec![val], Some(val), |_, f| {
                let field = |field_index| I::StructGet {
                    struct_type_index: rt::ty::buf,
                    field_index,
                };
                all(
                    f,
                    &[I::LocalGet(0), I::Call(rt::func::bytes_copy), I::LocalSet(0)],
                );
                helpers::each_index(f, rt::ty::buf, 0, |f, i| {
                    all(f, &[I::LocalGet(0), field(1), I::LocalGet(i)]);
                    all(
                        f,
                        &[
                            I::LocalGet(0),
                            field(1),
                            I::LocalGet(i),
                            I::ArrayGetU(rt::ty::bytes),
                        ],
                    );
                    all(
                        f,
                        &[
                            I::I64ExtendI32U,
                            import,
                            I::I32WrapI64,
                            I::ArraySet(rt::ty::bytes),
                        ],
                    );
                    Ok(())
                })?;
                f.emit(I::LocalGet(0));
                Ok(())
            })?;
            f.emit(I::Call(copy));
        }
        Ty::Bool => all(f, &[I::I64ExtendI32U, import, I::I32WrapI64]),
        _ => f.emit(import),
    }
    Ok(())
}

/// Take the two i64s on the stack off it: the locals they are in.
fn two(f: &mut FnGen) -> (u32, u32) {
    let (a, b) = (f.scratch(ValType::I64, 0), f.scratch(ValType::I64, 1));
    all(f, &[I::LocalSet(b), I::LocalSet(a)]);
    (a, b)
}

/// The top bit of the i64 on the stack, as a Bool.
fn top_bit(f: &mut FnGen) {
    all(f, &[I::I64Const(63), I::I64ShrU, I::I32WrapI64]);
}

/// Whether the two values of type `ty`, an integer or a Bool, on the stack are equal.
pub fn equals(f: &mut FnGen, ty: &Ty) {
    if *ty == Ty::Bool {
        all(f, &[I::I32Xor, I::I32Const(1), I::I32Xor]);
        return;
    }
    let (a, b) = two(f);
    // A number other than 0, or what is left of 0 without it, has the top bit.
    let differ = [I::LocalGet(a), I::LocalGet(b), I::I64Xor];
    all(f, &differ);
    f.emit(I::I64Const(0));
    all(f, &differ);
    all(f, &[I::I64Sub, I::I64Or]);
    top_bit(f);
    all(f, &[I::I32Const(1), I::I32Xor]);
}

/// Whether the first of the two integers of type `width` on the stack is less than the second.
pub fn less_than(f: &mut FnGen, width: Width) {
    let (a, b) = two(f);
    let (a, b) = (I::LocalGet(a), I::LocalGet(b));
    let less = [a.clone(), b.clone(), I::I64Sub];
    match width {
        // `(a ^ b) & (a ^ (a - b)) ^ (a - b)`: the sign, unless that overflowed.
        Width::S64 => {
            all(f, &[a.clone(), b, I::I64Xor, a]);
            all(f, &less);
            all(f, &[I::I64Xor, I::I64And]);
            all(f, &less);
            f.emit(I::I64Xor);
        }
        // `!a & b | (!a | b) & (a - b)`: what the top bit had to borrow.
        Width::U64 => {
            let not_a = [a, I::I64Const(-1), I::I64Xor];
            all(f, &not_a);
            all(f, &[b.clone(), I::I64And]);
            all(f, &not_a);
            all(f, &[b, I::I64Or]);
            all(f, &less);
            all(f, &[I::I64And, I::I64Or]);
        }
        // The others are far too small to overflow.
        _ => all(f, &less),
    }
    top_bit(f);
}

/// `cond.pick(yes: a, no: b)` for two values of type `ty`: a number, a Bool, or a record or tuple of
/// nothing but those.
pub fn pick(f: &mut FnGen, c: &mut Compiler, ty: &Ty) -> Gen {
    let val = c.val(ty);
    let (yes, no, mask) = (f.local(val), f.local(val), f.local(ValType::I64));
    all(f, &[I::LocalSet(no), I::LocalSet(yes)]);
    // All ones, or none.
    let cond = f.scratch(ValType::I64, 0);
    all(f, &[I::I64ExtendI32U, I::LocalSet(cond), I::I64Const(0)]);
    all(f, &[I::LocalGet(cond), I::I64Sub, I::LocalSet(mask)]);
    part(f, c, ty, &[I::LocalGet(yes)], &[I::LocalGet(no)], mask)
}

/// What `mask` picks of `yes` and `no`, which push two values of type `ty`.
fn part(f: &mut FnGen, c: &mut Compiler, ty: &Ty, yes: &[I<'static>], no: &[I<'static>], mask: u32) -> Gen {
    if !matches!(ty, Ty::Named(..) | Ty::Tuple(_)) {
        number(f, ty.open(), yes, no, mask);
        return Ok(());
    }
    let Lowered::Record { ty: st, fields } = c.lower(ty) else {
        return Err(format!("a {ty} is no record"));
    };
    for (i, (_, field)) in fields.iter().enumerate() {
        let get = I::StructGet {
            struct_type_index: st,
            field_index: i as u32,
        };
        let of = |whole: &[I<'static>]| [whole, std::slice::from_ref(&get)].concat();
        part(f, c, field, &of(yes), &of(no), mask)?;
    }
    f.emit(I::StructNew(st));
    Ok(())
}

/// `(yes ^ no) & mask ^ no`, for numbers and Bools.
fn number(f: &mut FnGen, ty: &Ty, yes: &[I<'static>], no: &[I<'static>], mask: u32) {
    all(f, yes);
    all(f, no);
    if ty.width().is_some() {
        all(f, &[I::I64Xor, I::LocalGet(mask), I::I64And]);
        all(f, no);
        f.emit(I::I64Xor);
    } else {
        all(f, &[I::I32Xor, I::LocalGet(mask), I::I32WrapI64, I::I32And]);
        all(f, no);
        f.emit(I::I32Xor);
    }
}
