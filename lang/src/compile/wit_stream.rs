//! Streams that cross a component's boundary, compiled: how a Squire
//! `Stream<Bytes, E>` becomes a `tuple<stream<u8>, future<result<_, E>>>`
//! of the component model's, and the other way round.
//!
//! Most of it is Squire code, which the preamble has
//! ([`Descriptor::preamble`](crate::module::Descriptor::preamble)): one
//! function reads a stream that comes in, as the writer of the Stream the
//! file gets, and one writes a stream that goes out, reading the file's.
//! That one is a task of the call that gave the stream away, which goes on
//! after its result is given (`rt.wat`'s `$spawn`).
//!
//! Here is what those call ([`StreamCall`]), with the component model's
//! functions for it. A read or write that is not done at once suspends the
//! task, as a call of an async import does, until the event that says how
//! it went.

use super::func::FnGen;
use super::wit::{self, Glue};
use super::{Compiler, reference, rt};
use crate::abi::{AbiType, Core};
use crate::module::{MAX_PART, StreamCall, StreamNames};
use crate::types::Ty;
use std::rc::Rc;
use wasm_encoder::{BlockType, HeapType, Instruction as I, ValType};

type Gen = Result<(), String>;

/// What makes and takes the streams of one kind.
pub(in crate::compile) struct Kind {
    /// The function that makes the file's Stream of the handles of one that
    /// comes in: `(i64, i64) -> Stream`.
    pub lift: u32,
    /// The one that starts to write the file's Stream to the component
    /// model's, and gives what the other side reads: the stream's handle,
    /// and above its 32 bits the future's.
    pub lower: u32,
    model: Model,
}

/// The component model's functions, which the module imports.
struct Model {
    new: u32,
    read: u32,
    write: u32,
    drop_read: u32,
    drop_write: u32,
    new_end: u32,
    read_end: u32,
    write_end: u32,
    drop_read_end: u32,
    drop_write_end: u32,
    /// What stops each of `read`, `write`, `read_end` and `write_end`, if tasks
    /// can stop.
    cancels: [Option<u32>; 4],
}

impl Kind {
    /// Room for one whose functions come later ([`Glue::define_stream`]).
    pub fn new(c: &mut Compiler, names: &StreamNames, stream: &Ty) -> Kind {
        let starts = c.starts;
        let mut import = |name: String, params: &[Core], results: &[Core]| {
            wit::import(c, &names.module, name, params, results)
        };
        let (func, s, e) = (&names.func, names.stream, names.future);
        let (one, two, three) = ([Core::I32], [Core::I32; 2], [Core::I32; 3]);
        let model = Model {
            new: import(format!("[stream-new-{s}]{func}"), &[], &[Core::I64]),
            read: import(format!("[async-lower][stream-read-{s}]{func}"), &three, &one),
            write: import(format!("[async-lower][stream-write-{s}]{func}"), &three, &one),
            drop_read: import(format!("[stream-drop-readable-{s}]{func}"), &one, &[]),
            drop_write: import(format!("[stream-drop-writable-{s}]{func}"), &one, &[]),
            new_end: import(format!("[future-new-{e}]{func}"), &[], &[Core::I64]),
            read_end: import(format!("[async-lower][future-read-{e}]{func}"), &two, &one),
            write_end: import(format!("[async-lower][future-write-{e}]{func}"), &two, &one),
            drop_read_end: import(format!("[future-drop-readable-{e}]{func}"), &one, &[]),
            drop_write_end: import(format!("[future-drop-writable-{e}]{func}"), &one, &[]),
            cancels: [
                format!("[stream-cancel-read-{s}]{func}"),
                format!("[stream-cancel-write-{s}]{func}"),
                format!("[future-cancel-read-{e}]{func}"),
                format!("[future-cancel-write-{e}]{func}"),
            ]
            .map(|name| starts.then(|| import(name, &one, &one))),
        };
        let val = c.val(stream);
        let lift = c.m.func_type(vec![ValType::I64; 2], vec![val]);
        let lower = c.m.func_type(vec![val], vec![ValType::I64]);
        Kind {
            lift: c.m.add_func(lift),
            lower: c.m.add_func(lower),
            model,
        }
    }
}

/// Push the handle in the `i64` local `at`, a U32 of the file's.
fn handle(f: &mut FnGen, at: u32) {
    f.emit(I::LocalGet(at));
    f.emit(I::I32WrapI64);
}

impl Glue<'_> {
    /// The parameters and result of `call`, for streams of kind `k`.
    pub fn stream_call_type(&self, k: usize, call: StreamCall) -> (Vec<Ty>, Ty) {
        let u32 = || self.desc.squire_type(&AbiType::U32);
        let how = || self.desc.squire_type(&self.ending(k));
        match call {
            StreamCall::Read => (vec![u32()], Ty::Bytes),
            StreamCall::Write => (vec![u32(), Ty::Bytes], u32()),
            StreamCall::Copied => (vec![], u32()),
            StreamCall::ReadEnd => (vec![u32()], how()),
            StreamCall::WriteEnd => (vec![u32(), how()], Ty::Nil),
            StreamCall::DropRead => (vec![u32(), u32()], Ty::Nil),
            StreamCall::DropWrite | StreamCall::DropWriteEnd => (vec![u32()], Ty::Nil),
        }
    }

    /// What the future of a stream of kind `k` gives.
    fn ending(&self, k: usize) -> AbiType {
        AbiType::Result(None, self.desc.streams[k].clone().map(Box::new))
    }

    /// Define the function `index` that the preamble's `__host` calls for
    /// `call`, for streams of kind `k`.
    pub fn stream_call(&self, c: &mut Compiler, k: usize, call: StreamCall, index: u32) -> Gen {
        let (params, ret) = self.stream_call_type(k, call);
        let params: Vec<ValType> = params.iter().map(|t| c.val(t)).collect();
        let mut f = FnGen::new(Rc::new([]), params, Ty::Nil, false);
        let model = &self.streams[k].model;
        match call {
            StreamCall::Read => {
                let region = self.copy(c, &mut f, &ret, (model.read, model.cancels[0]), |_, f| {
                    f.emit(I::I32Const(MAX_PART as i32));
                    f.emit(I::Call(rt::func::alloc));
                    f.emit(I::I32Const(MAX_PART as i32));
                    Ok(())
                })?;
                f.emit(I::LocalGet(region));
                f.emit(I::Call(rt::func::part_read));
                f.emit(I::LocalGet(region));
                f.emit(I::Call(rt::func::region_free));
            }
            StreamCall::Write => {
                let region = self.copy(c, &mut f, &ret, (model.write, model.cancels[1]), |_, f| {
                    f.emit(I::LocalGet(1));
                    f.emit(I::Call(rt::func::bytes_to_mem));
                    f.emit(I::LocalGet(1));
                    f.emit(I::StructGet {
                        struct_type_index: rt::ty::buf,
                        field_index: 0,
                    });
                    Ok(())
                })?;
                f.emit(I::LocalGet(region));
                f.emit(I::Call(rt::func::region_free));
                f.emit(I::GlobalGet(rt::global::copied));
                f.emit(I::I64ExtendI32U);
            }
            StreamCall::Copied => {
                f.emit(I::GlobalGet(rt::global::copied));
                f.emit(I::I64ExtendI32U);
            }
            StreamCall::ReadEnd => {
                let ty = self.ending(k);
                let (size, _) = self.abi().layout(&ty);
                let region = self.copy(c, &mut f, &ret, (model.read_end, model.cancels[2]), |_, f| {
                    f.emit(I::I32Const(size as i32));
                    f.emit(I::Call(rt::func::alloc));
                    Ok(())
                })?;
                self.load(c, &mut f, &ty, region, 0)?;
                f.emit(I::LocalGet(region));
                f.emit(I::Call(rt::func::region_free));
            }
            StreamCall::WriteEnd => {
                let ty = self.ending(k);
                let layout = self.abi().layout(&ty);
                let region = self.copy(c, &mut f, &ret, (model.write_end, model.cancels[3]), |c, f| {
                    let ptr = self.room(f, layout);
                    self.store(c, f, &ty, 1, ptr, 0)?;
                    f.emit(I::LocalGet(ptr));
                    Ok(())
                })?;
                f.emit(I::LocalGet(region));
                f.emit(I::Call(rt::func::region_free));
                f.emit(I::I32Const(0));
            }
            StreamCall::DropRead => {
                handle(&mut f, 0);
                f.emit(I::Call(model.drop_read));
                handle(&mut f, 1);
                f.emit(I::Call(model.drop_read_end));
                f.emit(I::I32Const(0));
            }
            StreamCall::DropWrite | StreamCall::DropWriteEnd => {
                handle(&mut f, 0);
                f.emit(I::Call(match call {
                    StreamCall::DropWrite => model.drop_write,
                    _ => model.drop_write_end,
                }));
                f.emit(I::I32Const(0));
            }
        }
        f.define(c, index)
    }

    /// Read from or write to the handle that is the first parameter, with
    /// the component model's function `with`, which `cancel` stops. `memory` pushes where, in the
    /// open region, and for a stream, how much.
    /// If it is not done at once, the task suspends, and the function runs
    /// again as it resumes. After this, it is done; gives a local that holds
    /// the region, as `rt/fmt.rs` names it: the address of its last buffer.
    fn copy(
        &self,
        c: &mut Compiler,
        f: &mut FnGen,
        ret: &Ty,
        (with, cancel): (u32, Option<u32>),
        memory: impl FnOnce(&mut Compiler, &mut FnGen) -> Gen,
    ) -> Result<u32, String> {
        let region = f.local(ValType::I32);
        f.emit(I::GlobalGet(rt::global::mode));
        f.emit(I::I32Const(super::suspend::REWINDING));
        f.emit(I::I32Eq);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Call(rt::func::copy_resumed));
        f.emit(I::LocalSet(region));
        if let Some(cancel) = cancel {
            // The task is to stop, and with it this, unless it is done.
            f.emit(I::GlobalGet(rt::global::mode));
            f.open(I::If(BlockType::Empty));
            f.emit(I::Call(rt::func::leave_copy));
            f.open(I::If(BlockType::Empty));
            handle(f, 0);
            f.emit(I::Call(cancel));
            f.emit(I::Drop);
            f.close();
            f.emit(I::LocalGet(region));
            f.emit(I::Call(rt::func::region_free));
            let zero = c.val(ret);
            super::func::emit_zero(f, zero);
            f.emit(I::Return);
            f.close();
        }
        f.emit(I::Else);
        f.emit(I::Call(rt::func::region));
        f.emit(I::LocalSet(region));
        handle(f, 0);
        memory(c, f)?;
        f.emit(I::LocalGet(region));
        f.emit(I::Call(rt::func::region_end));
        f.emit(I::LocalSet(region));
        f.emit(I::Call(with));
        handle(f, 0);
        f.emit(I::LocalGet(region));
        f.emit(I::Call(rt::func::copying));
        // If it waits, unwind.
        f.emit(I::GlobalGet(rt::global::mode));
        f.open(I::If(BlockType::Empty));
        let zero = c.val(ret);
        super::func::emit_zero(f, zero);
        f.emit(I::Return);
        f.close();
        f.close();
        Ok(region)
    }

    /// Define what makes and takes the streams of kind `k`.
    pub fn define_stream(&self, c: &mut Compiler, k: usize) -> Gen {
        let kind = &self.streams[k];
        let from = c.instance(&crate::module::stream_in(k), vec![], vec![])?;
        let mut f = FnGen::new(Rc::new([]), vec![ValType::I64; 2], Ty::Nil, false);
        f.name = format!("stream.{k}.lift");
        f.emit(I::LocalGet(0));
        f.emit(I::LocalGet(1));
        f.emit(I::Call(from));
        f.define(c, kind.lift)?;

        // The task that writes it, given the Stream and the handles.
        let to = c.instance(&crate::module::stream_out(k), vec![], vec![])?;
        let stream = c.val(&self.desc.squire_type(&AbiType::Stream(k as u32)));
        let args = c.frame_type(vec![stream, ValType::I64, ValType::I64]);
        let run = c.m.add_func(rt::ty::task_fn);
        c.m.declare(run);
        let mut f = FnGen::new(Rc::new([]), vec![reference(rt::ty::task)], Ty::Nil, false);
        f.name = format!("stream.{k}.write");
        let given = f.local(reference(args));
        f.emit(I::LocalGet(0));
        f.emit(I::StructGet {
            struct_type_index: rt::ty::task,
            field_index: super::suspend::TASK_F,
        });
        f.emit(I::RefCastNullable(HeapType::Concrete(args)));
        f.emit(I::LocalSet(given));
        for field_index in 0..3 {
            f.emit(I::LocalGet(given));
            f.emit(I::StructGet {
                struct_type_index: args,
                field_index,
            });
        }
        f.emit(I::Call(to));
        f.emit(I::Drop);
        f.emit(I::GlobalGet(rt::global::mode));
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.emit(I::Call(rt::func::spawned_done));
        f.close();
        f.define(c, run)?;

        // `new` gives the end to read, and above its 32 bits the one to
        // write.
        let mut f = FnGen::new(Rc::new([]), vec![stream], Ty::Nil, false);
        f.name = format!("stream.{k}.lower");
        let ends = [kind.model.new, kind.model.new_end].map(|new| {
            let ends = f.local(ValType::I64);
            f.emit(I::Call(new));
            f.emit(I::LocalSet(ends));
            ends
        });
        f.emit(I::LocalGet(0));
        for ends in ends {
            f.emit(I::LocalGet(ends));
            f.emit(I::I64Const(32));
            f.emit(I::I64ShrU);
        }
        f.emit(I::StructNew(args));
        f.emit(I::RefFunc(run));
        f.emit(I::Call(rt::func::spawn));
        f.emit(I::LocalGet(ends[0]));
        f.emit(I::I64Const(0xffff_ffff));
        f.emit(I::I64And);
        f.emit(I::LocalGet(ends[1]));
        f.emit(I::I64Const(32));
        f.emit(I::I64Shl);
        f.emit(I::I64Or);
        f.define(c, kind.lower)
    }
}
