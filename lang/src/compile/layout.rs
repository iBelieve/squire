//! How the fields of records, objects, tuples and enum cases are kept.
//!
//! In code, a small integer (`U8` to `S32`) is an `i64` and a Bool an
//! `i32`, but a field takes only the room its type needs, and the fields
//! go in an order that leaves no gaps between them. So a struct's fields
//! have two sets of indices: the compiler's code names a field by its place
//! in the type (after the tag, in an enum's case) and handles values as
//! they are in code; [`pack`], the last step of generating a function,
//! turns that into the struct's real fields. Nothing else knows of the
//! difference, but constant expressions, which make only cases that hold
//! nothing or nil.

use crate::types::{Ty, Width};
use std::collections::HashMap;
use wasm_encoder::{FieldType, Instruction as I, StorageType, ValType};

/// Where a struct's first field is, from a multiple of 8 bytes: the copying
/// collector of Squire's Wasmtime puts 12 bytes before it. Only how well
/// fields fit depends on it.
const START: u32 = 4;

/// How a field is kept, if not as its value is in code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kept {
    /// As in code.
    AsIs,
    /// An `i32` that is 0 to 255 in code: a Bool, a nil, a small tag.
    Byte,
    /// An integer of this width (under 64 bits), an `i64` in code.
    Int(Width),
}

/// A field, as the compiler lists them.
#[derive(Clone, Copy)]
pub struct Field {
    /// Its type in code.
    val: ValType,
    kept: Kept,
    mutable: bool,
}

impl Field {
    /// A field for a value of type `ty`, which is a `val` in code.
    pub fn new(ty: &Ty, val: ValType, mutable: bool) -> Field {
        let kept = match ty.open() {
            Ty::Nil | Ty::Bool => Kept::Byte,
            Ty::Sized(width) if width.bits() < 64 => Kept::Int(*width),
            _ => Kept::AsIs,
        };
        Field { val, kept, mutable }
    }

    /// The tag of an enum with this many cases.
    pub fn tag(cases: usize) -> Field {
        Field {
            val: ValType::I32,
            kept: if cases <= 256 { Kept::Byte } else { Kept::AsIs },
            mutable: false,
        }
    }

    fn stored(self) -> FieldType {
        let element_type = match self.kept {
            Kept::AsIs => StorageType::Val(self.val),
            Kept::Byte => StorageType::I8,
            Kept::Int(width) => match width.bits() {
                8 => StorageType::I8,
                16 => StorageType::I16,
                _ => StorageType::Val(ValType::I32),
            },
        };
        FieldType {
            element_type,
            mutable: self.mutable,
        }
    }

    fn size(self) -> u32 {
        match self.stored().element_type {
            StorageType::I8 => 1,
            StorageType::I16 => 2,
            StorageType::Val(ValType::I64 | ValType::F64) => 8,
            StorageType::Val(ValType::V128) => 16,
            // References too.
            StorageType::Val(_) => 4,
        }
    }
}

/// A struct's fields, and where each is.
pub struct Layout {
    fields: Vec<Field>,
    /// Each field's index in the struct.
    at: Vec<u32>,
}

impl Layout {
    /// A layout of `fields`, the first `fixed` of them (an enum's tag)
    /// staying first.
    ///
    /// References come before numbers: Wasmtime's collector finds those
    /// among an object's first 92 bytes faster. Then, each place takes the
    /// largest field that needs no gap before it.
    pub fn new(fields: Vec<Field>, fixed: usize) -> Layout {
        let mut order: Vec<usize> = (0..fixed).collect();
        let mut end = START + fields[..fixed].iter().map(|f| f.size()).sum::<u32>();
        let mut left: Vec<usize> = (fixed..fields.len()).collect();
        left.sort_by_key(|&i| {
            let field = fields[i];
            (
                !matches!(field.val, ValType::Ref(_)),
                std::cmp::Reverse(field.size()),
            )
        });
        while !left.is_empty() {
            match left.iter().position(|&i| end.is_multiple_of(fields[i].size())) {
                Some(next) => {
                    let i = left.remove(next);
                    end += fields[i].size();
                    order.push(i);
                }
                // A gap.
                None => end += 1,
            }
        }
        let mut at = vec![0; fields.len()];
        for (place, i) in (0..).zip(order) {
            at[i] = place;
        }
        Layout { fields, at }
    }

    /// The struct's fields, in its order.
    pub fn stored(&self) -> Vec<FieldType> {
        self.order()
            .into_iter()
            .map(|i| self.fields[i].stored())
            .collect()
    }

    /// The index in the struct of the field the compiler lists as `field`.
    pub fn at(&self, field: usize) -> u32 {
        self.at[field]
    }

    /// The fields, in the struct's order.
    fn order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.at.len()).collect();
        order.sort_by_key(|&i| self.at[i]);
        order
    }

    /// Whether the struct's fields are just as code lists and handles them.
    fn plain(&self) -> bool {
        (0..).zip(&self.at).all(|(i, &at)| i == at)
            && self.fields.iter().all(|f| !matches!(f.kept, Kept::Int(_)))
    }
}

/// `code`, with what it does to the structs of `layouts` as those are kept.
/// `locals` are the types of the function's locals (its parameters first),
/// to which this adds those it needs.
pub fn pack(
    code: Vec<I<'static>>,
    layouts: &HashMap<u32, Layout>,
    locals: &mut Vec<ValType>,
) -> Vec<I<'static>> {
    let mut out = Vec::with_capacity(code.len());
    let mut held = Held {
        first: locals.len(),
        locals,
    };
    for i in code {
        match i {
            I::StructGet {
                struct_type_index,
                field_index,
            } if let Some(layout) = layouts.get(&struct_type_index) => {
                let field_index = field_index as usize;
                let (kept, field_index) = (layout.fields[field_index].kept, layout.at[field_index]);
                let as_is = I::StructGet {
                    struct_type_index,
                    field_index,
                };
                let zeros = I::StructGetU {
                    struct_type_index,
                    field_index,
                };
                let signs = I::StructGetS {
                    struct_type_index,
                    field_index,
                };
                match kept {
                    Kept::AsIs => out.push(as_is),
                    Kept::Byte => out.push(zeros),
                    Kept::Int(width) => out.extend(match (width.bits(), width.signed()) {
                        (32, true) => [as_is, I::I64ExtendI32S],
                        (32, false) => [as_is, I::I64ExtendI32U],
                        (_, true) => [signs, I::I64ExtendI32S],
                        (_, false) => [zeros, I::I64ExtendI32U],
                    }),
                }
            }
            I::StructSet {
                struct_type_index,
                field_index,
            } if let Some(layout) = layouts.get(&struct_type_index) => {
                if let Kept::Int(_) = layout.fields[field_index as usize].kept {
                    out.push(I::I32WrapI64);
                }
                out.push(I::StructSet {
                    struct_type_index,
                    field_index: layout.at[field_index as usize],
                });
            }
            I::StructNew(ty) if let Some(layout) = layouts.get(&ty) => {
                if !layout.plain() {
                    held.reorder(layout, &mut out);
                }
                out.push(I::StructNew(ty));
            }
            i => out.push(i),
        }
    }
    out
}

/// The locals that hold a struct's fields on their way into it: each new
/// struct uses the same ones.
struct Held<'a> {
    locals: &'a mut Vec<ValType>,
    /// The first of them, among the function's locals.
    first: usize,
}

impl Held<'_> {
    /// Turn the values on the stack, a struct's fields as code lists and
    /// handles them, into the struct's own.
    fn reorder(&mut self, layout: &Layout, out: &mut Vec<I<'static>>) {
        let order = layout.order();
        let wrap = |i: usize, out: &mut Vec<I<'static>>| {
            if let Kept::Int(_) = layout.fields[i].kept {
                out.push(I::I32WrapI64);
            }
        };
        // The fields before the first that moves or is not as in code
        // stay on the stack.
        let same = (0..order.len())
            .take_while(|&i| order[i] == i && !matches!(layout.fields[i].kept, Kept::Int(_)))
            .count();
        // Only the last changes, and it is on top of the stack.
        if same + 1 == order.len() {
            return wrap(same, out);
        }
        let mut taken = vec![false; self.locals.len() - self.first];
        let mut local_of = vec![0; order.len()];
        for i in (same..order.len()).rev() {
            let val = layout.fields[i].val;
            let free = (0..taken.len()).find(|&l| !taken[l] && self.locals[self.first + l] == val);
            let l = free.unwrap_or_else(|| {
                self.locals.push(val);
                taken.push(false);
                taken.len() - 1
            });
            taken[l] = true;
            local_of[i] = (self.first + l) as u32;
            out.push(I::LocalSet(local_of[i]));
        }
        for &i in &order[same..] {
            out.push(I::LocalGet(local_of[i]));
            wrap(i, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(ty: &Ty) -> Field {
        let val = match ty {
            Ty::Nil | Ty::Bool | Ty::Char => ValType::I32,
            Ty::Str => super::super::reference(super::super::rt::ty::bytes),
            _ => ValType::I64,
        };
        Field::new(ty, val, false)
    }

    /// How many bytes the fields take, as an engine lays them out: each at
    /// a multiple of its size.
    fn size(layout: &Layout) -> u32 {
        layout.order().into_iter().fold(START, |end, i| {
            let size = layout.fields[i].size();
            end.next_multiple_of(size) + size
        }) - START
    }

    #[test]
    fn fields_leave_no_gaps() {
        let (u8, s16) = (Ty::Sized(Width::U8), Ty::Sized(Width::S16));
        let types = [Ty::Bool, Ty::Int, u8, Ty::Str, s16, Ty::Char];
        let layout = Layout::new(types.iter().map(field).collect(), 0);
        // Str, Int, Char, S16, then the bytes.
        assert_eq!(layout.at, [4, 1, 5, 0, 3, 2]);
        assert_eq!(size(&layout), 4 + 4 + 8 + 2 + 1 + 1);
    }

    #[test]
    fn a_tag_stays_first() {
        let mut fields = vec![Field::tag(3)];
        fields.extend([Ty::Int, Ty::Str, Ty::Bool].iter().map(field));
        let layout = Layout::new(fields, 1);
        assert_eq!(layout.at, [0, 3, 2, 1]);
        // The tag and the Bool, 2 bytes empty, Str, 4 empty, Int.
        assert_eq!(size(&layout), 20);
        assert!(Field::tag(256).size() == 1 && Field::tag(257).size() == 4);
    }
}
