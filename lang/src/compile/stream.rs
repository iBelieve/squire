//! Streams that Squire functions write, compiled. A function whose result
//! is a Stream and that yields (`crate::ast::writes_stream`) is three
//! functions:
//!
//! - its own, which only makes the Stream: the prelude's struct, around a
//!   `$writer` (`rt.wat`) that keeps the arguments;
//! - its body, a function that can suspend (see [`super::suspend`]), which
//!   takes the writer too. A `yield` puts the item in the writer and
//!   suspends, to resume when the reader asks for more;
//! - one of the type the runtime runs a writer with, which calls the body
//!   with the arguments.
//!
//! The body runs in the task that reads the Stream, as if called there,
//! but with frames of its own (`rt.wat`'s `$written`).

use super::func::FnGen;
use super::{Compiler, Lowered, reference, rt};
use crate::ast::{At, Expr};
use crate::types::Ty;
use wasm_encoder::{BlockType, HeapType, Instruction as I, ValType};

type Gen = Result<(), String>;

/// Fields of rt.wat's `$writer`.
const ARGS: u32 = 1;
const GIVEN: u32 = 2;
const STOPPED: u32 = 3;

/// The code of the function `index`, which writes the Stream it gives: its
/// definition is `def`, its parameters' types are `params`, its result's
/// is `ret`. `body` compiles its body, given what it is in.
pub(super) fn function(
    c: &mut Compiler,
    name: &str,
    index: u32,
    params: &[Ty],
    ret: &Ty,
    body: impl FnOnce(&mut Compiler, u32, Vec<ValType>, Ty) -> Gen,
) -> Gen {
    let Ty::Named(_, args) = ret else {
        return Err("a Stream's writer gives no Stream".into());
    };
    let ends = Ty::result(Ty::Nil, args[1].clone());
    let vals: Vec<ValType> = params.iter().map(|p| c.val(p)).collect();
    let writer = reference(rt::ty::writer);
    let kept = c.frame_type(vals.clone());

    let mut with_writer = vals.clone();
    with_writer.push(writer);
    let ends_val = c.val(&ends);
    let body_ty = c.m.func_type(with_writer.clone(), vec![ends_val]);
    let written = c.m.add_func(body_ty);
    body(c, written, with_writer, ends)?;

    let run = c.m.add_func(rt::ty::writer_fn);
    c.m.declare(run);
    let mut f = FnGen::new(std::rc::Rc::new([]), vec![writer], Ty::Nil, false);
    f.name = format!("{name}.run");
    let arguments = f.local(reference(kept));
    f.emit(I::LocalGet(0));
    f.emit(I::StructGet {
        struct_type_index: rt::ty::writer,
        field_index: ARGS,
    });
    f.emit(I::RefCastNullable(HeapType::Concrete(kept)));
    f.emit(I::LocalSet(arguments));
    // Resuming, they are the body's to restore: these go in again, unused.
    for i in 0..vals.len() {
        f.emit(I::LocalGet(arguments));
        f.emit(I::StructGet {
            struct_type_index: kept,
            field_index: i as u32,
        });
    }
    f.emit(I::LocalGet(0));
    f.emit(I::Call(written));
    let outcome = f.local(ends_val);
    f.emit(I::LocalSet(outcome));
    f.emit(I::GlobalGet(rt::global::mode));
    f.emit(I::I32Eqz);
    f.open(I::If(BlockType::Empty));
    f.emit(I::LocalGet(0));
    f.emit(I::LocalGet(outcome));
    f.emit(I::StructSet {
        struct_type_index: rt::ty::writer,
        field_index: GIVEN,
    });
    f.close();
    f.define(c, run)?;

    let Lowered::Record { ty: stream, .. } = c.lower(ret) else {
        return Err("a Stream is a struct".into());
    };
    let mut f = FnGen::new(std::rc::Rc::new([]), vals.clone(), Ty::Nil, false);
    f.name = name.to_string();
    f.emit(I::RefFunc(run));
    for i in 0..vals.len() {
        f.emit(I::LocalGet(i as u32));
    }
    f.emit(I::StructNew(kept));
    f.emit(I::Call(rt::func::writer_new));
    // It has not ended.
    f.emit(I::I32Const(0));
    f.emit(I::StructNew(stream));
    f.define(c, index)
}

impl FnGen {
    /// Whether the code being compiled is a Stream's writer's own, not an
    /// Iter's or another function's compiled into it.
    pub(super) fn is_writers(&self) -> bool {
        self.writer.is_some() && self.in_own_code()
    }

    /// Push what the writer whose code this is ends with, if not with an
    /// error: an Ok.
    pub(super) fn ended_well(&mut self, c: &mut Compiler) -> Gen {
        let ret = self.ret_ty();
        let Lowered::Enum { cases, .. } = c.lower(&ret) else {
            return Err("a writer ends with a Result".into());
        };
        let ok = cases[0].1.as_ref().ok_or("Ok holds a value")?.ty;
        // The first case, holding nil.
        self.emit(I::I32Const(0));
        self.emit(I::I32Const(0));
        self.emit(I::StructNew(ok));
        Ok(())
    }

    /// Return, as a writer, if its reader left.
    pub(super) fn leave_if_stopped(&mut self, c: &mut Compiler, writer: u32) -> Gen {
        self.emit(I::LocalGet(writer));
        self.emit(I::StructGet {
            struct_type_index: rt::ty::writer,
            field_index: STOPPED,
        });
        self.open(I::If(BlockType::Empty));
        self.ended_well(c)?;
        self.leave(c)?;
        self.close();
        Ok(())
    }

    /// `yield value`, in a Stream's writer.
    pub(super) fn yield_part(&mut self, c: &mut Compiler, value: &At<Expr>) -> Gen {
        let writer = self.writer.ok_or("yield outside a Stream's writer")?;
        let ty = self.ty(value);
        self.take(c, value)?;
        let val = c.val(&ty);
        let item = self.local(val);
        self.emit(I::LocalSet(item));
        self.emit(I::LocalGet(writer));
        self.emit(I::LocalGet(item));
        if !matches!(val, ValType::Ref(_)) {
            let boxed = c.box_type(val);
            self.emit(I::StructNew(boxed));
        }
        self.emit(I::Call(rt::func::give));
        self.suspended(c, &Default::default())?;
        self.leave_if_stopped(c, writer)?;
        self.emit(I::I32Const(0));
        Ok(())
    }
}

/// `__written(writer)`.
pub fn written(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::written));
    Ok(())
}

/// `__stop(writer)`.
pub fn stop(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::stop_writer));
    f.emit(I::I32Const(0));
    Ok(())
}

/// `__item(writer)` and `__outcome(writer)`: what it gave last, of type
/// `ret`.
pub fn given(f: &mut FnGen, c: &mut Compiler, _: &[Ty], ret: &Ty) -> Gen {
    f.emit(I::Call(rt::func::given));
    unbox(f, c, ret);
    Ok(())
}

/// The value of type `ret` that the `anyref` on the stack is, or is a box of.
pub(super) fn unbox(f: &mut FnGen, c: &mut Compiler, ret: &Ty) {
    match c.val(ret) {
        ValType::Ref(r) => f.emit(I::RefCastNullable(r.heap_type)),
        val => {
            let boxed = c.box_type(val);
            f.emit(I::RefCastNullable(HeapType::Concrete(boxed)));
            f.emit(I::StructGet {
                struct_type_index: boxed,
                field_index: 0,
            });
        }
    }
}
