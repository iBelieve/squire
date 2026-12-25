//! The value of a `const`, which the build worked out
//! ([`crate::comptime`]): code that makes it as it is, with no call. A list
//! of numbers, and Bytes, are copied from the program's data in one go.

use super::*;
use crate::value::Value;

/// The most items one `array.new_fixed` takes: a longer list is made
/// empty, then set item by item.
const FIXED: usize = 1000;

impl FnGen {
    /// Leave `value`, of type `ty`, on the stack.
    pub(in crate::compile) fn constant_value(&mut self, c: &mut Compiler, value: &Value, ty: &Ty) -> Gen {
        match (value, ty) {
            (Value::Nil, _) => self.emit(I::I32Const(0)),
            (Value::Bool(b), _) => self.emit(I::I32Const(i32::from(*b))),
            (Value::Int(n), _) => self.emit(I::I64Const(*n)),
            (Value::Sized(width, bits), _) => self.emit(I::I64Const(ints::repr(width.value(*bits)))),
            (Value::Float(x), _) => self.emit(I::F64Const((*x).into())),
            (Value::Char(ch), _) => self.emit(I::I32Const(*ch as i32)),
            (Value::Str(s), _) => self.text(c, s),
            (Value::Bytes(bytes), _) => {
                let bytes = bytes.borrow().clone();
                self.emit(I::I32Const(bytes.len() as i32));
                self.data(c, &bytes, rt::ty::bytes, bytes.len());
                // Shared with the program's data: the first change copies it.
                self.emit(I::I32Const(1));
                self.emit(I::StructNew(rt::ty::buf));
            }
            (Value::List(list), Ty::List(item_ty)) => {
                let Lowered::List { list: st, array } = c.lower(ty) else {
                    return Err(format!("a {ty} is not a list"));
                };
                let items = list.items.borrow().clone();
                self.emit(I::I32Const(items.len() as i32));
                match numbers(&items, item_ty) {
                    _ if items.is_empty() => {
                        self.emit(I::I32Const(4));
                        self.emit(I::ArrayNewDefault(array));
                    }
                    Some(bytes) => self.data(c, &bytes, array, items.len()),
                    None if items.len() <= FIXED => {
                        for item in items.iter() {
                            self.constant_value(c, item, item_ty)?;
                            self.stored(item_ty);
                        }
                        self.emit(I::ArrayNewFixed {
                            array_type_index: array,
                            array_size: items.len() as u32,
                        });
                    }
                    None => {
                        let made = self.local(reference(array));
                        self.emit(I::I32Const(items.len() as i32));
                        self.emit(I::ArrayNewDefault(array));
                        self.emit(I::LocalSet(made));
                        for (i, item) in items.iter().enumerate() {
                            self.emit(I::LocalGet(made));
                            self.emit(I::I32Const(i as i32));
                            self.constant_value(c, item, item_ty)?;
                            self.stored(item_ty);
                            self.emit(I::ArraySet(array));
                        }
                        self.emit(I::LocalGet(made));
                    }
                }
                // No loop is walking it.
                self.emit(I::I32Const(0));
                self.emit(I::StructNew(st));
            }
            (Value::Tuple(tuple), _) => {
                let Lowered::Record { ty: st, fields } = c.lower(ty) else {
                    return Err(format!("a {ty} is not a tuple"));
                };
                for (part, (_, part_ty)) in tuple.parts.iter().zip(&fields) {
                    self.constant_value(c, part, part_ty)?;
                }
                self.emit(I::StructNew(st));
            }
            (Value::Record(record), _) => {
                let Lowered::Record { ty: st, fields } = c.lower(ty) else {
                    return Err(format!("a {ty} is not a record"));
                };
                self.fields(c, &record.fields, &fields)?;
                self.emit(I::StructNew(st));
            }
            (Value::Case(name, held), _) => {
                let Lowered::Enum { base, cases } = c.lower(ty) else {
                    return Err(format!("{name} is not a case of a {ty}"));
                };
                let own = name.rsplit('.').next().unwrap_or(name);
                let tag = cases
                    .iter()
                    .position(|(n, _)| **n == *own)
                    .ok_or_else(|| format!("{ty} has no case {own}"))?;
                match (&cases[tag].1, held) {
                    (None, _) => {
                        let value = c.constant_case(base, base, tag as i32, Constant::Nothing);
                        self.emit(I::GlobalGet(value));
                    }
                    (Some(body), Some(held)) => {
                        self.emit(I::I32Const(tag as i32));
                        match (&body.holds, held.fields()) {
                            (Holds::Fields(fields), Some(record)) => {
                                self.fields(c, &record.fields, fields)?
                            }
                            (Holds::One(one), None) => self.constant_value(c, held.value(), one)?,
                            _ => return Err(format!("{name} holds the wrong values")),
                        }
                        self.emit(I::StructNew(body.ty));
                    }
                    (Some(_), None) => return Err(format!("{name} holds nothing")),
                }
            }
            _ => {
                return Err(format!(
                    "a const of type {ty} is not data a program can be built with"
                ));
            }
        }
        Ok(())
    }

    /// The values of `fields` in the order of `order`, the type's.
    fn fields(&mut self, c: &mut Compiler, fields: &[(Rc<str>, Value)], order: &[(Rc<str>, Ty)]) -> Gen {
        for (name, ty) in order {
            let value = fields
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v)
                .ok_or_else(|| format!("the const has no value for {name}"))?;
            self.constant_value(c, value, ty)?;
        }
        Ok(())
    }

    /// An array of type `array`, of `len` items, copied from `bytes` in the
    /// program's data.
    pub(super) fn data(&mut self, c: &mut Compiler, bytes: &[u8], array: u32, len: usize) {
        let (_, at, _) = c.m.text(bytes);
        self.emit(I::I32Const(at as i32));
        self.emit(I::I32Const(len as i32));
        self.emit(I::ArrayNewData {
            array_type_index: array,
            array_data_index: rt::count::datas,
        });
    }
}

/// The items of a list literal, `[1, 2, 3]`, as its array holds them, if
/// each is a number literal: such a list is copied from the program's
/// data in one go, rather than made item by item.
pub(super) fn literal_numbers(items: &[At<Expr>], item: &Ty) -> Option<Vec<u8>> {
    let values: Option<Vec<Value>> = items
        .iter()
        .map(|e| match &e.node {
            Expr::Int(n, _) => Some(Value::Int(ints::repr(*n))),
            Expr::Unary(UnOp::Neg, inner) => match &inner.node {
                Expr::Int(n, _) => Some(Value::Int(ints::repr(-*n))),
                Expr::Float(x) => Some(Value::Float(-*x)),
                _ => None,
            },
            Expr::Float(x) => Some(Value::Float(*x)),
            Expr::Char(ch, _) if matches!(item, Ty::Char) => Some(Value::Char(*ch)),
            Expr::Char(ch, _) => Some(Value::Int(*ch as i64)),
            _ => None,
        })
        .collect();
    numbers(&values?, item)
}

/// The items of a list of numbers, as its array holds them (little-endian),
/// or None for a list of anything else.
fn numbers(items: &[Value], item: &Ty) -> Option<Vec<u8>> {
    let size = match item.open() {
        Ty::Sized(width) => (width.bits() / 8) as usize,
        Ty::Int | Ty::Float => 8,
        Ty::Char => 4,
        _ => return None,
    };
    let mut bytes = Vec::with_capacity(items.len() * size);
    for value in items {
        let bits = match value {
            Value::Int(n) => *n as u64,
            Value::Sized(_, bits) => *bits,
            Value::Float(x) => x.to_bits(),
            Value::Char(ch) => *ch as u64,
            _ => return None,
        };
        bytes.extend_from_slice(&bits.to_le_bytes()[..size]);
    }
    Some(bytes)
}
