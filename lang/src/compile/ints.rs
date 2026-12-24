//! Integers: Int and the sized ones (U8 to S32, U64), as i64s.
//!
//! An integer is an i64 holding its value: a U8 200 is 200, an S8 -56 is
//! -56. A U64 holds its bits, so one past the largest Int is negative as
//! an i64, and U64s compare and divide unsigned. Arithmetic on a narrow
//! type is exact in 64 bits, so it overflows when the result does not
//! hold its own value cut to size ([`normalize`]). What fails fails with
//! the interpreter's message (`Interp::integers`).

use super::func::FnGen;
use super::helpers::helper;
use super::{Compiler, rt};
use crate::ast::BinOp;
use crate::types::{Ty, Width};
use wasm_encoder::{BlockType, Instruction as I, ValType};

type Gen = Result<(), String>;

/// The i64 an integer `n` of type `width` is held as.
pub fn repr(n: i128) -> i64 {
    n as i64
}

/// Cut the i64 on the stack to `width`'s bits, as its value: masked for
/// an unsigned type, sign-extended for a signed one.
pub fn normalize(f: &mut FnGen, width: Width) {
    match width {
        Width::U8 | Width::U16 | Width::U32 => {
            f.emit(I::I64Const(width.mask() as i64));
            f.emit(I::I64And);
        }
        Width::S8 => f.emit(I::I64Extend8S),
        Width::S16 => f.emit(I::I64Extend16S),
        Width::S32 => f.emit(I::I64Extend32S),
        Width::U64 | Width::S64 => {}
    }
}

/// The i32 on the stack, the bits of a 32-bit integer, as its value.
fn extend(f: &mut FnGen, width: Width) {
    f.emit(if width.signed() {
        I::I64ExtendI32S
    } else {
        I::I64ExtendI32U
    });
}

/// `a op b` (`&`, `|` or `^`) for two integers of the 32-bit type `width`,
/// on the stack as i32s: leaves the i64. Calculations on 32 bits stay in
/// i32s from one operator to the next (see [`FnGen::wrap`]). That is what
/// lets Cranelift make a rotation, say, of two shifts and an `|`.
pub fn bits_32(f: &mut FnGen, op: BinOp, width: Width) {
    f.emit(match op {
        BinOp::BitAnd => I::I32And,
        BinOp::BitOr => I::I32Or,
        _ => I::I32Xor,
    });
    extend(f, width);
}

/// The runtime function showing an integer of `width` as text.
pub fn to_str(width: Width) -> u32 {
    match width {
        Width::U64 => rt::func::u64_to_str,
        _ => rt::func::int_to_str,
    }
}

/// Fail with `message`, then the text of the i64 in local `value` (shown
/// as `width`), then `rest`.
fn fail_with(c: &mut Compiler, f: &mut FnGen, message: &str, value: u32, width: Width, rest: &str) {
    f.text(c, message);
    f.emit(I::LocalGet(value));
    f.emit(I::Call(to_str(width)));
    f.emit(I::Call(rt::func::concat));
    if !rest.is_empty() {
        f.text(c, rest);
        f.emit(I::Call(rt::func::concat));
    }
    f.emit(I::Call(rt::func::fail));
}

/// Fail with `message` if the i32 on the stack is true.
fn fail_if(c: &mut Compiler, f: &mut FnGen, message: &str) {
    f.open(I::If(BlockType::Empty));
    f.text(c, message);
    f.emit(I::Call(rt::func::fail));
    f.close();
}

/// `a op b` for two integers of type `width` (for a shift, `b` is of type
/// `by`): leaves the result (an i64, or an i32 Bool for a comparison). A shift
/// that is not `checked` is sure to be by fewer bits than there are.
pub fn binary(c: &mut Compiler, f: &mut FnGen, op: BinOp, width: Width, by: Width, checked: bool) -> Gen {
    use BinOp::*;
    let unsigned64 = width == Width::U64;
    match op {
        Eq => f.emit(I::I64Eq),
        Ne => f.emit(I::I64Ne),
        Lt => f.emit(if unsigned64 { I::I64LtU } else { I::I64LtS }),
        Le => f.emit(if unsigned64 { I::I64LeU } else { I::I64LeS }),
        Gt => f.emit(if unsigned64 { I::I64GtU } else { I::I64GtS }),
        Ge => f.emit(if unsigned64 { I::I64GeU } else { I::I64GeS }),
        BitAnd => f.emit(I::I64And),
        BitOr => f.emit(I::I64Or),
        BitXor => f.emit(I::I64Xor),
        Add | Sub | Mul | Div | Rem => {
            let func = arithmetic(c, op, width)?;
            f.emit(I::Call(func));
        }
        Shl | Shr => {
            // By a number known to be in range, there is nothing to check.
            if let Some(k) = f.take_constant() {
                if width.bits() == 32 && (0..32).contains(&k) {
                    f.wrap();
                    f.emit(I::I32Const(k as i32));
                    f.emit(match op {
                        Shl => I::I32Shl,
                        _ if width.signed() => I::I32ShrS,
                        _ => I::I32ShrU,
                    });
                    extend(f, width);
                    return Ok(());
                }
                f.emit(I::I64Const(k));
                if (0..i64::from(width.bits())).contains(&k) {
                    shift_bits(f, op, width);
                    return Ok(());
                }
            }
            if !checked {
                shift_bits(f, op, width);
                return Ok(());
            }
            let func = shift(c, op, width, by)?;
            f.emit(I::Call(func));
        }
        Same | NotSame => return Err(format!("{op} is for objects, not integers")),
    }
    Ok(())
}

/// Emit `a op b`, of `+ - * / %`, where the prover found that it cannot
/// fail.
pub fn unchecked(f: &mut FnGen, op: BinOp, width: Width) {
    // Of two numbers, as code put in place of a call can have, it is one: a
    // shift by a number is far shorter.
    if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul)
        && let Some(b) = f.take_constant()
    {
        if let Some(a) = f.take_constant() {
            f.emit(I::I64Const(match op {
                BinOp::Add => a.wrapping_add(b),
                BinOp::Sub => a.wrapping_sub(b),
                _ => a.wrapping_mul(b),
            }));
            return;
        }
        f.emit(I::I64Const(b));
    }
    let unsigned64 = width == Width::U64;
    f.emit(match op {
        BinOp::Add => I::I64Add,
        BinOp::Sub => I::I64Sub,
        BinOp::Mul => I::I64Mul,
        BinOp::Div if unsigned64 => I::I64DivU,
        BinOp::Div => I::I64DivS,
        BinOp::Rem if unsigned64 => I::I64RemU,
        _ => I::I64RemS,
    });
}

/// Emit checked `a op b` on two Ints right here, rather than as a call,
/// where that is short: `+` and `-` always, and `*`, `/` and `%` when
/// the right operand is `known`. Returns whether it did; if not, nothing
/// was emitted. It fails just as the runtime's functions do.
pub fn inline_int(f: &mut FnGen, op: BinOp, known: Option<i64>) -> bool {
    let fail = |f: &mut FnGen, which: i32| {
        f.open(I::If(BlockType::Empty));
        f.emit(I::I32Const(which));
        f.emit(I::Call(rt::func::fail_overflow));
        f.close();
    };
    match (op, known) {
        (BinOp::Add | BinOp::Sub, _) if let Some(k) = f.take_constant() => {
            if k == 0 {
                return true;
            }
            // Two numbers, as code put in place of a call can have: one.
            if let Some(a) = f.take_constant() {
                let sum = match op {
                    BinOp::Add => a.checked_add(k),
                    _ => a.checked_sub(k),
                };
                f.emit(I::I64Const(sum.unwrap_or(a)));
                if sum.is_some() {
                    return true;
                }
            }
            let (a, out) = (f.scratch(ValType::I64, 0), f.scratch(ValType::I64, 1));
            f.emit(I::LocalTee(a));
            f.emit(I::I64Const(k));
            f.emit(if op == BinOp::Add { I::I64Add } else { I::I64Sub });
            f.emit(I::LocalTee(out));
            f.emit(I::LocalGet(a));
            // It overflowed if it went the other way.
            let up = (op == BinOp::Add) == (k > 0);
            f.emit(if up { I::I64LtS } else { I::I64GtS });
            fail(f, if op == BinOp::Add { 0 } else { 1 });
            f.emit(I::LocalGet(out));
            true
        }
        (BinOp::Add | BinOp::Sub, _) => {
            // Both operands are on the stack already.
            let (a, b, out) = (
                f.scratch(ValType::I64, 0),
                f.scratch(ValType::I64, 1),
                f.scratch(ValType::I64, 2),
            );
            f.emit(I::LocalSet(b));
            f.emit(I::LocalTee(a));
            f.emit(I::LocalGet(b));
            f.emit(if op == BinOp::Add { I::I64Add } else { I::I64Sub });
            f.emit(I::LocalSet(out));
            // Overflow: for a + b, both operands' signs differ from the
            // sum's; for a - b, the operands' signs differ and the
            // result's is b's.
            f.emit(I::LocalGet(a));
            f.emit(I::LocalGet(out));
            f.emit(I::I64Xor);
            f.emit(I::LocalGet(if op == BinOp::Add { b } else { a }));
            f.emit(I::LocalGet(if op == BinOp::Add { out } else { b }));
            f.emit(I::I64Xor);
            f.emit(I::I64And);
            f.emit(I::I64Const(0));
            f.emit(I::I64LtS);
            fail(f, if op == BinOp::Add { 0 } else { 1 });
            f.emit(I::LocalGet(out));
            true
        }
        // a * k fits exactly when a is within lo..=hi.
        (BinOp::Mul, Some(k)) if !matches!(k, -1..=1) => {
            let (lo, hi) = if k > 0 {
                (i64::MIN / k, i64::MAX / k)
            } else {
                (i64::MAX / k, i64::MIN / k)
            };
            let a = f.scratch(ValType::I64, 0);
            f.emit(I::Drop);
            f.emit(I::LocalTee(a));
            f.emit(I::I64Const(lo));
            f.emit(I::I64Sub);
            f.emit(I::I64Const(hi.wrapping_sub(lo)));
            f.emit(I::I64GtU);
            fail(f, 2);
            f.emit(I::LocalGet(a));
            f.emit(I::I64Const(k));
            f.emit(I::I64Mul);
            true
        }
        // Not by zero, and (for /) not MIN / -1: no check left.
        (BinOp::Rem, Some(k)) if k != 0 => {
            f.emit(I::I64RemS);
            true
        }
        (BinOp::Div, Some(k)) if k != 0 && k != -1 => {
            f.emit(I::I64DivS);
            true
        }
        _ => false,
    }
}

/// The function doing checked `a op b` (`+ - * / %`) on `width`.
fn arithmetic(c: &mut Compiler, op: BinOp, width: Width) -> Result<u32, String> {
    if width == Width::S64 {
        return Ok(match op {
            BinOp::Add => rt::func::add,
            BinOp::Sub => rt::func::sub,
            BinOp::Mul => rt::func::mul,
            BinOp::Div => rt::func::div,
            _ => rt::func::rem,
        });
    }
    let kind: &'static str = match op {
        BinOp::Add => "int+",
        BinOp::Sub => "int-",
        BinOp::Mul => "int*",
        BinOp::Div => "int/",
        _ => "int%",
    };
    helper(
        c,
        kind,
        &width.ty(),
        vec![ValType::I64, ValType::I64],
        Some(ValType::I64),
        |c, f| {
            let r = f.local(ValType::I64);
            sized(c, f, op, width, [0, 1, r], None);
            Ok(())
        },
    )
}

/// Fail with "U8 overflow in +" (for `op` on `width`) if the i32 on the
/// stack is true: through a function of its own, so the code here stays
/// short.
fn overflowed(c: &mut Compiler, f: &mut FnGen, op: BinOp, width: Width) {
    let kind: &'static str = match op {
        BinOp::Add => "overflow+",
        BinOp::Sub => "overflow-",
        BinOp::Mul => "overflow*",
        _ => "overflow/",
    };
    let message = format!("{} overflow in {op}", width.name());
    let fail = helper(c, kind, &width.ty(), vec![], None, |c, g| {
        g.text(c, &message);
        g.emit(I::Call(rt::func::fail));
        Ok(())
    })
    .expect("it makes no other helper");
    f.open(I::If(BlockType::Empty));
    f.emit(I::Call(fail));
    f.emit(I::Unreachable);
    f.close();
}

/// Emit checked `a op b` (`+ - * / %`) on two sized integers right here:
/// as [`arithmetic`]'s function does, but where the right operand is
/// `known`, only the checks that can fail (and a power of two divides
/// an unsigned one with a mask or a shift).
pub fn inline_sized(c: &mut Compiler, f: &mut FnGen, op: BinOp, width: Width, known: Option<i64>) {
    // Both operands are on the stack already.
    let [a, b, r] = [0, 1, 2].map(|n| f.scratch(ValType::I64, n));
    f.emit(I::LocalSet(b));
    f.emit(I::LocalSet(a));
    sized(c, f, op, width, [a, b, r], known);
}

/// Checked `a op b` on `width` (not Int), with `a`, `b` and the result
/// in the locals `l`: leaves the result.
fn sized(c: &mut Compiler, f: &mut FnGen, op: BinOp, width: Width, l: [u32; 3], known: Option<i64>) {
    let [a, b, r] = l;
    let dividing = matches!(op, BinOp::Div | BinOp::Rem);
    // By a power of two, an unsigned value divides as bits.
    if dividing
        && !width.signed()
        && let Some(k) = known
        && (k as u64).is_power_of_two()
    {
        f.emit(I::LocalGet(a));
        match op {
            BinOp::Rem => {
                f.emit(I::I64Const((k as u64 - 1) as i64));
                f.emit(I::I64And);
            }
            _ => {
                f.emit(I::I64Const(i64::from((k as u64).trailing_zeros())));
                f.emit(I::I64ShrU);
            }
        }
        return;
    }
    if dividing && known.is_none_or(|k| k == 0) {
        f.emit(I::LocalGet(b));
        f.emit(I::I64Eqz);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Call(rt::func::fail_div0));
        f.close();
    }
    f.emit(I::LocalGet(a));
    f.emit(I::LocalGet(b));
    if width == Width::U64 {
        match op {
            BinOp::Add => {
                // Overflow: the sum is smaller than a.
                f.emit(I::I64Add);
                f.emit(I::LocalTee(r));
                f.emit(I::LocalGet(a));
                f.emit(I::I64LtU);
                overflowed(c, f, op, width);
            }
            BinOp::Sub => {
                f.emit(I::I64LtU);
                overflowed(c, f, op, width);
                f.emit(I::LocalGet(a));
                f.emit(I::LocalGet(b));
                f.emit(I::I64Sub);
                f.emit(I::LocalSet(r));
            }
            BinOp::Mul => {
                // Overflow: a is not 0 and the product over a is not b.
                f.emit(I::I64Mul);
                f.emit(I::LocalSet(r));
                f.emit(I::LocalGet(a));
                f.emit(I::I64Eqz);
                f.emit(I::I32Eqz);
                f.open(I::If(BlockType::Empty));
                f.emit(I::LocalGet(r));
                f.emit(I::LocalGet(a));
                f.emit(I::I64DivU);
                f.emit(I::LocalGet(b));
                f.emit(I::I64Ne);
                overflowed(c, f, op, width);
                f.close();
            }
            BinOp::Div => {
                f.emit(I::I64DivU);
                f.emit(I::LocalSet(r));
            }
            _ => {
                f.emit(I::I64RemU);
                f.emit(I::LocalSet(r));
            }
        }
    } else {
        // Exact in 64 bits (a U32 product as unsigned bits), so it
        // overflowed if it is not its own value cut to size. A remainder
        // never does, nor a quotient unless it is a signed one by -1.
        f.emit(match op {
            BinOp::Add => I::I64Add,
            BinOp::Sub => I::I64Sub,
            BinOp::Mul => I::I64Mul,
            BinOp::Div => I::I64DivS,
            _ => I::I64RemS,
        });
        f.emit(I::LocalSet(r));
        let fits = match op {
            BinOp::Rem => true,
            BinOp::Div => !width.signed() || known.is_some_and(|k| k != -1),
            _ => false,
        };
        if !fits {
            f.emit(I::LocalGet(r));
            f.emit(I::LocalGet(r));
            normalize(f, width);
            f.emit(I::I64Ne);
            overflowed(c, f, op, width);
        }
    }
    f.emit(I::LocalGet(r));
}

/// The function doing `a << b` or `a >> b` on `width`, by an integer of
/// type `by`: a shift by as many bits as it has or more fails.
fn shift(c: &mut Compiler, op: BinOp, width: Width, by: Width) -> Result<u32, String> {
    let kind: &'static str = if op == BinOp::Shl { "int<<" } else { "int>>" };
    helper(
        c,
        kind,
        &Ty::func(vec![width.ty(), by.ty()], Ty::Nil),
        vec![ValType::I64, ValType::I64],
        Some(ValType::I64),
        |c, f| {
            // A negative b is a huge one, unsigned.
            f.emit(I::LocalGet(1));
            f.emit(I::I64Const(i64::from(width.bits())));
            f.emit(I::I64GeU);
            f.open(I::If(BlockType::Empty));
            fail_with(
                c,
                f,
                &format!("cannot shift {} by ", width.a_name()),
                1,
                by,
                &format!(": it has {} bits", width.bits()),
            );
            f.close();
            f.emit(I::LocalGet(0));
            f.emit(I::LocalGet(1));
            shift_bits(f, op, width);
            Ok(())
        },
    )
}

/// Shift by fewer bits than `width` has.
fn shift_bits(f: &mut FnGen, op: BinOp, width: Width) {
    match op {
        BinOp::Shl => {
            f.emit(I::I64Shl);
            normalize(f, width);
        }
        // A signed value is sign-extended: the sign fills in.
        _ if width.signed() => f.emit(I::I64ShrS),
        _ => f.emit(I::I64ShrU),
    }
}

/// `-a`: only on signed types.
pub fn negate(c: &mut Compiler, f: &mut FnGen, width: Width, checked: bool) -> Gen {
    if !checked {
        f.emit(I::I64Const(-1));
        f.emit(I::I64Mul);
        return Ok(());
    }
    if width == Width::S64 {
        f.emit(I::Call(rt::func::neg));
        return Ok(());
    }
    // 0 - a, which fails as "S8 overflow in -", as the interpreter's -a.
    let a = f.local(ValType::I64);
    f.emit(I::LocalSet(a));
    f.emit(I::I64Const(0));
    f.emit(I::LocalGet(a));
    let sub = arithmetic(c, BinOp::Sub, width)?;
    f.emit(I::Call(sub));
    Ok(())
}

/// `!a` on an integer: every bit flipped.
pub fn not(f: &mut FnGen, width: Width) {
    if width.bits() == 32 {
        f.wrap();
        f.emit(I::I32Const(-1));
        f.emit(I::I32Xor);
        extend(f, width);
        return;
    }
    f.emit(I::I64Const(-1));
    f.emit(I::I64Xor);
    normalize(f, width);
}

/// `a.abs()`.
pub fn abs(c: &mut Compiler, f: &mut FnGen, width: Width) -> Gen {
    if width == Width::S64 {
        f.emit(I::Call(rt::func::abs));
        return Ok(());
    }
    if !width.signed() {
        return Ok(());
    }
    let func = helper(
        c,
        "abs",
        &width.ty(),
        vec![ValType::I64],
        Some(ValType::I64),
        |c, f| {
            f.emit(I::LocalGet(0));
            f.emit(I::I64Const(repr(width.min())));
            f.emit(I::I64Eq);
            fail_if(c, f, &format!("abs: {} overflow", width.name()));
            f.emit(I::I64Const(0));
            f.emit(I::LocalGet(0));
            f.emit(I::I64Sub);
            f.emit(I::LocalGet(0));
            f.emit(I::LocalGet(0));
            f.emit(I::I64Const(0));
            f.emit(I::I64LtS);
            f.emit(I::Select);
            Ok(())
        },
    )?;
    f.emit(I::Call(func));
    Ok(())
}

/// Convert the integer of type `from` on the stack to `to`, failing as the
/// built-in `who` does if it does not fit ("u8: 300 does not fit in a U8
/// (0 to 255)").
pub fn convert(c: &mut Compiler, f: &mut FnGen, from: Width, to: Width, who: &'static str) -> Gen {
    // Every value fits: the i64 stays as it is.
    if to.min() <= from.min() && from.max() <= to.max() {
        return Ok(());
    }
    // A constant that fits is one of the new type.
    if let Some(n) = f.take_constant() {
        f.emit(I::I64Const(n));
        let value = match from {
            Width::U64 => i128::from(n as u64),
            _ => i128::from(n),
        };
        if to.fits(value) {
            return Ok(());
        }
    }
    let fail = helper(
        c,
        who,
        &Ty::func(vec![from.ty()], to.ty()),
        vec![ValType::I64],
        None,
        |c, f| {
            let rest = format!(" does not fit in {} ({} to {})", to.a_name(), to.min(), to.max());
            fail_with(c, f, &format!("{who}: "), 0, from, &rest);
            Ok(())
        },
    )?;
    let x = f.scratch(ValType::I64, 0);
    f.emit(I::LocalSet(x));
    f.emit(I::LocalGet(x));
    if to.bits() < 64 {
        // It fits if cutting it to size keeps it. (A U64 past the largest
        // Int, negative as an i64, fits in none of these, and cutting one
        // to a signed size could keep it.)
        if from == Width::U64 && to.signed() {
            f.emit(I::I64Const(to.max() as i64));
            f.emit(I::I64GtU);
        } else {
            f.emit(I::LocalGet(x));
            normalize(f, to);
            f.emit(I::I64Ne);
        }
    } else {
        // Between Int and U64, or to a U64 from a signed one: what is
        // negative as an i64 does not fit.
        f.emit(I::I64Const(0));
        f.emit(I::I64LtS);
    }
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(x));
    f.emit(I::Call(fail));
    f.emit(I::Unreachable);
    f.close();
    f.emit(I::LocalGet(x));
    Ok(())
}

/// `x.signed()` and `x.unsigned()`: the same bits, as `to`.
pub fn reinterpret(f: &mut FnGen, to: Width) {
    normalize(f, to);
}

/// `a.wrapping_add(b)` and the like: `op` on the i64s, cut to `width`.
pub fn wrapping(f: &mut FnGen, op: BinOp, width: Width) {
    if width.bits() == 32 {
        // The right operand is an i32 now; the left is under it.
        let b = f.scratch(ValType::I32, 0);
        f.wrap();
        f.emit(I::LocalSet(b));
        f.wrap();
        f.emit(I::LocalGet(b));
        f.emit(match op {
            BinOp::Add => I::I32Add,
            BinOp::Sub => I::I32Sub,
            _ => I::I32Mul,
        });
        extend(f, width);
        return;
    }
    f.emit(match op {
        BinOp::Add => I::I64Add,
        BinOp::Sub => I::I64Sub,
        _ => I::I64Mul,
    });
    normalize(f, width);
}

/// `float(x)`.
pub fn to_float(f: &mut FnGen, width: Width) {
    f.emit(if width == Width::U64 {
        I::F64ConvertI64U
    } else {
        I::F64ConvertI64S
    });
}

/// `x.hex()`: an Int's bits in hex (two's complement), a sized integer's
/// with all its digits.
pub fn hex(f: &mut FnGen, width: Width) {
    if width == Width::S64 {
        f.emit(I::I32Const(0));
    } else {
        f.emit(I::I64Const(width.mask() as i64));
        f.emit(I::I64And);
        f.emit(I::I32Const(width.bits() as i32 / 4));
    }
    f.emit(I::Call(rt::func::hex_str));
}
