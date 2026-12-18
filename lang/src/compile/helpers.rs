//! Functions the compiler generates for each type that needs them: how a
//! value prints, whether two are equal, and the list operations. One of
//! each per type, made the first time code asks for it (its index is
//! noted first, so a type that holds itself gets a recursive function).

use super::func::FnGen;
use super::{Compiler, Lowered, reference, rt};
use crate::types::Ty;
use wasm_encoder::{BlockType, HeapType, Instruction as I, ValType};

/// The most items a list may hold, as in the interpreter (`interp::MAX_LEN`).
const MAX_LEN: i32 = 1 << 20;

/// The helper `kind` for `ty`, if made already; or else reserve its index
/// and have `make` generate it with `params` and result `ret`.
fn helper(
    c: &mut Compiler,
    kind: &'static str,
    ty: &Ty,
    params: Vec<ValType>,
    ret: Option<ValType>,
    make: impl FnOnce(&mut Compiler, &mut FnGen) -> Result<(), String>,
) -> Result<u32, String> {
    if let Some(&index) = c.helpers.get(&(kind, ty.clone())) {
        return Ok(index);
    }
    let func_ty = c.m.func_type(params.clone(), ret.into_iter().collect());
    let index = c.m.add_func(func_ty);
    c.helpers.insert((kind, ty.clone()), index);
    let mut f = FnGen::new(std::rc::Rc::new([]), params, Ty::Nil, false);
    make(c, &mut f)?;
    c.m.define_func(index, f.finish());
    Ok(index)
}

/// How many lists and objects deep printing may go before it shows
/// `short` instead, as the interpreter: past that, they likely hold
/// themselves (an object can).
const MAX_NEST: i32 = 16;

/// Start printing a list or an object: if printing is [`MAX_NEST`] deep
/// already, return `short`; else count one more level. The global that
/// counts them, for [`leave`].
fn enter(c: &mut Compiler, f: &mut FnGen, short: &str) -> u32 {
    let nest = c.nest_global();
    f.emit(I::GlobalGet(nest));
    f.emit(I::I32Const(MAX_NEST));
    f.emit(I::I32GtS);
    f.open(I::If(BlockType::Empty));
    f.text(c, short);
    f.emit(I::Return);
    f.close();
    f.emit(I::GlobalGet(nest));
    f.emit(I::I32Const(1));
    f.emit(I::I32Add);
    f.emit(I::GlobalSet(nest));
    nest
}

/// Count one level less, after [`enter`].
fn leave(f: &mut FnGen, nest: u32) {
    f.emit(I::GlobalGet(nest));
    f.emit(I::I32Const(1));
    f.emit(I::I32Sub);
    f.emit(I::GlobalSet(nest));
}

fn list_parts(c: &mut Compiler, list_ty: &Ty) -> (u32, u32, ValType) {
    let Ty::List(item) = list_ty else {
        unreachable!("not a list type")
    };
    let Lowered::List { list, array } = c.lower(list_ty) else {
        unreachable!()
    };
    let item = c.val(item);
    (list, array, item)
}

fn len(f: &mut FnGen, list: u32, local: u32) {
    f.emit(I::LocalGet(local));
    f.emit(I::StructGet {
        struct_type_index: list,
        field_index: 0,
    });
}

fn items(f: &mut FnGen, list: u32, local: u32) {
    f.emit(I::LocalGet(local));
    f.emit(I::StructGet {
        struct_type_index: list,
        field_index: 1,
    });
}

/// Fail unless `0 <= i < len` (local 0 the list, local 1 the index).
fn check_index(f: &mut FnGen, list: u32) {
    f.emit(I::LocalGet(1));
    f.emit(I::I64Const(0));
    f.emit(I::I64LtS);
    f.emit(I::LocalGet(1));
    len(f, list, 0);
    f.emit(I::I64ExtendI32U);
    f.emit(I::I64GeS);
    f.emit(I::I32Or);
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(1));
    len(f, list, 0);
    f.emit(I::I64ExtendI32U);
    f.emit(I::Call(rt::func::fail_index));
    f.close();
}

/// `xs[i]`.
pub fn list_get(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    helper(
        c,
        "get",
        ty,
        vec![reference(list), ValType::I64],
        Some(item),
        |_, f| {
            check_index(f, list);
            items(f, list, 0);
            f.emit(I::LocalGet(1));
            f.emit(I::I32WrapI64);
            f.emit(I::ArrayGet(array));
            Ok(())
        },
    )
    .expect("list helpers do not fail")
}

/// `xs[i] = x`.
pub fn list_set(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    helper(
        c,
        "set",
        ty,
        vec![reference(list), ValType::I64, item],
        None,
        |_, f| {
            check_index(f, list);
            items(f, list, 0);
            f.emit(I::LocalGet(1));
            f.emit(I::I32WrapI64);
            f.emit(I::LocalGet(2));
            f.emit(I::ArraySet(array));
            Ok(())
        },
    )
    .expect("list helpers do not fail")
}

/// `push(xs, x)`: in place, growing the array when it is full.
pub fn list_push(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    helper(c, "push", ty, vec![reference(list), item], None, |_, f| {
        let n = f.local(ValType::I32);
        let grown = f.local(reference(array));
        len(f, list, 0);
        f.emit(I::LocalTee(n));
        f.emit(I::I32Const(MAX_LEN));
        f.emit(I::I32GeU);
        f.open(I::If(BlockType::Empty));
        f.emit(I::I32Const(0));
        f.emit(I::Call(rt::func::fail_too_long));
        f.close();
        f.emit(I::LocalGet(n));
        items(f, list, 0);
        f.emit(I::ArrayLen);
        f.emit(I::I32GeU);
        f.open(I::If(BlockType::Empty));
        // Twice as big, and room for a few more.
        f.emit(I::LocalGet(n));
        f.emit(I::I32Const(2));
        f.emit(I::I32Mul);
        f.emit(I::I32Const(4));
        f.emit(I::I32Add);
        f.emit(I::ArrayNewDefault(array));
        f.emit(I::LocalTee(grown));
        f.emit(I::I32Const(0));
        items(f, list, 0);
        f.emit(I::I32Const(0));
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayCopy {
            array_type_index_dst: array,
            array_type_index_src: array,
        });
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(grown));
        f.emit(I::StructSet {
            struct_type_index: list,
            field_index: 1,
        });
        f.close();
        items(f, list, 0);
        f.emit(I::LocalGet(n));
        f.emit(I::LocalGet(1));
        f.emit(I::ArraySet(array));
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(n));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        f.emit(I::StructSet {
            struct_type_index: list,
            field_index: 0,
        });
        Ok(())
    })
    .expect("list helpers do not fail")
}

/// `pop(xs)`.
pub fn list_pop(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    helper(c, "pop", ty, vec![reference(list)], Some(item), |_, f| {
        let n = f.local(ValType::I32);
        len(f, list, 0);
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Call(rt::func::fail_pop));
        f.close();
        f.emit(I::LocalGet(0));
        len(f, list, 0);
        f.emit(I::I32Const(1));
        f.emit(I::I32Sub);
        f.emit(I::LocalTee(n));
        f.emit(I::StructSet {
            struct_type_index: list,
            field_index: 0,
        });
        items(f, list, 0);
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayGet(array));
        Ok(())
    })
    .expect("list helpers do not fail")
}

/// `a + b`: a new list.
pub fn list_concat(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, _) = list_parts(c, ty);
    helper(
        c,
        "concat",
        ty,
        vec![reference(list), reference(list)],
        Some(reference(list)),
        |_, f| {
            let total = f.local(ValType::I32);
            let out = f.local(reference(array));
            len(f, list, 0);
            len(f, list, 1);
            f.emit(I::I32Add);
            f.emit(I::LocalTee(total));
            f.emit(I::I32Const(MAX_LEN));
            f.emit(I::I32GtU);
            f.open(I::If(BlockType::Empty));
            f.emit(I::I32Const(1));
            f.emit(I::Call(rt::func::fail_too_long));
            f.close();
            f.emit(I::LocalGet(total));
            f.emit(I::ArrayNewDefault(array));
            f.emit(I::LocalTee(out));
            f.emit(I::I32Const(0));
            items(f, list, 0);
            f.emit(I::I32Const(0));
            len(f, list, 0);
            f.emit(I::ArrayCopy {
                array_type_index_dst: array,
                array_type_index_src: array,
            });
            f.emit(I::LocalGet(out));
            len(f, list, 0);
            items(f, list, 1);
            f.emit(I::I32Const(0));
            len(f, list, 1);
            f.emit(I::ArrayCopy {
                array_type_index_dst: array,
                array_type_index_src: array,
            });
            f.emit(I::LocalGet(total));
            f.emit(I::LocalGet(out));
            f.emit(I::StructNew(list));
            Ok(())
        },
    )
    .expect("list helpers do not fail")
}

/// `slice(xs, start, end)`: a new list (`list(xs)` copies it whole).
pub fn list_slice(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, _) = list_parts(c, ty);
    helper(
        c,
        "slice",
        ty,
        vec![reference(list), ValType::I64, ValType::I64],
        Some(reference(list)),
        |_, f| {
            let n = f.local(ValType::I32);
            let out = f.local(reference(array));
            // 0 <= start <= end <= len
            f.emit(I::LocalGet(1));
            f.emit(I::I64Const(0));
            f.emit(I::I64LtS);
            f.emit(I::LocalGet(1));
            f.emit(I::LocalGet(2));
            f.emit(I::I64GtS);
            f.emit(I::I32Or);
            f.emit(I::LocalGet(2));
            len(f, list, 0);
            f.emit(I::I64ExtendI32U);
            f.emit(I::I64GtS);
            f.emit(I::I32Or);
            f.open(I::If(BlockType::Empty));
            f.emit(I::LocalGet(1));
            f.emit(I::LocalGet(2));
            len(f, list, 0);
            f.emit(I::I64ExtendI32U);
            f.emit(I::Call(rt::func::fail_slice));
            f.close();
            f.emit(I::LocalGet(2));
            f.emit(I::LocalGet(1));
            f.emit(I::I64Sub);
            f.emit(I::I32WrapI64);
            f.emit(I::LocalTee(n));
            f.emit(I::ArrayNewDefault(array));
            f.emit(I::LocalTee(out));
            f.emit(I::I32Const(0));
            items(f, list, 0);
            f.emit(I::LocalGet(1));
            f.emit(I::I32WrapI64);
            f.emit(I::LocalGet(n));
            f.emit(I::ArrayCopy {
                array_type_index_dst: array,
                array_type_index_src: array,
            });
            f.emit(I::LocalGet(n));
            f.emit(I::LocalGet(out));
            f.emit(I::StructNew(list));
            Ok(())
        },
    )
    .expect("list helpers do not fail")
}

/// Whether two values of `ty` are equal: lists, records and cases part by
/// part, as the interpreter compares them.
pub fn equal(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let val = c.val(ty);
    helper(c, "equal", ty, vec![val, val], Some(ValType::I32), |c, f| {
        // The same object is equal to itself.
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(1));
        f.emit(I::RefEq);
        f.open(I::If(BlockType::Empty));
        f.emit(I::I32Const(1));
        f.emit(I::Return);
        f.close();
        match ty {
            Ty::Range => {
                for field in 0..2 {
                    for side in 0..2 {
                        f.emit(I::LocalGet(side));
                        f.emit(I::StructGet {
                            struct_type_index: rt::ty::range,
                            field_index: field,
                        });
                    }
                    f.emit(I::I64Ne);
                    f.open(I::If(BlockType::Empty));
                    f.emit(I::I32Const(0));
                    f.emit(I::Return);
                    f.close();
                }
                f.emit(I::I32Const(1));
            }
            Ty::List(item) => {
                let (list, array, _) = list_parts(c, ty);
                let i = f.local(ValType::I32);
                len(f, list, 0);
                len(f, list, 1);
                f.emit(I::I32Ne);
                f.open(I::If(BlockType::Empty));
                f.emit(I::I32Const(0));
                f.emit(I::Return);
                f.close();
                let done = f.open(I::Block(BlockType::Empty));
                let top = f.open(I::Loop(BlockType::Empty));
                f.emit(I::LocalGet(i));
                len(f, list, 0);
                f.emit(I::I32GeU);
                f.br_if(done);
                for side in 0..2 {
                    items(f, list, side);
                    f.emit(I::LocalGet(i));
                    f.emit(I::ArrayGet(array));
                }
                f.equal(c, item)?;
                f.emit(I::I32Eqz);
                f.open(I::If(BlockType::Empty));
                f.emit(I::I32Const(0));
                f.emit(I::Return);
                f.close();
                f.emit(I::LocalGet(i));
                f.emit(I::I32Const(1));
                f.emit(I::I32Add);
                f.emit(I::LocalSet(i));
                f.br(top);
                f.close();
                f.close();
                f.emit(I::I32Const(1));
            }
            // Objects are equal only to themselves.
            Ty::Named(name, _) if c.checker.type_info(name).is_some_and(|info| info.class) => {
                f.emit(I::I32Const(0));
            }
            Ty::Named(..) => match c.lower(ty) {
                Lowered::Record { ty: st, fields } => {
                    for (i, (_, fty)) in fields.iter().enumerate() {
                        for side in 0..2 {
                            f.emit(I::LocalGet(side));
                            f.emit(I::StructGet {
                                struct_type_index: st,
                                field_index: i as u32,
                            });
                        }
                        f.equal(c, fty)?;
                        f.emit(I::I32Eqz);
                        f.open(I::If(BlockType::Empty));
                        f.emit(I::I32Const(0));
                        f.emit(I::Return);
                        f.close();
                    }
                    f.emit(I::I32Const(1));
                }
                Lowered::Enum { base, cases } => {
                    let tag = f.local(ValType::I32);
                    f.emit(I::LocalGet(0));
                    f.emit(I::StructGet {
                        struct_type_index: base,
                        field_index: 0,
                    });
                    f.emit(I::LocalTee(tag));
                    f.emit(I::LocalGet(1));
                    f.emit(I::StructGet {
                        struct_type_index: base,
                        field_index: 0,
                    });
                    f.emit(I::I32Ne);
                    f.open(I::If(BlockType::Empty));
                    f.emit(I::I32Const(0));
                    f.emit(I::Return);
                    f.close();
                    for (k, (_, holds)) in cases.iter().enumerate() {
                        let Some((st, held)) = holds else { continue };
                        f.emit(I::LocalGet(tag));
                        f.emit(I::I32Const(k as i32));
                        f.emit(I::I32Eq);
                        f.open(I::If(BlockType::Empty));
                        for side in 0..2 {
                            f.emit(I::LocalGet(side));
                            f.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                            f.emit(I::StructGet {
                                struct_type_index: *st,
                                field_index: 1,
                            });
                        }
                        f.equal(c, held)?;
                        f.emit(I::Return);
                        f.close();
                    }
                    f.emit(I::I32Const(1));
                }
                _ => return Err(format!("cannot compare {ty}s")),
            },
            ty => return Err(format!("cannot compare {ty}s")),
        }
        Ok(())
    })
}

/// How a value of `ty` shows in `print` and `str`: like [`repr`], but a
/// string as it is.
pub fn show(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    match ty {
        Ty::Str => {
            // Only reached for a string inside something else.
            Ok(rt::func::debug_str)
        }
        ty => repr(c, ty),
    }
}

/// How a value of `ty` shows as source text: strings quoted.
pub fn repr(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    match ty {
        Ty::Str => return Ok(rt::func::debug_str),
        Ty::Int => return Ok(rt::func::int_to_str),
        Ty::Float => return Ok(rt::func::float_to_str),
        Ty::Fn(..) => return Err("printing a function is not compiled yet".into()),
        _ => {}
    }
    let val = c.val(ty);
    let bytes = reference(rt::ty::bytes);
    helper(c, "repr", ty, vec![val], Some(bytes), |c, f| {
        match ty {
            Ty::Nil | Ty::Var(_) | Ty::Param(_) => f.text(c, "nil"),
            Ty::Bool => {
                f.emit(I::LocalGet(0));
                f.open(I::If(BlockType::Result(bytes)));
                f.text(c, "true");
                f.emit(I::Else);
                f.text(c, "false");
                f.close();
            }
            Ty::Range => {
                for field in 0..2 {
                    f.emit(I::LocalGet(0));
                    f.emit(I::StructGet {
                        struct_type_index: rt::ty::range,
                        field_index: field,
                    });
                    f.emit(I::Call(rt::func::int_to_str));
                    if field == 0 {
                        f.text(c, "..");
                        f.emit(I::Call(rt::func::concat));
                    } else {
                        f.emit(I::Call(rt::func::concat));
                    }
                }
            }
            Ty::List(item) => {
                let (list, array, _) = list_parts(c, ty);
                let item_repr = repr(c, item)?;
                let i = f.local(ValType::I32);
                let acc = f.local(bytes);
                let nest = enter(c, f, "[...]");
                f.text(c, "[");
                f.emit(I::LocalSet(acc));
                let done = f.open(I::Block(BlockType::Empty));
                let top = f.open(I::Loop(BlockType::Empty));
                f.emit(I::LocalGet(i));
                len(f, list, 0);
                f.emit(I::I32GeU);
                f.br_if(done);
                f.emit(I::LocalGet(i));
                f.open(I::If(BlockType::Empty));
                f.emit(I::LocalGet(acc));
                f.text(c, ", ");
                f.emit(I::Call(rt::func::concat));
                f.emit(I::LocalSet(acc));
                f.close();
                f.emit(I::LocalGet(acc));
                items(f, list, 0);
                f.emit(I::LocalGet(i));
                f.emit(I::ArrayGet(array));
                f.emit(I::Call(item_repr));
                f.emit(I::Call(rt::func::concat));
                f.emit(I::LocalSet(acc));
                f.emit(I::LocalGet(i));
                f.emit(I::I32Const(1));
                f.emit(I::I32Add);
                f.emit(I::LocalSet(i));
                f.br(top);
                f.close();
                f.close();
                f.emit(I::LocalGet(acc));
                f.text(c, "]");
                f.emit(I::Call(rt::func::concat));
                leave(f, nest);
            }
            Ty::Named(name, _) => match c.lower(ty) {
                Lowered::Record { ty: st, fields } => {
                    let class = c.checker.type_info(name).is_some_and(|info| info.class);
                    let nest = match class {
                        true => Some(enter(c, f, &format!("{name} {{ ... }}"))),
                        false => None,
                    };
                    f.text(c, &format!("{name} {{ "));
                    for (i, (field, fty)) in fields.iter().enumerate() {
                        let text = if i > 0 {
                            format!(", {field}: ")
                        } else {
                            format!("{field}: ")
                        };
                        f.text(c, &text);
                        f.emit(I::Call(rt::func::concat));
                        let field_repr = repr(c, fty)?;
                        f.emit(I::LocalGet(0));
                        f.emit(I::StructGet {
                            struct_type_index: st,
                            field_index: i as u32,
                        });
                        f.emit(I::Call(field_repr));
                        f.emit(I::Call(rt::func::concat));
                    }
                    f.text(c, " }");
                    f.emit(I::Call(rt::func::concat));
                    if let Some(nest) = nest {
                        leave(f, nest);
                    }
                }
                Lowered::Enum { base, cases } => {
                    let done = f.open(I::Block(BlockType::Result(bytes)));
                    for (k, (case, holds)) in cases.iter().enumerate() {
                        f.emit(I::LocalGet(0));
                        f.emit(I::StructGet {
                            struct_type_index: base,
                            field_index: 0,
                        });
                        f.emit(I::I32Const(k as i32));
                        f.emit(I::I32Eq);
                        f.open(I::If(BlockType::Empty));
                        match holds {
                            None => f.text(c, case),
                            Some((st, held)) => {
                                let held_repr = repr(c, held)?;
                                f.text(c, &format!("{case}("));
                                f.emit(I::LocalGet(0));
                                f.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                                f.emit(I::StructGet {
                                    struct_type_index: *st,
                                    field_index: 1,
                                });
                                f.emit(I::Call(held_repr));
                                f.emit(I::Call(rt::func::concat));
                                f.text(c, ")");
                                f.emit(I::Call(rt::func::concat));
                            }
                        }
                        f.br(done);
                        f.close();
                    }
                    f.emit(I::Unreachable);
                    f.close();
                }
                _ => return Err(format!("cannot print a {ty}")),
            },
            ty => return Err(format!("cannot print a {ty}")),
        }
        Ok(())
    })
}
