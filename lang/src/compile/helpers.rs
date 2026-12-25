//! Functions the compiler generates for each type that needs them: how a
//! value prints, whether two are equal, and the list operations. One of
//! each per type, made the first time code asks for it (its index is
//! noted first, so a type that holds itself gets a recursive function).

use super::func::FnGen;
use super::{CaseBody, Compiler, Lowered, ints, reference, rt};
use crate::ast::Holds;
use crate::check::{Collection, EQ, collection, map_types};
use crate::types::Ty;
use crate::value::{Floats, hash_bytes};
use wasm_encoder::{BlockType, HeapType, Instruction as I, ValType};

/// The most items a list may hold.
pub const MAX_LEN: i32 = crate::interp::MAX_LEN as i32;

/// The helper `kind` for `ty`, if made already; or else reserve its index
/// and have `make` generate it with `params` and result `ret`.
pub(super) fn helper(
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
    f.name = match ty {
        Ty::Nil => kind.to_string(),
        ty => format!("{kind}<{ty}>"),
    };
    make(c, &mut f)?;
    f.define(c, index)?;
    Ok(index)
}

pub fn list_parts(c: &mut Compiler, list_ty: &Ty) -> (u32, u32, ValType) {
    let Ty::List(item) = list_ty else {
        unreachable!("not a list type")
    };
    let Lowered::List { list, array } = c.lower(list_ty) else {
        unreachable!()
    };
    let item = c.val(item);
    (list, array, item)
}

/// The type of a list's items.
fn item_of(list_ty: &Ty) -> &Ty {
    match list_ty {
        Ty::List(item) => item,
        _ => unreachable!("not a list type"),
    }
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

/// Before the list in local `at`, of type `ty`, changes: give it items of
/// its own if it shares them, or if a loop of another task walks it, and
/// fail (as `fail_walked(what)`) if one of this task does.
pub fn changeable(c: &mut Compiler, f: &mut FnGen, ty: &Ty, at: u32, what: i32) {
    let (list, _, _) = list_parts(c, ty);
    let own = list_own(c, ty);
    // Neither, nearly always.
    walkers(f, list, at);
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(at));
    f.emit(I::Call(own));
    walked_by_this(f, list, at);
    f.open(I::If(BlockType::Empty));
    f.emit(I::I32Const(what));
    f.emit(I::Call(rt::func::fail_walked));
    f.close();
    f.close();
}

/// Before the Bytes in local `at` change: give them an array of their own
/// if they share it.
pub fn bytes_changeable(f: &mut FnGen, at: u32) {
    f.emit(I::LocalGet(at));
    f.emit(I::StructGet {
        struct_type_index: rt::ty::buf,
        field_index: 2,
    });
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(at));
    f.emit(I::Call(rt::func::buf_own));
    f.close();
}

/// Set in [`WALKERS`] while another list may have the same array.
const SHARED: i32 = i32::MIN;

/// The bits of [`WALKERS`] that count the loops walking the list.
const WALKS: i32 = 0xffff;

/// One `let` name that only reads the list, in [`WALKERS`], whose bits in
/// [`READERS`] count those: the list copies its array to change while there
/// is one, as if it were [`SHARED`]. The name's own list has just this.
const READER: i32 = 0x1_0000;
const READERS: i32 = 0x7fff_0000;

/// How many loops walk the list in `local`, how many names only read it,
/// and [`SHARED`].
fn walkers(f: &mut FnGen, list: u32, local: u32) {
    f.emit(I::LocalGet(local));
    f.emit(I::StructGet {
        struct_type_index: list,
        field_index: WALKERS,
    });
}

/// Set [`SHARED`] for the list in `local`.
fn set_shared(f: &mut FnGen, list: u32, local: u32) {
    f.emit(I::LocalGet(local));
    walkers(f, list, local);
    f.emit(I::I32Const(SHARED));
    f.emit(I::I32Or);
    f.emit(I::StructSet {
        struct_type_index: list,
        field_index: WALKERS,
    });
}

/// The kind of list a `ty` is, if it is one whose names share its items.
pub fn list_like(c: &Compiler, ty: &Ty) -> Option<Collection> {
    collection(ty).filter(|_| !c.checker.affine(ty))
}

/// The function that gives a value of type `ty` a second name, if it is
/// or holds a list. A list gets a struct of its own on the same array, and
/// both know it: the first to change copies the array. The lists in any
/// other value only note that it has two names, and get a struct of their
/// own as they come out of it ([`taken_out`]).
pub fn second_name(c: &mut Compiler, ty: &Ty) -> Result<Option<u32>, String> {
    match list_like(c, ty) {
        Some(_) => share(c, ty).map(Some),
        None => hold(c, ty),
    }
}

/// The function that gives a list a struct of its own on the same array.
fn share(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    if *ty.open() == Ty::Bytes {
        return Ok(rt::func::buf_share);
    }
    let val = c.val(ty);
    helper(c, "share", ty, vec![val], Some(val), |c, f| {
        match c.lower(ty) {
            Lowered::List { list, .. } => {
                set_shared(f, list, 0);
                len(f, list, 0);
                items(f, list, 0);
                f.emit(I::I32Const(SHARED));
                f.emit(I::StructNew(list));
            }
            // A Map or a Set: its lists, each shared.
            Lowered::Record { ty: st, fields } => {
                for (i, (_, field)) in fields.iter().enumerate() {
                    f.emit(I::LocalGet(0));
                    f.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: i as u32,
                    });
                    if list_like(c, field).is_some() {
                        let share = share(c, field)?;
                        f.emit(I::Call(share));
                    }
                }
                f.emit(I::StructNew(st));
            }
            _ => return Err(format!("a {ty} is not a list")),
        }
        Ok(())
    })
}

/// The function that gives a list a second name that only reads it, until
/// [`give_back`] says that it is done with: a struct of its own on the same
/// array.
pub fn lend(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    if *ty.open() == Ty::Bytes {
        return Ok(rt::func::buf_lend);
    }
    let val = c.val(ty);
    helper(c, "lend", ty, vec![val], Some(val), |c, f| {
        match c.lower(ty) {
            Lowered::List { list, .. } => {
                // With as many as can be counted, it is as any name.
                let share = share(c, ty)?;
                walkers(f, list, 0);
                f.emit(I::I32Const(READERS));
                f.emit(I::I32And);
                f.emit(I::I32Const(READERS));
                f.emit(I::I32Eq);
                f.open(I::If(BlockType::Empty));
                f.emit(I::LocalGet(0));
                f.emit(I::Call(share));
                f.emit(I::Return);
                f.close();
                count_readers(f, list, 0, READER);
                len(f, list, 0);
                items(f, list, 0);
                f.emit(I::I32Const(READER));
                f.emit(I::StructNew(list));
            }
            // A Map or a Set: its lists, each lent.
            Lowered::Record { ty: st, fields } => {
                for (i, (_, field)) in fields.iter().enumerate() {
                    f.get_field(0, st, i);
                    if list_like(c, field).is_some() {
                        let lend = lend(c, field)?;
                        f.emit(I::Call(lend));
                    }
                }
                f.emit(I::StructNew(st));
            }
            _ => return Err(format!("a {ty} is not a list")),
        }
        Ok(())
    })
}

/// The function that ends what [`lend`] started, given the list and the name
/// it made for it. If nothing has the array through that name, and the list
/// has not got one of its own since, the list can change without a copy, as
/// before.
pub fn give_back(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    if *ty.open() == Ty::Bytes {
        return Ok(rt::func::buf_give_back);
    }
    let val = c.val(ty);
    helper(c, "give back", ty, vec![val, val], None, |c, f| {
        match c.lower(ty) {
            Lowered::List { list, .. } => {
                walkers(f, list, 1);
                f.emit(I::I32Const(READER));
                f.emit(I::I32Eq);
                walkers(f, list, 0);
                f.emit(I::I32Const(READERS));
                f.emit(I::I32And);
                f.emit(I::I32Const(0));
                f.emit(I::I32Ne);
                f.emit(I::I32And);
                items(f, list, 0);
                items(f, list, 1);
                f.emit(I::RefEq);
                f.emit(I::I32And);
                f.open(I::If(BlockType::Empty));
                count_readers(f, list, 0, -READER);
                f.close();
            }
            Lowered::Record { ty: st, fields } => {
                for (i, (_, field)) in fields.iter().enumerate() {
                    if list_like(c, field).is_some() {
                        let give_back = give_back(c, field)?;
                        f.get_field(0, st, i);
                        f.get_field(1, st, i);
                        f.emit(I::Call(give_back));
                    }
                }
            }
            _ => return Err(format!("a {ty} is not a list")),
        }
        Ok(())
    })
}

/// Add `by` to the count of the names that only read the list in `local`.
fn count_readers(f: &mut FnGen, list: u32, local: u32, by: i32) {
    f.emit(I::LocalGet(local));
    walkers(f, list, local);
    f.emit(I::I32Const(by));
    f.emit(I::I32Add);
    f.emit(I::StructSet {
        struct_type_index: list,
        field_index: WALKERS,
    });
}

/// The function that notes that something else has the lists in a value of
/// type `ty` too, and gives the value back; none if it has no lists.
fn hold(c: &mut Compiler, ty: &Ty) -> Result<Option<u32>, String> {
    if c.checker.affine(ty) || !c.checker.has_lists(ty) {
        return Ok(None);
    }
    let val = c.val(ty);
    helper(c, "hold", ty, vec![val], Some(val), |c, f| {
        match c.lower(ty) {
            Lowered::Record { ty: st, fields } => {
                for (i, (_, field)) in fields.iter().enumerate() {
                    if !c.checker.has_lists(field) {
                        continue;
                    }
                    f.get_field(0, st, i);
                    hold_part(c, f, ty, field)?;
                }
            }
            Lowered::Enum { base, cases } => {
                for (k, (_, body)) in cases.iter().enumerate() {
                    let Some(body) = body
                        .as_ref()
                        .filter(|b| b.fields().any(|(_, ty)| c.checker.has_lists(ty)))
                    else {
                        continue;
                    };
                    f.get_field(0, base, 0);
                    f.emit(I::I32Const(k as i32));
                    f.emit(I::I32Eq);
                    f.open(I::If(BlockType::Empty));
                    for (i, field) in body.fields() {
                        if !c.checker.has_lists(field) {
                            continue;
                        }
                        f.emit(I::LocalGet(0));
                        f.emit(I::RefCastNullable(HeapType::Concrete(body.ty)));
                        f.emit(I::StructGet {
                            struct_type_index: body.ty,
                            field_index: i,
                        });
                        hold_part(c, f, ty, field)?;
                    }
                    f.close();
                }
            }
            Lowered::List { .. } | Lowered::Fn { .. } => {}
        }
        f.emit(I::LocalGet(0));
        Ok(())
    })
    .map(Some)
}

/// Note it for the lists in the `part` on the stack, of a value of type
/// `whole`. Not for those in a part that can hold a `whole` in turn, like
/// a tree's: the checker has those shared as they come out, noted or not.
fn hold_part(c: &mut Compiler, f: &mut FnGen, whole: &Ty, part: &Ty) -> Result<(), String> {
    if *part.open() == Ty::Bytes {
        f.emit(I::Call(rt::func::buf_hold));
        return Ok(());
    }
    if let Ty::List(_) = part
        && let Lowered::List { list, .. } = c.lower(part)
    {
        let local = f.local(reference(list));
        f.emit(I::LocalSet(local));
        set_shared(f, list, local);
        return Ok(());
    }
    if !c.checker.holds(part, whole)
        && let Some(hold) = hold(c, part)?
    {
        f.emit(I::Call(hold));
    }
    f.emit(I::Drop);
    Ok(())
}

/// The function a list goes through as it comes out of a value that may
/// have two names: it shares the list if so ([`second_name`]).
pub fn taken_out(c: &mut Compiler, ty: &Ty) -> Result<Option<u32>, String> {
    let Some(kind) = list_like(c, ty) else {
        return Ok(None);
    };
    if kind == Collection::Bytes {
        return Ok(Some(rt::func::buf_out));
    }
    let val = c.val(ty);
    let share = share(c, ty)?;
    helper(c, "taken out", ty, vec![val], Some(val), |c, f| {
        // A Map notes it on its lists, and a Set on its Map's: on the first.
        let mut ty = ty.clone();
        let mut at = 0;
        let list = loop {
            match c.lower(&ty) {
                Lowered::List { list, .. } => break list,
                Lowered::Record { ty: st, fields } => {
                    let (_, first) = fields.first().ok_or("a Map with no fields")?;
                    f.get_field(at, st, 0);
                    at = f.local(c.val(first));
                    f.emit(I::LocalSet(at));
                    ty = first.clone();
                }
                _ => return Err(format!("a {ty} is not a list")),
            }
        };
        walkers(f, list, at);
        f.emit(I::I32Const(0));
        f.emit(I::I32LtS);
        f.open(I::If(BlockType::Result(val)));
        f.emit(I::LocalGet(0));
        f.emit(I::Call(share));
        f.emit(I::Else);
        f.emit(I::LocalGet(0));
        f.close();
        Ok(())
    })
    .map(Some)
}

/// The function that gives a list, or a Map's values, items of its own if
/// it shares them, before one changes in place (`xs[0].push(1)`); none
/// for what has no such items.
pub fn own_items(c: &mut Compiler, ty: &Ty) -> Result<Option<u32>, String> {
    if c.checker.affine(ty) {
        return Ok(None);
    }
    match (collection(ty), c.lower(ty)) {
        (Some(Collection::List), _) => Ok(Some(list_own(c, ty))),
        (Some(Collection::Map), Lowered::Record { ty: st, fields }) => {
            let i = fields
                .iter()
                .position(|(f, _)| &**f == "values")
                .ok_or("a Map with no values")?;
            let own = list_own(c, &fields[i].1);
            let val = c.val(ty);
            helper(c, "own values", ty, vec![val], None, |_, f| {
                f.get_field(0, st, i);
                f.emit(I::Call(own));
                Ok(())
            })
            .map(Some)
        }
        _ => Ok(None),
    }
}

/// An empty list, Bytes, Map or Set.
pub fn empty(c: &mut Compiler, f: &mut FnGen, ty: &Ty) -> Result<(), String> {
    if *ty.open() == Ty::Bytes {
        f.emit(I::I32Const(0));
        f.emit(I::Call(rt::func::buf_new));
        return Ok(());
    }
    match c.lower(ty) {
        Lowered::List { list, array } => {
            f.emit(I::I32Const(0));
            f.emit(I::I32Const(4));
            f.emit(I::ArrayNewDefault(array));
            f.emit(I::I32Const(0));
            f.emit(I::StructNew(list));
        }
        // A Map's lists and how many keys it has, or a Set's Map.
        Lowered::Record { ty: st, fields } => {
            for (_, field) in &fields {
                match field {
                    Ty::Int => f.emit(I::I64Const(0)),
                    field => empty(c, f, field)?,
                }
            }
            f.emit(I::StructNew(st));
        }
        _ => return Err(format!("a {ty} cannot be empty")),
    }
    Ok(())
}

/// The function that copies the array of a list if it is shared, or if a
/// loop of another task walks it, which goes on with the old one. An item
/// then has two names: one in each array.
fn list_own(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, _) = list_parts(c, ty);
    helper(c, "own", ty, vec![reference(list)], None, |c, f| {
        let new = f.local(reference(array));
        let n = f.local(ValType::I32);
        walkers(f, list, 0);
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Return);
        f.close();
        f.emit(I::LocalGet(0));
        f.emit(I::I32Const(1));
        f.emit(I::Call(rt::func::walks_of_others));
        f.open(I::If(BlockType::Empty));
        // They go on with the old items.
        f.emit(I::LocalGet(0));
        items(f, list, 0);
        match c.checker.affine(ty) {
            true => {
                // Its resources stay for them, as if lent.
                let lend = in_use(c, "use", item_of(ty))?;
                let before = f.local(ValType::I32);
                let i = f.local(ValType::I32);
                f.emit(I::GlobalGet(rt::global::lent_len));
                f.emit(I::LocalSet(before));
                f.each(
                    i,
                    |f| len(f, list, 0),
                    |f| {
                        items(f, list, 0);
                        f.emit(I::LocalGet(i));
                        f.emit(I::ArrayGet(array));
                        f.emit(I::Call(lend));
                    },
                );
                f.emit(I::LocalGet(before));
                f.emit(I::Call(rt::func::lent_past));
            }
            false => f.emit(I::RefNull(HeapType::Concrete(rt::ty::used))),
        }
        f.emit(I::Call(rt::func::leave_walks));
        f.emit(I::Else);
        walkers(f, list, 0);
        f.emit(I::I32Const(!WALKS));
        f.emit(I::I32And);
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Return);
        f.close();
        f.close();
        // Room for a few more, as it is about to change.
        len(f, list, 0);
        f.emit(I::LocalTee(n));
        f.emit(I::I32Const(4));
        f.emit(I::I32Add);
        f.emit(I::ArrayNewDefault(array));
        f.emit(I::LocalTee(new));
        f.emit(I::I32Const(0));
        items(f, list, 0);
        f.emit(I::I32Const(0));
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayCopy {
            array_type_index_dst: array,
            array_type_index_src: array,
        });
        items_copied(c, f, n, array, new, item_of(ty))?;
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(new));
        f.emit(I::StructSet {
            struct_type_index: list,
            field_index: 1,
        });
        f.emit(I::LocalGet(0));
        walkers(f, list, 0);
        f.emit(I::I32Const(WALKS));
        f.emit(I::I32And);
        f.emit(I::StructSet {
            struct_type_index: list,
            field_index: WALKERS,
        });
        Ok(())
    })
    .expect("list helpers do not fail")
}

/// The first `n` items of the array `new` were copied there from another,
/// which still has them.
pub fn items_copied(
    c: &mut Compiler,
    f: &mut FnGen,
    n: u32,
    array: u32,
    new: u32,
    item: &Ty,
) -> Result<(), String> {
    let start = f.local(ValType::I32);
    f.emit(I::I32Const(0));
    f.emit(I::LocalSet(start));
    copied_from(c, f, start, n, array, new, item)
}

/// As [`items_copied`], for the items from the one in local `i`, which it
/// changes, to `n`.
fn copied_from(
    c: &mut Compiler,
    f: &mut FnGen,
    i: u32,
    n: u32,
    array: u32,
    new: u32,
    item: &Ty,
) -> Result<(), String> {
    let Some(second) = second_name(c, item)? else {
        return Ok(());
    };
    let done = f.open(I::Block(BlockType::Empty));
    let top = f.open(I::Loop(BlockType::Empty));
    f.emit(I::LocalGet(i));
    f.emit(I::LocalGet(n));
    f.emit(I::I32GeU);
    f.br_if(done);
    f.emit(I::LocalGet(new));
    f.emit(I::LocalGet(i));
    f.emit(I::LocalGet(new));
    f.emit(I::LocalGet(i));
    f.array_get(array, item);
    f.emit(I::Call(second));
    f.array_set(array, item);
    f.emit(I::LocalGet(i));
    f.emit(I::I32Const(1));
    f.emit(I::I32Add);
    f.emit(I::LocalSet(i));
    f.br(top);
    f.close();
    f.close();
    Ok(())
}

/// A list's field counting the loops walking it (and [`READERS`] and
/// [`SHARED`]).
pub const WALKERS: u32 = 2;

/// `xs.push(x)`: in place, growing the array when it is full.
pub fn list_push(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    helper(c, "push", ty, vec![reference(list), item], None, |c, f| {
        let n = f.local(ValType::I32);
        let grown = f.local(reference(array));
        changeable(c, f, ty, 0, 0);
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
        f.array_set(array, item_of(ty));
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

/// `xs.push_all(more)`: in place, growing the array when they do not fit.
/// `more` can be `xs`.
pub fn list_push_all(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, _) = list_parts(c, ty);
    let params = vec![reference(list), reference(list)];
    helper(c, "push_all", ty, params, None, |c, f| {
        let n = f.local(ValType::I32);
        let total = f.local(ValType::I32);
        let into = f.local(reference(array));
        changeable_in(c, f, ty, "push_all");
        len(f, list, 0);
        f.emit(I::LocalTee(n));
        len(f, list, 1);
        f.emit(I::I32Add);
        f.emit(I::LocalTee(total));
        f.emit(I::I32Const(MAX_LEN));
        f.emit(I::I32GtU);
        f.open(I::If(BlockType::Empty));
        f.text(c, "push_all");
        f.emit(I::Call(rt::func::fail_too_long_in));
        f.close();
        items(f, list, 0);
        f.emit(I::LocalSet(into));
        f.emit(I::LocalGet(total));
        f.emit(I::LocalGet(into));
        f.emit(I::ArrayLen);
        f.emit(I::I32GtU);
        f.open(I::If(BlockType::Empty));
        // Twice what it holds then, so that many small ones cost little.
        f.emit(I::LocalGet(total));
        f.emit(I::I32Const(2));
        f.emit(I::I32Mul);
        f.emit(I::ArrayNewDefault(array));
        f.emit(I::LocalTee(into));
        f.emit(I::I32Const(0));
        items(f, list, 0);
        f.emit(I::I32Const(0));
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayCopy {
            array_type_index_dst: array,
            array_type_index_src: array,
        });
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(into));
        f.emit(I::StructSet {
            struct_type_index: list,
            field_index: 1,
        });
        f.close();
        f.emit(I::LocalGet(into));
        f.emit(I::LocalGet(n));
        items(f, list, 1);
        f.emit(I::I32Const(0));
        len(f, list, 1);
        f.emit(I::ArrayCopy {
            array_type_index_dst: array,
            array_type_index_src: array,
        });
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(total));
        f.emit(I::StructSet {
            struct_type_index: list,
            field_index: 0,
        });
        copied_from(c, f, n, total, array, into, item_of(ty))
    })
    .expect("list helpers do not fail")
}

/// `xs.insert(i, x)`: in place, moving the items from `i` on along.
pub fn list_insert(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    let push = list_push(c, ty);
    let params = vec![reference(list), ValType::I64, item];
    helper(c, "insert", ty, params, None, |c, f| {
        let n = f.local(ValType::I32);
        let at = f.local(ValType::I32);
        changeable_in(c, f, ty, "insert");
        len(f, list, 0);
        f.emit(I::LocalSet(n));
        // As unsigned, a negative index is past every length.
        f.emit(I::LocalGet(1));
        f.emit(I::LocalGet(n));
        f.emit(I::I64ExtendI32U);
        f.emit(I::I64GtU);
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(1));
        f.emit(I::LocalGet(n));
        f.emit(I::I64ExtendI32U);
        f.text(c, "insert");
        f.emit(I::Call(rt::func::fail_index_in));
        f.close();
        f.emit(I::LocalGet(n));
        f.emit(I::I32Const(MAX_LEN));
        f.emit(I::I32GeU);
        f.open(I::If(BlockType::Empty));
        f.text(c, "insert");
        f.emit(I::Call(rt::func::fail_too_long_in));
        f.close();
        f.emit(I::LocalGet(1));
        f.emit(I::I32WrapI64);
        f.emit(I::LocalSet(at));
        // One longer, then everything from `at` on moves up by one.
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(2));
        f.emit(I::Call(push));
        items(f, list, 0);
        f.emit(I::LocalGet(at));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        items(f, list, 0);
        f.emit(I::LocalGet(at));
        f.emit(I::LocalGet(n));
        f.emit(I::LocalGet(at));
        f.emit(I::I32Sub);
        f.emit(I::ArrayCopy {
            array_type_index_dst: array,
            array_type_index_src: array,
        });
        items(f, list, 0);
        f.emit(I::LocalGet(at));
        f.emit(I::LocalGet(2));
        f.array_set(array, item_of(ty));
        Ok(())
    })
    .expect("list helpers do not fail")
}

/// `xs.pop()`.
pub fn list_pop(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    helper(c, "pop", ty, vec![reference(list)], Some(item), |c, f| {
        let n = f.local(ValType::I32);
        changeable(c, f, ty, 0, 1);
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
        f.array_get(array, item_of(ty));
        Ok(())
    })
    .expect("list helpers do not fail")
}

/// `xs.pop_first()`: in place, moving the other items down by one.
pub fn list_pop_first(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, item) = list_parts(c, ty);
    let params = vec![reference(list)];
    helper(c, "pop_first", ty, params, Some(item), |c, f| {
        let n = f.local(ValType::I32);
        let gone = f.local(item);
        changeable_in(c, f, ty, "pop_first");
        len(f, list, 0);
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.text(c, "pop_first");
        f.emit(I::Call(rt::func::fail_empty_in));
        f.close();
        items(f, list, 0);
        f.emit(I::I32Const(0));
        f.array_get(array, item_of(ty));
        f.emit(I::LocalSet(gone));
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
        f.emit(I::I32Const(0));
        items(f, list, 0);
        f.emit(I::I32Const(1));
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayCopy {
            array_type_index_dst: array,
            array_type_index_src: array,
        });
        forget_item(f, list, array, item, n);
        f.emit(I::LocalGet(gone));
        Ok(())
    })
    .expect("list helpers do not fail")
}

/// The list in local 0 has no item `n` any more: if its items are objects,
/// take that one out of the array too, which would keep it in memory.
fn forget_item(f: &mut FnGen, list: u32, array: u32, item: ValType, n: u32) {
    if let ValType::Ref(object) = item {
        items(f, list, 0);
        f.emit(I::LocalGet(n));
        f.emit(I::RefNull(object.heap_type));
        f.emit(I::ArraySet(array));
    }
}

/// How many loops of the running task walk the list in `local`.
fn walked_by_this(f: &mut FnGen, list: u32, local: u32) {
    walkers(f, list, local);
    f.emit(I::I32Const(WALKS));
    f.emit(I::I32And);
    f.emit(I::LocalGet(local));
    f.emit(I::I32Const(0));
    f.emit(I::Call(rt::func::walks_of_others));
    f.emit(I::I32Sub);
}

/// As [`changeable`], for the list in local 0, naming the method `who` if it
/// fails.
fn changeable_in(c: &mut Compiler, f: &mut FnGen, ty: &Ty, who: &str) {
    let (list, _, _) = list_parts(c, ty);
    let own = list_own(c, ty);
    walkers(f, list, 0);
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(0));
    f.emit(I::Call(own));
    walked_by_this(f, list, 0);
    f.open(I::If(BlockType::Empty));
    f.text(c, who);
    f.emit(I::Call(rt::func::fail_walked_in));
    f.close();
    f.close();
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
        |c, f| {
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
            items_copied(c, f, total, array, out, item_of(ty))?;
            f.emit(I::LocalGet(total));
            f.emit(I::LocalGet(out));
            f.emit(I::I32Const(0));
            f.emit(I::StructNew(list));
            Ok(())
        },
    )
    .expect("list helpers do not fail")
}

/// `xs.slice(start: a, end: b)`: a new list (`list(xs)` copies it whole).
pub fn list_slice(c: &mut Compiler, ty: &Ty) -> u32 {
    let (list, array, _) = list_parts(c, ty);
    helper(
        c,
        "slice",
        ty,
        vec![reference(list), ValType::I64, ValType::I64],
        Some(reference(list)),
        |c, f| {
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
            items_copied(c, f, n, array, out, item_of(ty))?;
            f.emit(I::LocalGet(n));
            f.emit(I::LocalGet(out));
            f.emit(I::I32Const(0));
            f.emit(I::StructNew(list));
            Ok(())
        },
    )
    .expect("list helpers do not fail")
}

/// For each index of the list in local `at`, of the struct type `list`, in a
/// local: what `each` does.
pub(super) fn each_index(
    f: &mut FnGen,
    list: u32,
    at: u32,
    each: impl FnOnce(&mut FnGen, u32) -> Result<(), String>,
) -> Result<(), String> {
    let i = f.local(ValType::I32);
    let done = f.open(I::Block(BlockType::Empty));
    let top = f.open(I::Loop(BlockType::Empty));
    f.emit(I::LocalGet(i));
    len(f, list, at);
    f.emit(I::I32GeU);
    f.br_if(done);
    each(f, i)?;
    f.emit(I::LocalGet(i));
    f.emit(I::I32Const(1));
    f.emit(I::I32Add);
    f.emit(I::LocalSet(i));
    f.br(top);
    f.close();
    f.close();
    Ok(())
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
                len(f, list, 0);
                len(f, list, 1);
                f.emit(I::I32Ne);
                f.open(I::If(BlockType::Empty));
                f.emit(I::I32Const(0));
                f.emit(I::Return);
                f.close();
                each_index(f, list, 0, |f, i| {
                    for side in 0..2 {
                        items(f, list, side);
                        f.emit(I::LocalGet(i));
                        f.array_get(array, item);
                    }
                    f.equal(c, item)?;
                    f.emit(I::I32Eqz);
                    f.open(I::If(BlockType::Empty));
                    f.emit(I::I32Const(0));
                    f.emit(I::Return);
                    f.close();
                    Ok(())
                })?;
                f.emit(I::I32Const(1));
            }
            // As the prelude compares them.
            Ty::Named(..) if map_types(ty).is_some() => {
                let same = map_method(c, "Map.same", ty)?;
                f.emit(I::LocalGet(0));
                f.emit(I::LocalGet(1));
                f.emit(I::Call(same));
            }
            // As its class's `impl Eq` says. A Set is equal by its Map, as a
            // record by its fields.
            Ty::Named(name, args)
                if collection(ty).is_none() && c.checker.type_info(name).is_some_and(|info| info.class) =>
            {
                let eq = c.instance(&format!("{name}.{EQ}").into(), args.to_vec(), vec![])?;
                f.emit(I::LocalGet(0));
                f.emit(I::LocalGet(1));
                f.emit(I::Call(eq));
            }
            Ty::Named(..) | Ty::Tuple(_) => match c.lower(ty) {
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
                    for (k, (_, body)) in cases.iter().enumerate() {
                        let Some(body) = body else { continue };
                        f.emit(I::LocalGet(tag));
                        f.emit(I::I32Const(k as i32));
                        f.emit(I::I32Eq);
                        f.open(I::If(BlockType::Empty));
                        for (i, held) in body.fields() {
                            for side in 0..2 {
                                f.emit(I::LocalGet(side));
                                f.emit(I::RefCastNullable(HeapType::Concrete(body.ty)));
                                f.emit(I::StructGet {
                                    struct_type_index: body.ty,
                                    field_index: i,
                                });
                            }
                            f.equal(c, held)?;
                            f.emit(I::I32Eqz);
                            f.open(I::If(BlockType::Empty));
                            f.emit(I::I32Const(0));
                            f.emit(I::Return);
                            f.close();
                        }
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

/// How two values of `ty` compare (see [`FnGen::compare`]): a record or
/// tuple by the first field or part that differs, an enum by its case and
/// then what that holds, a list by the first item that differs, or the
/// shorter one first.
pub fn compare(c: &mut Compiler, ty: &Ty, floats: Floats) -> Result<u32, String> {
    let kind = match floats {
        Floats::Numbers => "compare",
        Floats::Placed => "place",
    };
    let val = c.val(ty);
    helper(c, kind, ty, vec![val, val], Some(ValType::I32), |c, f| {
        let result = f.local(ValType::I32);
        // Return how the two on the stack compare, unless they are equal.
        let decide = |c: &mut Compiler, f: &mut FnGen, held: &Ty| {
            f.compare(c, held, floats)?;
            f.emit(I::LocalTee(result));
            f.open(I::If(BlockType::Empty));
            f.emit(I::LocalGet(result));
            f.emit(I::Return);
            f.close();
            Ok::<_, String>(())
        };
        let both = |f: &mut FnGen, struct_type_index: u32, field_index: u32| {
            for side in 0..2 {
                f.emit(I::LocalGet(side));
                f.emit(I::StructGet {
                    struct_type_index,
                    field_index,
                });
            }
        };
        if *ty == Ty::Range {
            for field in 0..2 {
                both(f, rt::ty::range, field);
                decide(c, f, &Ty::Int)?;
            }
            f.emit(I::I32Const(0));
            return Ok(());
        }
        if let Ty::List(item) = ty {
            let (list, array, _) = list_parts(c, ty);
            each_index(f, list, 0, |f, i| {
                // The second ends first.
                f.emit(I::LocalGet(i));
                len(f, list, 1);
                f.emit(I::I32GeU);
                f.open(I::If(BlockType::Empty));
                f.emit(I::I32Const(1));
                f.emit(I::Return);
                f.close();
                for side in 0..2 {
                    items(f, list, side);
                    f.emit(I::LocalGet(i));
                    f.array_get(array, item);
                }
                decide(c, f, item)
            })?;
            // The lengths compare as code points do.
            len(f, list, 0);
            len(f, list, 1);
            decide(c, f, &Ty::Char)?;
            f.emit(I::I32Const(0));
            return Ok(());
        }
        match c.lower(ty) {
            Lowered::Record { ty: st, fields } => {
                for (i, (_, held)) in fields.iter().enumerate() {
                    both(f, st, i as u32);
                    decide(c, f, held)?;
                }
            }
            Lowered::Enum { base, cases } => {
                // The tags compare as code points do.
                both(f, base, 0);
                decide(c, f, &Ty::Char)?;
                for (k, (_, body)) in cases.iter().enumerate() {
                    let Some(body) = body else { continue };
                    f.emit(I::LocalGet(0));
                    f.emit(I::StructGet {
                        struct_type_index: base,
                        field_index: 0,
                    });
                    f.emit(I::I32Const(k as i32));
                    f.emit(I::I32Eq);
                    f.open(I::If(BlockType::Empty));
                    for (i, held) in body.fields() {
                        for side in 0..2 {
                            f.emit(I::LocalGet(side));
                            f.emit(I::RefCastNullable(HeapType::Concrete(body.ty)));
                            f.emit(I::StructGet {
                                struct_type_index: body.ty,
                                field_index: i,
                            });
                        }
                        decide(c, f, held)?;
                    }
                    f.close();
                }
            }
            _ => return Err(format!("cannot order {ty}s")),
        }
        f.emit(I::I32Const(0));
        Ok(())
    })
}

/// The prelude's Map method `name`, for the Map type `ty`.
pub fn map_method(c: &mut Compiler, name: &str, ty: &Ty) -> Result<u32, String> {
    let (key, value) = map_types(ty).ok_or_else(|| format!("{ty} is not a Map"))?;
    c.instance(&name.into(), vec![key, value], vec![])
}

/// Mix a value of `ty`, which has `Hash`, into a hash: a function from
/// the hash and the value to the new hash. As `value::hash` does, so that
/// both engines give the same.
pub fn hash(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let val = c.val(ty);
    let params = vec![ValType::I64, val];
    helper(c, "hash", ty, params, Some(ValType::I64), |c, f| {
        match ty {
            Ty::Range => {
                f.emit(I::LocalGet(0));
                for field in 0..2 {
                    f.emit(I::LocalGet(1));
                    f.emit(I::StructGet {
                        struct_type_index: rt::ty::range,
                        field_index: field,
                    });
                    f.emit(I::Call(rt::func::hash_mix));
                }
            }
            Ty::List(item) => {
                let (list, array, _) = list_parts(c, ty);
                f.emit(I::LocalGet(0));
                len(f, list, 1);
                f.emit(I::I64ExtendI32U);
                f.emit(I::Call(rt::func::hash_mix));
                f.emit(I::LocalSet(0));
                each_index(f, list, 1, |f, i| {
                    f.emit(I::LocalGet(0));
                    items(f, list, 1);
                    f.emit(I::LocalGet(i));
                    f.array_get(array, item);
                    f.hash(c, item)?;
                    f.emit(I::LocalSet(0));
                    Ok(())
                })?;
                f.emit(I::LocalGet(0));
            }
            Ty::Named(..) | Ty::Tuple(_) => match c.lower(ty) {
                Lowered::Record { ty: st, fields } => {
                    f.emit(I::LocalGet(0));
                    for (i, (_, fty)) in fields.iter().enumerate() {
                        f.emit(I::LocalGet(1));
                        f.emit(I::StructGet {
                            struct_type_index: st,
                            field_index: i as u32,
                        });
                        f.hash(c, fty)?;
                    }
                }
                Lowered::Enum { base, cases } => {
                    for (k, (name, holds)) in cases.iter().enumerate() {
                        f.emit(I::LocalGet(1));
                        f.emit(I::StructGet {
                            struct_type_index: base,
                            field_index: 0,
                        });
                        f.emit(I::I32Const(k as i32));
                        f.emit(I::I32Eq);
                        f.open(I::If(BlockType::Empty));
                        f.emit(I::LocalGet(0));
                        f.emit(I::I64Const(hash_bytes(0, name.as_bytes()) as i64));
                        f.emit(I::Call(rt::func::hash_mix));
                        let fields = holds.iter().flat_map(|body| body.fields().map(|f| (body.ty, f)));
                        for (st, (i, held)) in fields {
                            f.emit(I::LocalGet(1));
                            f.emit(I::RefCastNullable(HeapType::Concrete(st)));
                            f.emit(I::StructGet {
                                struct_type_index: st,
                                field_index: i,
                            });
                            f.hash(c, held)?;
                        }
                        f.emit(I::Return);
                        f.close();
                    }
                    f.emit(I::Unreachable);
                }
                _ => return Err(format!("cannot hash {ty}s")),
            },
            ty => return Err(format!("cannot hash {ty}s")),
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

/// The most text a value shows as, as in the interpreter
/// (`value::MAX_TEXT`): past it, the text is cut and ends in `...`.
const MAX_TEXT: i32 = 64 * 1024;

/// How many records, cases and lists deep a value shows before `...`
/// (`value::MAX_RECORD_DEPTH`).
const MAX_DEPTH: i32 = 100;

/// How many lists and objects deep a value shows before `...`: past
/// that, they likely hold themselves (an object can).
const MAX_NEST: i32 = 16;

/// How a value of `ty` shows as source text (strings quoted): a function
/// from the value to its text. The text is written into one growing
/// buffer, as the interpreter writes into one `String`, and cut the same
/// way.
pub fn repr(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    match ty {
        Ty::Str => return Ok(rt::func::debug_str),
        Ty::Int => return Ok(rt::func::int_to_str),
        Ty::Sized(width) => return Ok(ints::to_str(*width)),
        Ty::Float => return Ok(rt::func::float_to_str),
        Ty::Char => return Ok(rt::func::debug_char),
        _ => {}
    }
    let write = write(c, ty)?;
    let val = c.val(ty);
    let reset = out_reset(c);
    let take = out_take(c);
    helper(
        c,
        "repr",
        ty,
        vec![val],
        Some(reference(rt::ty::bytes)),
        |_, f| {
            f.emit(I::Call(reset));
            f.emit(I::LocalGet(0));
            f.emit(I::Call(write));
            f.emit(I::Call(take));
            Ok(())
        },
    )
}

/// The output buffer's globals: the bytes, how many are used, how many
/// lists and objects deep the value being written is, and how many
/// records, cases and lists.
fn out_globals(c: &mut Compiler) -> [u32; 4] {
    let bytes = reference(rt::ty::bytes);
    let vals = [bytes, ValType::I32, ValType::I32, ValType::I32];
    c.out_globals(vals)
}

/// Start writing a value's text.
fn out_reset(c: &mut Compiler) -> u32 {
    let [_, used, nest, depth] = out_globals(c);
    helper(c, "out_reset", &Ty::Nil, vec![], None, |_, f| {
        for g in [used, nest, depth] {
            f.emit(I::I32Const(0));
            f.emit(I::GlobalSet(g));
        }
        Ok(())
    })
    .expect("a small helper compiles")
}

/// Whether the text is past [`MAX_TEXT`]: nothing more shows.
fn out_full(f: &mut FnGen, used: u32) {
    f.emit(I::GlobalGet(used));
    f.emit(I::I32Const(MAX_TEXT));
    f.emit(I::I32GtS);
}

/// Add a string to the text, unless it is full.
fn out(c: &mut Compiler) -> u32 {
    let [buf, used, _, _] = out_globals(c);
    let bytes = reference(rt::ty::bytes);
    helper(c, "out", &Ty::Nil, vec![bytes], None, |_, f| {
        let n = f.local(ValType::I32);
        let cap = f.local(ValType::I32);
        let grown = f.local(bytes);
        out_full(f, used);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Return);
        f.close();
        f.emit(I::LocalGet(0));
        f.emit(I::ArrayLen);
        f.emit(I::LocalSet(n));
        // Room for it: twice the room, or more if it needs more.
        let need = f.local(ValType::I32);
        f.emit(I::GlobalGet(used));
        f.emit(I::LocalGet(n));
        f.emit(I::I32Add);
        f.emit(I::LocalSet(need));
        f.emit(I::GlobalGet(buf));
        f.emit(I::RefIsNull);
        f.open(I::If(BlockType::Result(ValType::I32)));
        f.emit(I::I32Const(0));
        f.emit(I::Else);
        f.emit(I::GlobalGet(buf));
        f.emit(I::ArrayLen);
        f.close();
        f.emit(I::LocalTee(cap));
        f.emit(I::LocalGet(need));
        f.emit(I::I32LtU);
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(cap));
        f.emit(I::I32Const(1));
        f.emit(I::I32Shl);
        f.emit(I::LocalGet(need));
        f.emit(I::I32Const(256));
        f.emit(I::I32Add);
        f.emit(I::LocalGet(cap));
        f.emit(I::I32Const(1));
        f.emit(I::I32Shl);
        f.emit(I::LocalGet(need));
        f.emit(I::I32Const(256));
        f.emit(I::I32Add);
        f.emit(I::I32GtU);
        f.emit(I::Select);
        f.emit(I::ArrayNewDefault(rt::ty::bytes));
        f.emit(I::LocalSet(grown));
        f.emit(I::GlobalGet(buf));
        f.emit(I::RefIsNull);
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(grown));
        f.emit(I::I32Const(0));
        f.emit(I::GlobalGet(buf));
        f.emit(I::I32Const(0));
        f.emit(I::GlobalGet(used));
        f.emit(I::ArrayCopy {
            array_type_index_dst: rt::ty::bytes,
            array_type_index_src: rt::ty::bytes,
        });
        f.close();
        f.emit(I::LocalGet(grown));
        f.emit(I::GlobalSet(buf));
        f.close();
        f.emit(I::GlobalGet(buf));
        f.emit(I::GlobalGet(used));
        f.emit(I::LocalGet(0));
        f.emit(I::I32Const(0));
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayCopy {
            array_type_index_dst: rt::ty::bytes,
            array_type_index_src: rt::ty::bytes,
        });
        f.emit(I::GlobalGet(used));
        f.emit(I::LocalGet(n));
        f.emit(I::I32Add);
        f.emit(I::GlobalSet(used));
        Ok(())
    })
    .expect("a small helper compiles")
}

/// The text written, as a string: cut at [`MAX_TEXT`] bytes (on a
/// character's start) with `...` added, if it is longer.
fn out_take(c: &mut Compiler) -> u32 {
    let [buf, used, _, _] = out_globals(c);
    let bytes = reference(rt::ty::bytes);
    helper(c, "out_take", &Ty::Nil, vec![], Some(bytes), |_, f| {
        let end = f.local(ValType::I32);
        let text = f.local(bytes);
        f.emit(I::GlobalGet(used));
        f.emit(I::LocalSet(end));
        out_full(f, used);
        f.open(I::If(BlockType::Empty));
        f.emit(I::I32Const(MAX_TEXT));
        f.emit(I::LocalSet(end));
        // Back to a character's first byte.
        let done = f.open(I::Block(BlockType::Empty));
        let top = f.open(I::Loop(BlockType::Empty));
        f.emit(I::GlobalGet(buf));
        f.emit(I::LocalGet(end));
        f.emit(I::ArrayGetU(rt::ty::bytes));
        f.emit(I::I32Const(0xC0));
        f.emit(I::I32And);
        f.emit(I::I32Const(0x80));
        f.emit(I::I32Ne);
        f.br_if(done);
        f.emit(I::LocalGet(end));
        f.emit(I::I32Const(1));
        f.emit(I::I32Sub);
        f.emit(I::LocalSet(end));
        f.br(top);
        f.close();
        f.close();
        f.close();
        f.emit(I::LocalGet(end));
        out_full(f, used);
        f.emit(I::I32Const(3));
        f.emit(I::I32Mul);
        f.emit(I::I32Add);
        f.emit(I::ArrayNewDefault(rt::ty::bytes));
        f.emit(I::LocalSet(text));
        f.emit(I::GlobalGet(used));
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(text));
        f.emit(I::I32Const(0));
        f.emit(I::GlobalGet(buf));
        f.emit(I::I32Const(0));
        f.emit(I::LocalGet(end));
        f.emit(I::ArrayCopy {
            array_type_index_dst: rt::ty::bytes,
            array_type_index_src: rt::ty::bytes,
        });
        f.close();
        out_full(f, used);
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(text));
        f.emit(I::LocalGet(end));
        f.emit(I::I32Const(b'.' as i32));
        f.emit(I::I32Const(3));
        f.emit(I::ArrayFill(rt::ty::bytes));
        f.close();
        f.emit(I::LocalGet(text));
        Ok(())
    })
    .expect("a small helper compiles")
}

/// Write `text` to the output.
fn put(c: &mut Compiler, f: &mut FnGen, text: &str) {
    let out = out(c);
    f.text(c, text);
    f.emit(I::Call(out));
}

/// Start writing a list, record, object or case: if it is too deep
/// (`nest` counts lists and objects, past [`MAX_NEST`]; every one counts
/// towards [`MAX_DEPTH`]), write `short` and return. Else count it.
fn enter(c: &mut Compiler, f: &mut FnGen, short: &str, nests: bool, checks_nest: bool, checks_depth: bool) {
    let [_, _, nest, depth] = out_globals(c);
    let mut checks = 0;
    if checks_nest {
        f.emit(I::GlobalGet(nest));
        f.emit(I::I32Const(MAX_NEST));
        f.emit(I::I32GtS);
        checks += 1;
    }
    if checks_depth {
        f.emit(I::GlobalGet(depth));
        f.emit(I::I32Const(MAX_DEPTH));
        f.emit(I::I32GtS);
        checks += 1;
    }
    if checks == 2 {
        f.emit(I::I32Or);
    }
    if checks > 0 {
        f.open(I::If(BlockType::Empty));
        put(c, f, short);
        f.emit(I::Return);
        f.close();
    }
    let mut counted = vec![depth];
    if nests {
        counted.push(nest);
    }
    for g in counted {
        f.emit(I::GlobalGet(g));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        f.emit(I::GlobalSet(g));
    }
}

/// Done writing what [`enter`] started.
fn leave(c: &mut Compiler, f: &mut FnGen, nests: bool) {
    let [_, _, nest, depth] = out_globals(c);
    let mut counted = vec![depth];
    if nests {
        counted.push(nest);
    }
    for g in counted {
        f.emit(I::GlobalGet(g));
        f.emit(I::I32Const(1));
        f.emit(I::I32Sub);
        f.emit(I::GlobalSet(g));
    }
}

/// If the text is full, return: the rest would not show.
fn stop_if_full(c: &mut Compiler, f: &mut FnGen) {
    let [_, used, _, _] = out_globals(c);
    out_full(f, used);
    f.open(I::If(BlockType::Empty));
    f.emit(I::Return);
    f.close();
}

/// Replace the record or object of type `ty` on the stack with its field
/// `field`, for the field's type.
fn get_field(c: &mut Compiler, f: &mut FnGen, ty: &Ty, field: &str) -> Result<Ty, String> {
    let Lowered::Record { ty: st, fields } = c.lower(ty) else {
        return Err(format!("a {ty} has no fields"));
    };
    let index = fields
        .iter()
        .position(|(name, _)| **name == *field)
        .ok_or_else(|| format!("{ty} has no field {field}"))?;
    f.emit(I::StructGet {
        struct_type_index: st,
        field_index: index as u32,
    });
    Ok(fields[index].1.clone())
}

/// Write how a value of `ty` shows as source text to the output: a
/// function taking the value.
fn write(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let val = c.val(ty);
    let out = out(c);
    helper(c, "write", ty, vec![val], None, |c, f| {
        match ty {
            Ty::Str | Ty::Char | Ty::Int | Ty::Sized(_) | Ty::Float => {
                let text = repr(c, ty)?;
                f.emit(I::LocalGet(0));
                f.emit(I::Call(text));
                f.emit(I::Call(out));
            }
            Ty::Nil | Ty::Var(_) | Ty::Param(_) => put(c, f, "nil"),
            Ty::Secret(_) => put(c, f, "secret"),
            Ty::Lent(ty) => {
                let write = write(c, ty)?;
                f.emit(I::LocalGet(0));
                f.emit(I::Call(write));
            }
            Ty::Iter(..) => return Err("an Iter cannot print".into()),
            Ty::Writer => put(c, f, "Writer"),
            Ty::Started => put(c, f, "Task"),
            Ty::Fn(..) => {
                // Its text is in the closure.
                let (closure, _) = c.fn_types(ty);
                f.emit(I::LocalGet(0));
                f.emit(I::StructGet {
                    struct_type_index: closure,
                    field_index: 1,
                });
                f.emit(I::Call(out));
            }
            Ty::Bytes => {
                // bytes([0x01, 0x02]), stopping where the text is full.
                let i = f.local(ValType::I32);
                put(c, f, "bytes([");
                let done = f.open(I::Block(BlockType::Empty));
                let top = f.open(I::Loop(BlockType::Empty));
                f.emit(I::LocalGet(i));
                len(f, rt::ty::buf, 0);
                f.emit(I::I32GeU);
                f.br_if(done);
                f.emit(I::LocalGet(i));
                f.open(I::If(BlockType::Empty));
                put(c, f, ", ");
                f.close();
                items(f, rt::ty::buf, 0);
                f.emit(I::LocalGet(i));
                f.emit(I::ArrayGetU(rt::ty::bytes));
                f.emit(I::Call(rt::func::byte_text));
                f.emit(I::Call(out));
                stop_if_full(c, f);
                f.emit(I::LocalGet(i));
                f.emit(I::I32Const(1));
                f.emit(I::I32Add);
                f.emit(I::LocalSet(i));
                f.br(top);
                f.close();
                f.close();
                put(c, f, "])");
            }
            Ty::U8x16 | Ty::Mask16 => {
                // u8x16([0x01, ...]), or mask16(01...), the first byte's first.
                let mask = *ty == Ty::Mask16;
                put(c, f, if mask { "mask16(" } else { "u8x16([" });
                for lane in 0..16 {
                    if lane > 0 && !mask {
                        put(c, f, ", ");
                    }
                    f.emit(I::LocalGet(0));
                    f.emit(I::I8x16ExtractLaneU(lane));
                    if mask {
                        let bytes = reference(rt::ty::bytes);
                        f.open(I::If(BlockType::Result(bytes)));
                        f.text(c, "1");
                        f.emit(I::Else);
                        f.text(c, "0");
                        f.close();
                    } else {
                        f.emit(I::Call(rt::func::byte_text));
                    }
                    f.emit(I::Call(out));
                }
                put(c, f, if mask { ")" } else { "])" });
            }
            Ty::Bool => {
                let bytes = reference(rt::ty::bytes);
                f.emit(I::LocalGet(0));
                f.open(I::If(BlockType::Result(bytes)));
                f.text(c, "true");
                f.emit(I::Else);
                f.text(c, "false");
                f.close();
                f.emit(I::Call(out));
            }
            Ty::Range => {
                for field in 0..2 {
                    if field == 1 {
                        put(c, f, "..");
                    }
                    f.emit(I::LocalGet(0));
                    f.emit(I::StructGet {
                        struct_type_index: rt::ty::range,
                        field_index: field,
                    });
                    f.emit(I::Call(rt::func::int_to_str));
                    f.emit(I::Call(out));
                }
            }
            Ty::List(item) => {
                let (list, array, _) = list_parts(c, ty);
                let write_item = write(c, item)?;
                let i = f.local(ValType::I32);
                enter(c, f, "[...]", true, true, false);
                put(c, f, "[");
                let done = f.open(I::Block(BlockType::Empty));
                let top = f.open(I::Loop(BlockType::Empty));
                f.emit(I::LocalGet(i));
                len(f, list, 0);
                f.emit(I::I32GeU);
                f.br_if(done);
                f.emit(I::LocalGet(i));
                f.open(I::If(BlockType::Empty));
                put(c, f, ", ");
                f.close();
                items(f, list, 0);
                f.emit(I::LocalGet(i));
                f.array_get(array, item);
                f.emit(I::Call(write_item));
                stop_if_full(c, f);
                f.emit(I::LocalGet(i));
                f.emit(I::I32Const(1));
                f.emit(I::I32Add);
                f.emit(I::LocalSet(i));
                f.br(top);
                f.close();
                f.close();
                put(c, f, "]");
                leave(c, f, true);
            }
            // (1, "a"), cut where records are, past MAX_RECORD_DEPTH.
            Ty::Tuple(parts) => {
                let Lowered::Record { ty: st, .. } = c.lower(ty) else {
                    return Err(format!("cannot print a {ty}"));
                };
                enter(c, f, "(...)", false, false, true);
                put(c, f, "(");
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        put(c, f, ", ");
                    }
                    let write_part = write(c, part)?;
                    f.emit(I::LocalGet(0));
                    f.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: i as u32,
                    });
                    f.emit(I::Call(write_part));
                    stop_if_full(c, f);
                }
                put(c, f, ")");
                leave(c, f, false);
            }
            // Map { "a": 1, "b": 2 }, Set { 1, 2 }.
            Ty::Named(name, _) if matches!(collection(ty), Some(Collection::Map | Collection::Set)) => {
                enter(c, f, &format!("{name} {{ ... }}"), true, true, true);
                put(c, f, &format!("{name} {{"));
                f.emit(I::LocalGet(0));
                // A Set's Map, whose keys are its items.
                let is_set = collection(ty) == Some(Collection::Set);
                let map_ty = match is_set {
                    true => get_field(c, f, ty, "map")?,
                    false => ty.clone(),
                };
                let map_val = c.val(&map_ty);
                let map = f.local(map_val);
                f.emit(I::LocalSet(map));
                let [hashes, keys, values] = ["hashes", "keys", "values"].map(|field| {
                    f.emit(I::LocalGet(map));
                    let list_ty = get_field(c, f, &map_ty, field)?;
                    let (list, array, _) = list_parts(c, &list_ty);
                    let local = f.local(reference(list));
                    f.emit(I::LocalSet(local));
                    Ok::<_, String>((list_ty, list, array, local))
                });
                let (hashes, keys, values) = (hashes?, keys?, values?);
                let i = f.local(ValType::I32);
                let shown = f.local(ValType::I32);
                let item = |f: &mut FnGen, (ty, list, array, local): &(Ty, u32, u32, u32)| {
                    items(f, *list, *local);
                    f.emit(I::LocalGet(i));
                    f.array_get(*array, item_of(ty));
                };
                let done = f.open(I::Block(BlockType::Empty));
                let top = f.open(I::Loop(BlockType::Empty));
                f.emit(I::LocalGet(i));
                len(f, hashes.1, hashes.3);
                f.emit(I::I32GeU);
                f.br_if(done);
                // One that is not removed.
                item(f, &hashes);
                f.emit(I::I64Const(0));
                f.emit(I::I64GeS);
                f.open(I::If(BlockType::Empty));
                f.emit(I::LocalGet(shown));
                f.open(I::If(BlockType::Empty));
                put(c, f, ", ");
                f.emit(I::Else);
                put(c, f, " ");
                f.close();
                f.emit(I::I32Const(1));
                f.emit(I::LocalSet(shown));
                for (list, before) in [(&keys, ""), (&values, ": ")] {
                    if !before.is_empty() {
                        if is_set {
                            break;
                        }
                        put(c, f, before);
                    }
                    let Ty::List(item_ty) = &list.0 else {
                        return Err(format!("cannot print a {ty}"));
                    };
                    let write_item = write(c, item_ty)?;
                    item(f, list);
                    f.emit(I::Call(write_item));
                }
                stop_if_full(c, f);
                f.close();
                f.emit(I::LocalGet(i));
                f.emit(I::I32Const(1));
                f.emit(I::I32Add);
                f.emit(I::LocalSet(i));
                f.br(top);
                f.close();
                f.close();
                f.emit(I::LocalGet(shown));
                f.open(I::If(BlockType::Empty));
                put(c, f, " ");
                f.close();
                put(c, f, "}");
                leave(c, f, true);
            }
            Ty::Named(name, _) => match c.lower(ty) {
                Lowered::Record { ty: st, fields } => {
                    let class = c.checker.type_info(name).is_some_and(|info| info.class);
                    let name = crate::package::own_name(name);
                    enter(c, f, &format!("{name} {{ ... }}"), class, class, true);
                    put(c, f, &format!("{name} {{ "));
                    write_fields(c, f, st, 0, 0, &fields)?;
                    put(c, f, " }");
                    leave(c, f, class);
                }
                Lowered::Enum { base, cases } => {
                    let done = f.open(I::Block(BlockType::Empty));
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
                            None => put(c, f, case),
                            Some(CaseBody {
                                ty: st,
                                holds: Holds::Fields(fields),
                            }) => {
                                enter(c, f, &format!("{case} {{ ... }}"), false, false, true);
                                put(c, f, &format!("{case} {{ "));
                                let v = f.local(reference(*st));
                                f.emit(I::LocalGet(0));
                                f.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                                f.emit(I::LocalSet(v));
                                write_fields(c, f, *st, 1, v, fields)?;
                                put(c, f, " }");
                                leave(c, f, false);
                            }
                            Some(body) => {
                                let (st, held) = (&body.ty, body.one()?);
                                let write_held = write(c, held)?;
                                enter(c, f, &format!("{case}(...)"), false, false, true);
                                put(c, f, &format!("{case}("));
                                f.emit(I::LocalGet(0));
                                f.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                                f.emit(I::StructGet {
                                    struct_type_index: *st,
                                    field_index: 1,
                                });
                                f.emit(I::Call(write_held));
                                put(c, f, ")");
                                leave(c, f, false);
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
        }
        Ok(())
    })
}

/// Write the `fields` of the struct in the local `value`, of the type `st`,
/// whose first is its field `first`: `x: 1, y: 2`.
fn write_fields(
    c: &mut Compiler,
    f: &mut FnGen,
    st: u32,
    first: u32,
    value: u32,
    fields: &[(std::rc::Rc<str>, Ty)],
) -> Result<(), String> {
    for (i, (field, ty)) in fields.iter().enumerate() {
        let text = match i {
            0 => format!("{field}: "),
            _ => format!(", {field}: "),
        };
        put(c, f, &text);
        let write_field = write(c, ty)?;
        f.emit(I::LocalGet(value));
        f.emit(I::StructGet {
            struct_type_index: st,
            field_index: first + i as u32,
        });
        f.emit(I::Call(write_field));
        stop_if_full(c, f);
    }
    Ok(())
}

/// `xs.sort()`: a sorted copy, by a merge sort that goes from runs of one
/// item up. Equal items keep their order.
pub fn sort(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let (list, array, _) = list_parts(c, ty);
    let item = item_of(ty);
    let this = reference(list);
    helper(c, "sort", ty, vec![this], Some(this), |c, f| {
        let [n, width, low, mid, high, left, right, at] = [(); 8].map(|()| f.local(ValType::I32));
        let [from, to, other] = [(); 3].map(|()| f.local(reference(array)));
        let item_at = |f: &mut FnGen, i: u32| {
            f.emit(I::LocalGet(from));
            f.emit(I::LocalGet(i));
            f.array_get(array, item);
        };
        let step = |f: &mut FnGen, i: u32| {
            f.emit(I::LocalGet(i));
            f.emit(I::I32Const(1));
            f.emit(I::I32Add);
            f.emit(I::LocalSet(i));
        };
        // Set `end` to `start` and a run's width, or to the list's end.
        let run_end = |f: &mut FnGen, start: u32, end: u32| {
            f.emit(I::LocalGet(start));
            f.emit(I::LocalGet(width));
            f.emit(I::I32Add);
            f.emit(I::LocalTee(end));
            f.emit(I::LocalGet(n));
            f.emit(I::LocalGet(end));
            f.emit(I::LocalGet(n));
            f.emit(I::I32LtU);
            f.emit(I::Select);
            f.emit(I::LocalSet(end));
        };

        len(f, list, 0);
        f.emit(I::LocalSet(n));
        for new in [from, to] {
            f.emit(I::LocalGet(n));
            f.emit(I::ArrayNewDefault(array));
            f.emit(I::LocalSet(new));
        }
        f.emit(I::LocalGet(from));
        f.emit(I::I32Const(0));
        items(f, list, 0);
        f.emit(I::I32Const(0));
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayCopy {
            array_type_index_dst: array,
            array_type_index_src: array,
        });
        items_copied(c, f, n, array, from, item)?;

        f.emit(I::I32Const(1));
        f.emit(I::LocalSet(width));
        let sorted = f.open(I::Block(BlockType::Empty));
        let pass = f.open(I::Loop(BlockType::Empty));
        f.emit(I::LocalGet(width));
        f.emit(I::LocalGet(n));
        f.emit(I::I32GeU);
        f.br_if(sorted);
        f.emit(I::I32Const(0));
        f.emit(I::LocalSet(low));
        let passed = f.open(I::Block(BlockType::Empty));
        let runs = f.open(I::Loop(BlockType::Empty));
        f.emit(I::LocalGet(low));
        f.emit(I::LocalGet(n));
        f.emit(I::I32GeU);
        f.br_if(passed);
        // Merge the runs `low..mid` and `mid..high`.
        run_end(f, low, mid);
        run_end(f, mid, high);
        for (i, start) in [(left, low), (right, mid), (at, low)] {
            f.emit(I::LocalGet(start));
            f.emit(I::LocalSet(i));
        }
        let merged = f.open(I::Block(BlockType::Empty));
        let next = f.open(I::Loop(BlockType::Empty));
        f.emit(I::LocalGet(at));
        f.emit(I::LocalGet(high));
        f.emit(I::I32GeU);
        f.br_if(merged);
        let taken = f.open(I::Block(BlockType::Empty));
        let take_left = f.open(I::Block(BlockType::Empty));
        let take_right = f.open(I::Block(BlockType::Empty));
        f.emit(I::LocalGet(left));
        f.emit(I::LocalGet(mid));
        f.emit(I::I32GeU);
        f.br_if(take_right);
        f.emit(I::LocalGet(right));
        f.emit(I::LocalGet(high));
        f.emit(I::I32GeU);
        f.br_if(take_left);
        item_at(f, right);
        item_at(f, left);
        f.compare(c, item, Floats::Placed)?;
        f.emit(I::I32Const(0));
        f.emit(I::I32GeS);
        f.br_if(take_left);
        f.close();
        for (i, last) in [(right, false), (left, true)] {
            f.emit(I::LocalGet(to));
            f.emit(I::LocalGet(at));
            item_at(f, i);
            f.array_set(array, item);
            step(f, i);
            if !last {
                f.br(taken);
            }
            f.close();
        }
        step(f, at);
        f.br(next);
        f.close();
        f.close();
        f.emit(I::LocalGet(high));
        f.emit(I::LocalSet(low));
        f.br(runs);
        f.close();
        f.close();
        for (new, old) in [(other, from), (from, to), (to, other)] {
            f.emit(I::LocalGet(old));
            f.emit(I::LocalSet(new));
        }
        f.emit(I::LocalGet(width));
        f.emit(I::I32Const(1));
        f.emit(I::I32Shl);
        f.emit(I::LocalSet(width));
        f.br(pass);
        f.close();
        f.close();
        f.emit(I::LocalGet(n));
        f.emit(I::LocalGet(from));
        f.emit(I::I32Const(0));
        f.emit(I::StructNew(list));
        Ok(())
    })
}

/// Drop a value of `ty`, which holds a resource (or is null, moved
/// out): run each resource's `drop` method, if it has one, then drop its
/// fields, the last first, as the interpreter's `drop_value`. One that
/// fails does not stop the rest; the first failure is thrown at the end.
///
/// Like the interpreter's, it walks a list of what is left to drop rather
/// than recursing, so a long chain of resources does not run out of
/// stack: each type's [`drop_step`] drops one value and adds what it
/// holds to the list. The list is shared, so a drop method that drops
/// something runs a walk of its own above this one's part.
pub fn drop(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let val = c.val(ty);
    let step = drop_step(c, ty)?;
    let globals = c.owed_globals();
    let (arr, len, error) = (globals[4], globals[5], globals[6]);
    let push = push_owed(c, "drop push", arr, len);
    helper(c, "drop", ty, vec![val], None, |_, f| {
        f.emit(I::LocalGet(0));
        f.emit(I::RefIsNull);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Return);
        f.close();
        // The failure of a walk this one runs inside waits until it ends.
        let saved = f.local(reference(rt::ty::bytes));
        f.emit(I::GlobalGet(error));
        f.emit(I::LocalSet(saved));
        f.emit(I::RefNull(HeapType::Concrete(rt::ty::bytes)));
        f.emit(I::GlobalSet(error));
        let base = f.local(ValType::I32);
        f.emit(I::GlobalGet(len));
        f.emit(I::LocalSet(base));
        f.emit(I::LocalGet(0));
        f.emit(I::RefFunc(step));
        f.emit(I::Call(push));
        // Until the list is back where it was: take the last, drop it.
        let owed = f.local(reference(rt::ty::owed));
        let done = f.open(I::Block(BlockType::Empty));
        let top = f.open(I::Loop(BlockType::Empty));
        f.emit(I::GlobalGet(len));
        f.emit(I::LocalGet(base));
        f.emit(I::I32LeS);
        f.br_if(done);
        f.emit(I::GlobalGet(len));
        f.emit(I::I32Const(1));
        f.emit(I::I32Sub);
        f.emit(I::GlobalSet(len));
        f.emit(I::GlobalGet(arr));
        f.emit(I::GlobalGet(len));
        f.emit(I::ArrayGet(rt::ty::owed_list));
        f.emit(I::LocalSet(owed));
        f.emit(I::GlobalGet(arr));
        f.emit(I::GlobalGet(len));
        f.emit(I::RefNull(HeapType::Concrete(rt::ty::owed)));
        f.emit(I::ArraySet(rt::ty::owed_list));
        f.emit(I::LocalGet(owed));
        f.emit(I::StructGet {
            struct_type_index: rt::ty::owed,
            field_index: 0,
        });
        f.emit(I::LocalGet(owed));
        f.emit(I::StructGet {
            struct_type_index: rt::ty::owed,
            field_index: 1,
        });
        f.emit(I::CallRef(rt::ty::drop_fn));
        f.br(top);
        f.close();
        f.close();
        let first = f.local(reference(rt::ty::bytes));
        f.emit(I::GlobalGet(error));
        f.emit(I::LocalSet(first));
        f.emit(I::LocalGet(saved));
        f.emit(I::GlobalSet(error));
        f.throw_first(first);
        Ok(())
    })
}

/// One step of [`drop`] for a value of `ty` (passed as an `anyref`): run
/// its `drop` method, if it is a resource with one, then add what it
/// holds to the list of what is left to drop, in order, so the last is
/// dropped first. It throws nothing: a failure is kept for the walk.
fn drop_step(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let val = c.val(ty);
    let ValType::Ref(r) = val else {
        return Err(format!("a {ty} is not a reference"));
    };
    if let Some(&index) = c.helpers.get(&("drop step", ty.clone())) {
        return Ok(index);
    }
    let globals = c.owed_globals();
    let (arr, len, error) = (globals[4], globals[5], globals[6]);
    let push = push_owed(c, "drop push", arr, len);
    let index = helper_typed(c, "drop step", ty, rt::ty::drop_fn, |c, f| {
        let v = f.local(val);
        f.emit(I::LocalGet(0));
        f.emit(I::RefCastNullable(r.heap_type));
        f.emit(I::LocalTee(v));
        f.emit(I::RefIsNull);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Return);
        f.close();
        // What is lent is in use no more, and drops if that is what it, or
        // something else, waited for.
        if let Ty::Lent(of) = ty
            && (matches!(**of, Ty::List(_)) || c.checker.is_resource(of))
        {
            f.emit(I::LocalGet(v));
            f.emit(I::Call(rt::func::unlend));
            let first = f.settle_unowned(c);
            f.emit(I::GlobalGet(error));
            f.emit(I::RefIsNull);
            f.open(I::If(BlockType::Empty));
            f.emit(I::LocalGet(first));
            f.emit(I::GlobalSet(error));
            f.close();
            return Ok(());
        }
        // One still in use waits until it is not.
        if let Ty::List(_) = ty {
            let (list, ..) = list_parts(c, ty);
            walkers(f, list, v);
            f.open(I::If(BlockType::Result(ValType::I32)));
            f.emit(I::I32Const(1));
            f.emit(I::Else);
        }
        if matches!(ty, Ty::List(_)) || c.checker.is_resource(ty) {
            let later = drop_any(c, ty)?;
            let owe = owe(c, Owed::Unowned);
            f.emit(I::LocalGet(v));
            f.emit(I::Call(rt::func::is_used));
            if let Ty::List(_) = ty {
                f.close();
            }
            f.open(I::If(BlockType::Empty));
            f.emit(I::LocalGet(v));
            f.emit(I::RefFunc(later));
            f.emit(I::Call(owe));
            f.emit(I::Return);
            f.close();
        }
        match c.lower(ty) {
            // A tuple's parts drop as a record's fields.
            Lowered::Record { ty: st, fields } => {
                let method: Option<std::rc::Rc<str>> = match ty {
                    Ty::Named(name, _) if c.checker.is_resource(ty) => Some(format!("{name}.drop").into()),
                    _ => None,
                };
                if let Some(method) = method.filter(|m| c.fns.contains_key(m)) {
                    let args = c.type_args(&method, &Ty::func(vec![ty.clone()], Ty::Nil));
                    let func = c.instance(&method, args, vec![])?;
                    let first = f.local(reference(rt::ty::bytes));
                    f.guarded(c, first, |f| {
                        f.emit(I::LocalGet(v));
                        f.emit(I::Call(func));
                        f.emit(I::Drop);
                        Ok(())
                    })?;
                    // Kept if it is the walk's first.
                    f.emit(I::GlobalGet(error));
                    f.emit(I::RefIsNull);
                    f.open(I::If(BlockType::Empty));
                    f.emit(I::LocalGet(first));
                    f.emit(I::GlobalSet(error));
                    f.close();
                }
                for (i, (_, field)) in fields.iter().enumerate() {
                    if !c.checker.affine(field) {
                        continue;
                    }
                    let step = drop_step(c, field)?;
                    f.emit(I::LocalGet(v));
                    f.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: i as u32,
                    });
                    f.emit(I::RefFunc(step));
                    f.emit(I::Call(push));
                }
            }
            Lowered::Enum { base, cases } => {
                for (k, (_, body)) in cases.iter().enumerate() {
                    let Some(body) = body else { continue };
                    let st = &body.ty;
                    let owned: Vec<(u32, &Ty)> =
                        body.fields().filter(|(_, held)| c.checker.affine(held)).collect();
                    if owned.is_empty() {
                        continue;
                    }
                    f.emit(I::LocalGet(v));
                    f.emit(I::StructGet {
                        struct_type_index: base,
                        field_index: 0,
                    });
                    f.emit(I::I32Const(k as i32));
                    f.emit(I::I32Eq);
                    f.open(I::If(BlockType::Empty));
                    // Pushed in order, so the last field pops first.
                    for (i, held) in owned {
                        let step = drop_step(c, held)?;
                        f.emit(I::LocalGet(v));
                        f.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                        f.emit(I::StructGet {
                            struct_type_index: *st,
                            field_index: i,
                        });
                        f.emit(I::RefFunc(step));
                        f.emit(I::Call(push));
                    }
                    f.close();
                }
            }
            // Its items, the first first: pushed the last first.
            Lowered::List { list, array } => {
                let Ty::List(item) = ty else {
                    return Err(format!("{ty} is not a list"));
                };
                let step = drop_step(c, item)?;
                let i = f.local(ValType::I32);
                f.emit(I::LocalGet(v));
                f.emit(I::StructGet {
                    struct_type_index: list,
                    field_index: 0,
                });
                f.emit(I::LocalSet(i));
                // It is empty from here on, for code that found it before:
                // `take(xs[{ drop(take(xs)); 0 }])`.
                f.emit(I::LocalGet(v));
                f.emit(I::I32Const(0));
                f.emit(I::StructSet {
                    struct_type_index: list,
                    field_index: 0,
                });
                let done = f.open(I::Block(BlockType::Empty));
                let top = f.open(I::Loop(BlockType::Empty));
                f.emit(I::LocalGet(i));
                f.emit(I::I32Eqz);
                f.br_if(done);
                f.emit(I::LocalGet(i));
                f.emit(I::I32Const(1));
                f.emit(I::I32Sub);
                f.emit(I::LocalSet(i));
                f.emit(I::LocalGet(v));
                f.emit(I::StructGet {
                    struct_type_index: list,
                    field_index: 1,
                });
                f.emit(I::LocalGet(i));
                f.emit(I::ArrayGet(array));
                f.emit(I::RefFunc(step));
                f.emit(I::Call(push));
                f.br(top);
                f.close();
                f.close();
            }
            _ => return Err(format!("a {ty} holds no resource")),
        }
        Ok(())
    })?;
    c.m.declare(index);
    Ok(index)
}

/// The function that notes that the resources in a value of `ty` are in use
/// (`kind` is `use`), or are no more (`end use`). Not those in a resource's
/// fields or a list's items: what uses one of those lends it itself.
pub fn in_use(c: &mut Compiler, kind: &'static str, ty: &Ty) -> Result<u32, String> {
    let note = match kind {
        "use" => rt::func::lend,
        _ => rt::func::unlend,
    };
    let val = c.val(ty);
    let ty = &ty.given();
    helper(c, kind, ty, vec![val], None, |c, f| {
        f.emit(I::LocalGet(0));
        f.emit(I::RefIsNull);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Return);
        f.close();
        let whole = |f: &mut FnGen| {
            f.emit(I::LocalGet(0));
            f.emit(I::Call(note));
        };
        match c.lower(ty) {
            _ if c.checker.is_resource(ty) => whole(f),
            Lowered::List { .. } => whole(f),
            Lowered::Record { ty: st, fields } => {
                for (i, (_, field)) in fields.iter().enumerate() {
                    if c.checker.affine(field) {
                        let part = in_use(c, kind, field)?;
                        f.get_field(0, st, i);
                        f.emit(I::Call(part));
                    }
                }
            }
            Lowered::Enum { base, cases } => {
                for (k, (_, body)) in cases.iter().enumerate() {
                    let Some(body) = body else { continue };
                    let owned: Vec<(u32, &Ty)> =
                        body.fields().filter(|(_, held)| c.checker.affine(held)).collect();
                    if owned.is_empty() {
                        continue;
                    }
                    f.get_field(0, base, 0);
                    f.emit(I::I32Const(k as i32));
                    f.emit(I::I32Eq);
                    f.open(I::If(BlockType::Empty));
                    for (i, held) in owned {
                        let part = in_use(c, kind, held)?;
                        f.emit(I::LocalGet(0));
                        f.emit(I::RefCastNullable(HeapType::Concrete(body.ty)));
                        f.emit(I::StructGet {
                            struct_type_index: body.ty,
                            field_index: i,
                        });
                        f.emit(I::Call(part));
                    }
                    f.close();
                }
            }
            Lowered::Fn { .. } => return Err(format!("a {ty} holds no resource")),
        }
        Ok(())
    })
}

/// [`drop`] for a value of `ty` passed as an `anyref`, to keep in a list
/// of what is owed (see [`owe`]).
pub fn drop_any(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let drop = drop(c, ty)?;
    let val = c.val(ty);
    let ValType::Ref(r) = val else {
        return Err(format!("a {ty} is not a reference"));
    };
    let index = helper_typed(c, "drop_any", ty, rt::ty::drop_fn, |_, f| {
        f.emit(I::LocalGet(0));
        f.emit(I::RefCastNullable(r.heap_type));
        f.emit(I::Call(drop));
        Ok(())
    })?;
    c.m.declare(index);
    Ok(index)
}

/// [`helper`], of the function type `func_ty` (with one `anyref`
/// parameter).
fn helper_typed(
    c: &mut Compiler,
    kind: &'static str,
    ty: &Ty,
    func_ty: u32,
    make: impl FnOnce(&mut Compiler, &mut FnGen) -> Result<(), String>,
) -> Result<u32, String> {
    if let Some(&index) = c.helpers.get(&(kind, ty.clone())) {
        return Ok(index);
    }
    let index = c.m.add_func(func_ty);
    c.helpers.insert((kind, ty.clone()), index);
    let anyref = ValType::Ref(wasm_encoder::RefType::ANYREF);
    let mut f = FnGen::new(std::rc::Rc::new([]), vec![anyref], Ty::Nil, false);
    f.name = format!("{kind}<{ty}>");
    make(c, &mut f)?;
    f.define(c, index)?;
    Ok(index)
}

/// The two lists of what a program owes a drop to later: resources whose
/// owner is done with them, but which something still uses (dropped once
/// nothing does), and what globals held before they were given new values
/// (dropped when the program ends, or the call of a component's export).
/// Each is an array and a length, in globals.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owed {
    Unowned,
    Retired,
}

fn owed_globals(c: &mut Compiler, which: Owed) -> (u32, u32) {
    let globals = c.owed_globals();
    match which {
        Owed::Unowned => (globals[0], globals[1]),
        Owed::Retired => (globals[2], globals[3]),
    }
}

/// Add a value (an `anyref`) and the function dropping it to a list of
/// what is owed.
pub fn owe(c: &mut Compiler, which: Owed) -> u32 {
    let (arr, len) = owed_globals(c, which);
    let kind = match which {
        Owed::Unowned => "owe unowned",
        Owed::Retired => "owe retired",
    };
    push_owed(c, kind, arr, len)
}

/// Add a value (an `anyref`) and the function dropping it to the list in
/// the globals `arr` and `len`.
fn push_owed(c: &mut Compiler, kind: &'static str, arr: u32, len: u32) -> u32 {
    let anyref = ValType::Ref(wasm_encoder::RefType::ANYREF);
    let drop_fn = ValType::Ref(wasm_encoder::RefType {
        nullable: false,
        heap_type: HeapType::Concrete(rt::ty::drop_fn),
    });
    helper(c, kind, &Ty::Nil, vec![anyref, drop_fn], None, |_, f| {
        let grown = f.local(reference(rt::ty::owed_list));
        // Full (or not made yet): twice as big, and room for a few more.
        f.emit(I::GlobalGet(arr));
        f.emit(I::RefIsNull);
        f.open(I::If(BlockType::Result(ValType::I32)));
        f.emit(I::I32Const(1));
        f.emit(I::Else);
        f.emit(I::GlobalGet(len));
        f.emit(I::GlobalGet(arr));
        f.emit(I::ArrayLen);
        f.emit(I::I32GeU);
        f.close();
        f.open(I::If(BlockType::Empty));
        f.emit(I::GlobalGet(len));
        f.emit(I::I32Const(2));
        f.emit(I::I32Mul);
        f.emit(I::I32Const(4));
        f.emit(I::I32Add);
        f.emit(I::ArrayNewDefault(rt::ty::owed_list));
        f.emit(I::LocalSet(grown));
        f.emit(I::GlobalGet(arr));
        f.emit(I::RefIsNull);
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.emit(I::LocalGet(grown));
        f.emit(I::I32Const(0));
        f.emit(I::GlobalGet(arr));
        f.emit(I::I32Const(0));
        f.emit(I::GlobalGet(len));
        f.emit(I::ArrayCopy {
            array_type_index_dst: rt::ty::owed_list,
            array_type_index_src: rt::ty::owed_list,
        });
        f.close();
        f.emit(I::LocalGet(grown));
        f.emit(I::GlobalSet(arr));
        f.close();
        f.emit(I::GlobalGet(arr));
        f.emit(I::GlobalGet(len));
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(1));
        f.emit(I::StructNew(rt::ty::owed));
        f.emit(I::ArraySet(rt::ty::owed_list));
        f.emit(I::GlobalGet(len));
        f.emit(I::I32Const(1));
        f.emit(I::I32Add);
        f.emit(I::GlobalSet(len));
        Ok(())
    })
    .expect("a small helper compiles")
}

/// Drop what a list of what is owed holds, in order, as the interpreter
/// does. Returns the first failure's message (or null), for the caller to
/// throw.
pub fn settle(c: &mut Compiler, which: Owed) -> u32 {
    let (arr, len) = owed_globals(c, which);
    let kind = match which {
        Owed::Unowned => "settle unowned",
        Owed::Retired => "settle retired",
    };
    helper(
        c,
        kind,
        &Ty::Nil,
        vec![],
        Some(reference(rt::ty::bytes)),
        |c, f| {
            let first = f.local(reference(rt::ty::bytes));
            let i = f.local(ValType::I32);
            let end = f.local(ValType::I32);
            let owed = f.local(reference(rt::ty::owed));
            let items = f.local(reference(rt::ty::owed_list));
            // Taken off the list first: a drop may owe more.
            f.emit(I::GlobalGet(len));
            f.emit(I::LocalSet(end));
            f.emit(I::GlobalGet(arr));
            f.emit(I::LocalSet(items));
            f.emit(I::I32Const(0));
            f.emit(I::GlobalSet(len));
            f.emit(I::RefNull(HeapType::Concrete(rt::ty::owed_list)));
            f.emit(I::GlobalSet(arr));
            let done = f.open(I::Block(BlockType::Empty));
            let top = f.open(I::Loop(BlockType::Empty));
            f.emit(I::LocalGet(i));
            f.emit(I::LocalGet(end));
            f.emit(I::I32GeS);
            f.br_if(done);
            f.emit(I::LocalGet(items));
            f.emit(I::LocalGet(i));
            f.emit(I::ArrayGet(rt::ty::owed_list));
            f.emit(I::LocalSet(owed));
            f.emit(I::LocalGet(i));
            f.emit(I::I32Const(1));
            f.emit(I::I32Add);
            f.emit(I::LocalSet(i));
            f.guarded(c, first, |f| {
                for field_index in 0..2 {
                    f.emit(I::LocalGet(owed));
                    f.emit(I::StructGet {
                        struct_type_index: rt::ty::owed,
                        field_index,
                    });
                }
                f.emit(I::CallRef(rt::ty::drop_fn));
                Ok(())
            })?;
            f.br(top);
            f.close();
            f.close();
            f.emit(I::LocalGet(first));
            Ok(())
        },
    )
    .expect("a small helper compiles")
}
