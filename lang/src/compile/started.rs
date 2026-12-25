//! `start f(x)`, compiled: a task (`rt.wat`'s `$start`) with the function
//! literal the parser made of the call, and what that is passed. Dropping its
//! `Task` asks it to stop, which the code of functions that can suspend does as
//! they resume (see [`super::suspend`]).

use super::func::FnGen;
use super::suspend::{STOPPING, TASK_F, UNWINDING, field};
use super::{Compiler, Lowered, helpers, reference, rt};
use crate::ast::{At, Expr};
use crate::types::Ty;
use wasm_encoder::{BlockType, HeapType, Instruction as I, ValType};

type Gen = Result<(), String>;

/// Whether `blocks` start tasks anywhere.
pub(super) fn starts(blocks: &[&crate::ast::Block]) -> bool {
    let mut found = false;
    for block in blocks {
        crate::ast::walk(block, true, &mut |node, _| {
            found |= matches!(node, crate::ast::Node::Expr(Expr::Start(_)));
        });
    }
    found
}

impl FnGen {
    /// `start f(x)`, where `call` is the call of a function literal.
    pub(super) fn start_work(&mut self, c: &mut Compiler, call: &At<Expr>) -> Gen {
        let Expr::Call(callee, args, _) = &call.node else {
            return Err("start takes a call".into());
        };
        let f = self.ty(callee);
        let (kept, run) = run_work(c, &f)?;
        self.expr(c, callee)?;
        let args = args.all();
        // The function owns all it is given.
        self.args(c, &args, &vec![true; args.len()])?;
        self.emit(I::StructNew(kept));
        self.emit(I::RefFunc(run));
        self.emit(I::Call(rt::func::start));
        let task = Ty::Named("Task".into(), vec![self.ty(call)].into());
        let Lowered::Record { ty: task, .. } = c.lower(&task) else {
            return Err("a Task is a struct".into());
        };
        // It is not over.
        self.emit(I::I32Const(0));
        self.emit(I::StructNew(task));
        Ok(())
    }
}

/// How the run loop runs (or resumes) a task that calls a function of type `f`,
/// and the struct it keeps: that function, then what it is passed.
fn run_work(c: &mut Compiler, f: &Ty) -> Result<(u32, u32), String> {
    let Ty::Fn(params, ret, _) = f else {
        return Err("only a function can start".into());
    };
    let (closure, code) = c.fn_types(f);
    let mut vals = vec![reference(closure)];
    vals.extend(params.iter().map(|ty| c.val(ty)));
    let kept = c.frame_type(vals.clone());
    if let Some(&run) = c.helpers.get(&("run work", f.clone())) {
        return Ok((kept, run));
    }
    let run = c.m.add_func(rt::ty::task_fn);
    c.m.declare(run);
    c.helpers.insert(("run work", f.clone()), run);
    let mut g = FnGen::new(
        std::rc::Rc::new([]),
        vec![reference(rt::ty::task)],
        Ty::Nil,
        false,
    );
    g.name = format!("run work<{f}>");
    let own = g.local(reference(kept));
    g.emit(I::LocalGet(0));
    g.emit(field(TASK_F));
    g.emit(I::RefCastNullable(HeapType::Concrete(kept)));
    g.emit(I::LocalSet(own));
    let given: Vec<u32> = vals
        .iter()
        .enumerate()
        .map(|(i, val)| {
            let local = g.local(*val);
            g.emit(I::LocalGet(own));
            g.emit(I::StructGet {
                struct_type_index: kept,
                field_index: i as u32,
            });
            g.emit(I::LocalSet(local));
            local
        })
        .collect();
    // It is to stop before it starts: only what it was passed drops.
    g.emit(I::GlobalGet(rt::global::mode));
    g.emit(I::I32Eqz);
    g.emit(I::LocalGet(0));
    g.emit(field(super::suspend::TASK_STOPPING));
    g.emit(I::I32And);
    g.open(I::If(BlockType::Empty));
    let owned: Vec<(u32, Ty)> = given[1..]
        .iter()
        .zip(params.iter())
        .filter(|(_, ty)| c.checker.affine(ty))
        .map(|(local, ty)| (*local, ty.clone()))
        .collect();
    g.drop_all(c, &owned, true)?;
    done_without(&mut g);
    g.close();
    // Resuming, what it was passed is the function's to restore: it goes in
    // again, unused.
    for local in &given {
        g.emit(I::LocalGet(*local));
    }
    g.emit(I::LocalGet(given[0]));
    g.emit(I::StructGet {
        struct_type_index: closure,
        field_index: 0,
    });
    g.emit(I::CallRef(code));
    let val = c.val(ret);
    let result = g.local(val);
    g.emit(I::LocalSet(result));
    g.emit(I::GlobalGet(rt::global::mode));
    g.emit(I::I32Const(UNWINDING));
    g.emit(I::I32Eq);
    g.open(I::If(BlockType::Empty));
    g.emit(I::Return);
    g.close();
    g.emit(I::GlobalGet(rt::global::mode));
    g.emit(I::I32Const(STOPPING));
    g.emit(I::I32Eq);
    g.open(I::If(BlockType::Empty));
    done_without(&mut g);
    g.close();
    // Nobody wants its result.
    if c.checker.affine(ret) {
        g.emit(I::LocalGet(0));
        g.emit(field(super::suspend::TASK_ASKED));
        g.open(I::If(BlockType::Empty));
        g.drop_all(c, &[(result, (**ret).clone())], true)?;
        done_without(&mut g);
        g.close();
    }
    g.emit(I::LocalGet(result));
    if !matches!(val, ValType::Ref(_)) {
        let boxed = c.box_type(val);
        g.emit(I::StructNew(boxed));
    }
    g.emit(I::Call(rt::func::work_done));
    g.define(c, run)?;
    Ok((kept, run))
}

/// The task is done, and gave nothing.
fn done_without(g: &mut FnGen) {
    g.emit(I::RefNull(HeapType::ANY));
    g.emit(I::Call(rt::func::work_done));
    g.emit(I::Return);
}

/// `__done(work)`.
pub fn done(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::work_ended));
    Ok(())
}

/// `__result(work)`, of type `ret`.
pub fn result(f: &mut FnGen, c: &mut Compiler, _: &[Ty], ret: &Ty) -> Gen {
    f.emit(I::Call(rt::func::work_given));
    super::stream::unbox(f, c, ret);
    Ok(())
}

/// `__end(work)`.
pub fn end(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::end_work));
    f.emit(I::I32Const(0));
    Ok(())
}

/// `__finish(starts)`.
pub fn finish(f: &mut FnGen, _: &mut Compiler, _: &[Ty], _: &Ty) -> Gen {
    f.emit(I::Call(rt::func::finish));
    Ok(())
}

impl super::wit::Glue<'_> {
    /// In the glue of the async import `func`, the task that called it is to
    /// stop: the call goes on with what it was lent, and once it is done, its
    /// result drops.
    pub(super) fn leave_call(&self, c: &mut Compiler, f: &mut FnGen, func: &crate::module::Func) -> Gen {
        let lent: Vec<(u32, Ty)> = func
            .params
            .iter()
            .enumerate()
            .filter(|(_, t)| matches!(t, crate::abi::AbiType::Borrow(_)))
            .map(|(i, t)| (i as u32, self.desc.squire_type(t)))
            .filter(|(_, ty)| c.checker.affine(ty))
            .collect();
        let vals: Vec<ValType> = lent.iter().map(|(_, ty)| c.val(ty)).collect();
        let kept = c.frame_type(vals.clone());

        let run = c.m.add_func(rt::ty::task_fn);
        c.m.declare(run);
        let mut g = FnGen::new(
            std::rc::Rc::new([]),
            vec![reference(rt::ty::task)],
            Ty::Nil,
            false,
        );
        g.name = format!("{}.left", func.name);
        g.emit(I::I32Const(0));
        g.emit(I::GlobalSet(rt::global::mode));
        let region = g.local(ValType::I32);
        g.emit(I::LocalGet(0));
        g.emit(field(super::suspend::TASK_MEMORY));
        g.emit(I::LocalSet(region));
        let mut owned = Vec::new();
        if let Some(t) = &func.result {
            let ty = self.desc.squire_type(t);
            if c.checker.affine(&ty) {
                let value = g.local(c.val(&ty));
                self.load(c, &mut g, t, region, 0)?;
                g.emit(I::LocalSet(value));
                owned.push((value, ty));
            }
        }
        g.emit(I::LocalGet(region));
        g.emit(I::Call(rt::func::region_free));
        g.emit(I::Call(rt::func::spawned_done));
        let mut used = Vec::new();
        for (i, (_, ty)) in lent.iter().enumerate() {
            let local = g.local(vals[i]);
            g.emit(I::LocalGet(0));
            g.emit(field(TASK_F));
            g.emit(I::RefCastNullable(HeapType::Concrete(kept)));
            g.emit(I::StructGet {
                struct_type_index: kept,
                field_index: i as u32,
            });
            g.emit(I::LocalSet(local));
            used.push((local, ty.clone()));
        }
        g.end_lends(c, &used)?;
        g.drop_all(c, &owned, true)?;
        g.define(c, run)?;

        for (local, ty) in &lent {
            let lend = helpers::in_use(c, "use", ty)?;
            f.emit(I::LocalGet(*local));
            f.emit(I::Call(lend));
        }
        for (local, _) in &lent {
            f.emit(I::LocalGet(*local));
        }
        f.emit(I::StructNew(kept));
        f.emit(I::RefFunc(run));
        f.emit(I::Call(rt::func::leave_call));
        Ok(())
    }
}
