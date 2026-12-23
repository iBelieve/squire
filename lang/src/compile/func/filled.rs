//! Lists of equal items: `[x].repeat(n)`, for any `x` and `n`, makes the
//! list's array in one instruction, where the prelude's `List.repeat` would
//! make a list with one item and double it.

use super::helpers::{MAX_LEN, helper, items_copied, list_parts, second_name};
use super::iter::in_prelude;
use super::*;

impl FnGen {
    /// The call of `name` on `receiver` with `args`, if it is
    /// `[x].repeat(n)`. Whether it was.
    pub(super) fn filled(
        &mut self,
        c: &mut Compiler,
        name: &str,
        receiver: &At<Expr>,
        args: &[&At<Expr>],
    ) -> Result<bool, String> {
        let (Expr::List(items, _), [n]) = (&receiver.node, args) else {
            return Ok(false);
        };
        let [item] = &items[..] else {
            return Ok(false);
        };
        if name != "List.repeat"
            || !in_prelude(c, name)
            || self.has_sites(c, receiver)
            || self.has_sites(c, n)
        {
            return Ok(false);
        }
        let ty = self.ty(c, receiver);
        let Ty::List(item_ty) = &ty else {
            return Err("a list of a type that is not a list".into());
        };
        let known = self
            .known_int(c, n)
            .filter(|n| (0..=i64::from(MAX_LEN)).contains(n));
        match known {
            Some(n) if second_name(c, item_ty)?.is_none() => {
                let n = n as i32;
                let (list, array, _) = list_parts(c, &ty);
                self.emit(I::I32Const(n));
                if matches!(item.node, Expr::Int(0, _) | Expr::Bool(false)) {
                    self.emit(I::I32Const(n));
                    self.emit(I::ArrayNewDefault(array));
                } else {
                    self.take(c, item)?;
                    self.stored(item_ty);
                    self.emit(I::I32Const(n));
                    self.emit(I::ArrayNew(array));
                }
                // No loop is walking it yet.
                self.emit(I::I32Const(0));
                self.emit(I::StructNew(list));
            }
            _ => {
                self.take(c, item)?;
                self.expr(c, n)?;
                let fill = list_filled(c, &ty)?;
                self.emit(I::Call(fill));
            }
        }
        Ok(true)
    }
}

/// `[x].repeat(n)`: a function from `x` and `n`.
fn list_filled(c: &mut Compiler, ty: &Ty) -> Result<u32, String> {
    let Ty::List(item_ty) = ty else {
        return Err("not a list".into());
    };
    let (list, array, item) = list_parts(c, ty);
    let params = vec![item, ValType::I64];
    helper(c, "filled", ty, params, Some(reference(list)), |c, f| {
        f.emit(I::LocalGet(1));
        f.emit(I::I64Const(MAX_LEN.into()));
        // As unsigned, a negative number is past it too.
        f.emit(I::I64GtU);
        f.open(I::If(BlockType::Result(reference(list))));
        // The prelude's own function gives the error.
        f.emit(I::I32Const(1));
        f.emit(I::LocalGet(0));
        f.stored(item_ty);
        f.emit(I::ArrayNewFixed {
            array_type_index: array,
            array_size: 1,
        });
        f.emit(I::I32Const(0));
        f.emit(I::StructNew(list));
        f.emit(I::LocalGet(1));
        let repeat = c.instance(&"List.repeat".into(), vec![(**item_ty).clone()], vec![])?;
        f.emit(I::Call(repeat));
        f.emit(I::Else);
        let n = f.local(ValType::I32);
        let new = f.local(reference(array));
        f.emit(I::LocalGet(1));
        f.emit(I::I32WrapI64);
        f.emit(I::LocalSet(n));
        f.emit(I::LocalGet(0));
        f.stored(item_ty);
        f.emit(I::LocalGet(n));
        f.emit(I::ArrayNew(array));
        f.emit(I::LocalSet(new));
        // Each list in it is a list of its own.
        items_copied(c, f, n, array, new, item_ty)?;
        f.emit(I::LocalGet(n));
        f.emit(I::LocalGet(new));
        f.emit(I::I32Const(0));
        f.emit(I::StructNew(list));
        f.close();
        Ok(())
    })
}
