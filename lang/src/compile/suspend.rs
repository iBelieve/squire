//! Functions that can suspend, compiled as code that can stop and pick up
//! again where it stopped (WebAssembly has no way yet to switch stacks
//! on every engine Squire runs on).
//!
//! The checker works out which functions can suspend (see
//! [`crate::types::Eff`]); after the effect arguments of a generic copy
//! are known, each call either can or cannot. A function with a call that
//! can suspend (a *site*) runs in one of three modes, in the global
//! `rt::global::mode`:
//!
//! - running (0): as any function;
//! - unwinding (1): a call it made suspended. At once, it notes the site
//!   in its local `resume`, saves all its locals in a frame (a struct of
//!   its own) on the running task's stack, and returns, so its caller
//!   unwinds too, up to the task's start;
//! - rewinding (2): its task resumes. It takes its frame back, then goes
//!   straight to the site: each piece of code before it (in the order it
//!   runs) is skipped, and each value it made is taken from the local
//!   that kept it ([`FnGen::resumable`]); at the site, the call is made
//!   again, rewinding the callee, until the place that suspended
//!   (`yield_now`, `at_once`, the call of an async import) sees mode 2,
//!   goes back to running, and carries on.
//!
//! Only code that can suspend pays: a function with no site is compiled as
//! before, and a site-free piece of a function that can suspend runs as
//! before once it is reached, all but one test of the mode. The runtime
//! (`rt.wat`: tasks, frames and the run queue) and the generated helpers
//! here (`at_once` for each type) do the rest.

use super::func::{FnGen, emit_zero};
use super::helpers::helper;
use super::{Compiler, Lowered, reference, rt};
use crate::ast::{Block, Callee, Expr, Piece, StmtKind, Target};
use crate::types::{Eff, Ty};
use std::collections::HashMap;
use wasm_encoder::{BlockType, HeapType, Instruction as I, ValType};

/// The most fields a struct type may have (engines' limit), so the most
/// locals a function that can suspend may save.
const MAX_FRAME: usize = 10_000;

/// The modes, as in `rt.wat`.
const UNWINDING: i32 = 1;
pub(super) const REWINDING: i32 = 2;

/// The state of a function that can suspend, as it is compiled.
pub(super) struct Susp {
    /// The local holding the site it suspended at.
    resume: u32,
    /// The label of the block its code is in: leaving it saves the frame.
    unwind: u32,
    /// How many sites so far: each one's number.
    sites: u32,
    /// Whether the code being compiled holds a site, so that each piece of
    /// it is [`resumable`](FnGen::resumable): what runs before the site
    /// must not run again as it resumes.
    path: bool,
    /// The local holding the mode, in a cursor's pull function (see
    /// [`FnGen::begin_pulling`]); otherwise the mode is the global.
    mode: Option<u32>,
}

/// What [`FnGen`] keeps of suspending: whether it can, and which
/// expressions hold sites (worked out once each).
#[derive(Default)]
pub(super) struct Suspending {
    pub(super) susp: Option<Susp>,
    memo: HashMap<*const Expr, bool>,
    /// For each loop over an Iter whose function's code is being compiled
    /// in place (innermost last): whether the loop's body holds a site,
    /// and the memo of the code around it. Each `yield` there runs that
    /// body, so it holds a site if the body does; and the same code
    /// compiled for another loop may not, so each gets a memo of its own.
    expansions: Vec<(bool, HashMap<*const Expr, bool>)>,
}

/// What [`FnGen::enter_consumer`] set aside.
pub(super) struct Consumed {
    sites: bool,
    inner_memo: HashMap<*const Expr, bool>,
    others: Vec<(bool, HashMap<*const Expr, bool>)>,
}

/// Whether calling something of type `ty` (concrete) can suspend.
pub(super) fn suspends(ty: &Ty) -> bool {
    matches!(ty, Ty::Fn(_, _, Eff::Suspends))
}

impl FnGen {
    /// Whether this function can suspend.
    pub(super) fn can_suspend(&self) -> bool {
        self.suspending.susp.is_some()
    }

    /// Whether code being compiled now must be resumable.
    fn guarding(&self) -> bool {
        self.suspending.susp.as_ref().is_some_and(|s| s.path)
    }

    // Which code holds sites.

    /// Whether `e` holds a site (not counting the functions it makes,
    /// which are functions of their own).
    pub(super) fn has_sites(&mut self, c: &mut Compiler, e: &Expr) -> bool {
        let key = e as *const Expr;
        if let Some(&known) = self.suspending.memo.get(&key) {
            return known;
        }
        let found = self.sites_in(c, e);
        self.suspending.memo.insert(key, found);
        found
    }

    fn sites_in(&mut self, c: &mut Compiler, e: &Expr) -> bool {
        // An Iter a function hands on runs the loop's body too.
        if self.yield_sites() && matches!(c.rec.exprs.get(&(e as *const Expr)), Some(Ty::Iter(..))) {
            return true;
        }
        match e {
            Expr::Nil
            | Expr::Char(..)
            | Expr::Bool(_)
            | Expr::Int(..)
            | Expr::Float(_)
            | Expr::Str(_)
            | Expr::Var(_)
            | Expr::Case(_)
            | Expr::Fn(_) => false,
            Expr::List(items, _) | Expr::Tuple(items) => items.iter().any(|i| self.has_sites(c, i)),
            Expr::Unary(_, x) | Expr::Await(x) | Expr::Field(x, _) | Expr::Try(x) => self.has_sites(c, x),
            Expr::Binary(_, a, b)
            | Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Range(a, b)
            | Expr::Index(a, b) => self.has_sites(c, a) | self.has_sites(c, b),
            Expr::Call(callee, args, _) => {
                let mut found = self.call_site(c, e) | self.has_sites(c, callee);
                for arg in &args.given {
                    found |= self.has_sites(c, arg);
                }
                found
            }
            Expr::Method(receiver, _, args, _) => {
                let mut found = self.call_site(c, e) | self.has_sites(c, receiver);
                for arg in &args.given {
                    found |= self.has_sites(c, arg);
                }
                found
            }
            Expr::Block(block) => self.block_has_sites(c, block),
            Expr::If(cond, then, otherwise) => {
                self.has_sites(c, cond)
                    | self.block_has_sites(c, then)
                    | otherwise.as_ref().is_some_and(|o| self.has_sites(c, o))
            }
            Expr::While(cond, body) | Expr::WhileLet(_, cond, body) => {
                self.has_sites(c, cond) | self.block_has_sites(c, body)
            }
            // A loop asking an Iter that suspends for items: its code is
            // compiled in the loop.
            Expr::For(_, iter, _, stream) if let Some(stream) = stream.get() => {
                self.has_sites(c, iter) | self.has_sites(c, stream)
            }
            Expr::For(_, iter, body, _) => {
                matches!(self.ty(c, iter), Ty::Iter(_, Eff::Suspends))
                    | self.has_sites(c, iter)
                    | self.block_has_sites(c, body)
            }
            Expr::Interp(pieces) => pieces.iter().any(|piece| match piece {
                Piece::Code(e) => self.has_sites(c, e),
                Piece::Text(_) => false,
            }),
            Expr::Record(_, fields, base, _) => {
                fields.iter().any(|(_, value)| self.has_sites(c, value))
                    | base.as_ref().is_some_and(|b| self.has_sites(c, b))
            }
            Expr::Match(subject, arms, _) => {
                self.has_sites(c, subject)
                    | arms.iter().any(|arm| {
                        let guard = arm.guard.as_ref().is_some_and(|guard| self.has_sites(c, guard));
                        guard | self.has_sites(c, &arm.body)
                    })
            }
        }
    }

    pub(super) fn block_has_sites(&mut self, c: &mut Compiler, block: &Block) -> bool {
        block.stmts.iter().any(|stmt| self.stmt_has_sites(c, &stmt.kind))
    }

    pub(super) fn stmt_has_sites(&mut self, c: &mut Compiler, kind: &StmtKind) -> bool {
        match kind {
            StmtKind::Let(_, _, value, _)
            | StmtKind::Unpack(_, value)
            | StmtKind::Expr(value)
            | StmtKind::Test(_, value) => self.has_sites(c, value),
            StmtKind::Assign(target, _, value) => {
                self.has_sites(c, value)
                    | match target {
                        Target::Var(_) => false,
                        Target::Index(list, index) => self.has_sites(c, list) | self.has_sites(c, index),
                        Target::Field(object, _) => self.has_sites(c, object),
                    }
            }
            StmtKind::LetElse(_, value, otherwise) => {
                self.has_sites(c, value) | self.block_has_sites(c, otherwise)
            }
            StmtKind::Return(Some(value)) => self.has_sites(c, value),
            StmtKind::Yield(value) => self.yield_sites() | self.has_sites(c, value),
            _ => false,
        }
    }

    /// Whether a `yield` in the code being compiled runs a loop body that
    /// holds a site.
    fn yield_sites(&self) -> bool {
        // A Stream's writer waits there.
        match self.suspending.expansions.last() {
            Some((sites, _)) => *sites,
            None => self.writer.is_some(),
        }
    }

    /// Start compiling, in place, the code of an Iter's function for a
    /// loop whose body is `body`.
    /// A cursor's pull function (`body` none) stops at each `yield`.
    pub(super) fn begin_expansion(&mut self, c: &mut Compiler, body: Option<&Block>) {
        let sites = self.can_suspend() && body.is_none_or(|body| self.block_has_sites(c, body));
        let memo = std::mem::take(&mut self.suspending.memo);
        self.suspending.expansions.push((sites, memo));
    }

    /// End what [`begin_expansion`](Self::begin_expansion) started.
    pub(super) fn end_expansion(&mut self) {
        if let Some((_, memo)) = self.suspending.expansions.pop() {
            self.suspending.memo = memo;
        }
    }

    /// At a `yield`, back to the code of the loop of the innermost
    /// expansion (`level` expansions in), to compile its body there; as
    /// [`FnGen::yield_item`] does with the rest.
    pub(super) fn enter_consumer(&mut self, level: usize) -> Consumed {
        let top = self.suspending.expansions.pop();
        let (sites, memo) = top.unwrap_or_default();
        let inner_memo = std::mem::replace(&mut self.suspending.memo, memo);
        let others = self
            .suspending
            .expansions
            .split_off(level.min(self.suspending.expansions.len()));
        Consumed {
            sites,
            inner_memo,
            others,
        }
    }

    /// Back from what [`enter_consumer`](Self::enter_consumer) did.
    pub(super) fn leave_consumer(&mut self, consumed: Consumed) {
        self.suspending.expansions.extend(consumed.others);
        let memo = std::mem::replace(&mut self.suspending.memo, consumed.inner_memo);
        self.suspending.expansions.push((consumed.sites, memo));
    }

    /// Compile a function taking an Iter into its caller, with its own
    /// memo (whether its code holds sites depends on what it is given).
    pub(super) fn begin_inlined(&mut self) -> HashMap<*const Expr, bool> {
        std::mem::take(&mut self.suspending.memo)
    }

    pub(super) fn end_inlined(&mut self, memo: HashMap<*const Expr, bool>) {
        self.suspending.memo = memo;
    }

    /// Whether the call `e` (a `Call` or a `Method`) can suspend: by the
    /// type of what it calls, or for a built-in, by which it is.
    pub(super) fn call_site(&mut self, c: &mut Compiler, e: &Expr) -> bool {
        // A call making an Iter runs nothing yet.
        if matches!(self.ty(c, e), Ty::Iter(..)) {
            return false;
        }
        if let Some(ty) = c.rec.callees.get(&(e as *const Expr)) {
            return suspends(&self.concrete(ty));
        }
        let (name, first) = match e {
            Expr::Call(callee, args, _) => match &callee.node {
                Expr::Var(name) => (name.clone(), args.given.first()),
                Expr::Case(_) => return false,
                callee => return suspends(&self.ty(c, callee)),
            },
            Expr::Method(receiver, name, _, chosen) => match &*chosen.borrow() {
                Callee::Builtin => (name.clone(), Some(&**receiver)),
                _ => return false,
            },
            _ => return false,
        };
        match &*name {
            "yield_now" | "__written" => true,
            crate::module::HOST => match first.map(|a| &a.node) {
                Some(Expr::Int(i, _)) => c.checker.host_async.get(*i as usize) == Some(&true),
                _ => false,
            },
            "at_once" => match first.map(|fs| self.ty(c, fs)) {
                Some(Ty::List(f)) => suspends(&f),
                _ => false,
            },
            _ => false,
        }
    }

    // Compiling what can suspend.

    /// Start compiling a function (or part of `main`) that can suspend:
    /// its code goes in a block that leaving saves its frame.
    pub(super) fn begin_suspending(&mut self) {
        let resume = self.local(ValType::I32);
        let unwind = self.open(I::Block(BlockType::Empty));
        self.suspending.susp = Some(Susp {
            resume,
            unwind,
            sites: 0,
            path: true,
            mode: None,
        });
    }

    /// End what [`begin_suspending`](Self::begin_suspending) started, once
    /// the code has left its result (if `result`) on the stack: return it;
    /// or, unwinding, save the frame and return a zero. And as the
    /// function starts, rewinding, take the frame back.
    pub(super) fn end_suspending(&mut self, c: &mut Compiler, result: Option<ValType>) -> Result<(), String> {
        self.emit(I::Return);
        self.close();
        // All the locals but the one holding the frame as it is taken back.
        let frame_local = self.local(ValType::Ref(wasm_encoder::RefType::ANYREF));
        let vals: Vec<ValType> = (0..frame_local).map(|l| self.local_type(l)).collect();
        if vals.len() > MAX_FRAME {
            return Err(format!(
                "a function that can suspend keeps {} WebAssembly locals, more than the {MAX_FRAME} its saved frame can hold: split it into smaller functions",
                vals.len()
            ));
        }
        let frame = c.frame_type(vals.clone());
        for l in 0..frame_local {
            self.emit(I::LocalGet(l));
        }
        self.emit(I::StructNew(frame));
        self.emit(I::Call(rt::func::push_frame));
        if let Some(val) = result {
            emit_zero(self, val);
        }
        let mut restore = vec![
            I::GlobalGet(rt::global::mode),
            I::I32Const(REWINDING),
            I::I32Eq,
            I::If(BlockType::Empty),
            I::Call(rt::func::pop_frame),
            I::LocalSet(frame_local),
        ];
        for l in 0..frame_local {
            restore.push(I::LocalGet(frame_local));
            restore.push(I::RefCastNullable(HeapType::Concrete(frame)));
            restore.push(I::StructGet {
                struct_type_index: frame,
                field_index: l,
            });
            restore.push(I::LocalSet(l));
        }
        restore.push(I::End);
        self.prepend(restore);
        Ok(())
    }

    /// `code`, which leaves a value of type `result` (if any), as one piece
    /// of a function that can suspend. As the function resumes, the piece
    /// runs only if it holds the site to resume at (`sites`: whether it
    /// holds any); if it ran before that site, its value is the one it
    /// left then, kept in a local. Elsewhere, `code` as it is.
    pub(super) fn resumable(
        &mut self,
        c: &mut Compiler,
        sites: bool,
        result: Option<ValType>,
        code: impl FnOnce(&mut FnGen, &mut Compiler) -> Result<(), String>,
    ) -> Result<(), String> {
        if !self.guarding() {
            return code(self, c);
        }
        let susp = self.suspending.susp.as_ref().expect("suspending");
        let (lo, resume) = (susp.sites, susp.resume);
        // Runs unless rewinding, or if the site is in it: lo <= resume < hi.
        self.emit_mode();
        self.emit(I::I32Const(REWINDING));
        self.emit(I::I32Ne);
        let patch = self.code_len() + 3;
        if sites {
            self.emit(I::LocalGet(resume));
            self.emit(I::I32Const(lo as i32));
            self.emit(I::I32Sub);
            self.emit(I::I32Const(0));
            self.emit(I::I32LtU);
            self.emit(I::I32Or);
        }
        self.open(I::If(result.map_or(BlockType::Empty, BlockType::Result)));
        let path = std::mem::replace(&mut self.susp_mut().path, sites);
        let generated = code(self, c);
        self.susp_mut().path = path;
        generated?;
        let hi = self.susp_mut().sites;
        if sites {
            self.patch(patch, I::I32Const((hi - lo) as i32));
        } else if hi != lo {
            return Err("internal error: a site where none was expected".into());
        }
        if let Some(val) = result {
            let kept = self.local(val);
            self.emit(I::LocalTee(kept));
            self.emit(I::Else);
            self.emit(I::LocalGet(kept));
        }
        self.close();
        Ok(())
    }

    /// `matching`, which goes to `next` unless arm `i` of a match fits, and
    /// otherwise names what the arm has. As the function resumes, in the
    /// arm that ran before (kept in the local `taken`), its names have
    /// their values already: matching again would bring back what the arm
    /// gave away.
    pub(super) fn chosen(
        &mut self,
        c: &mut Compiler,
        taken: u32,
        i: usize,
        next: u32,
        matching: impl FnOnce(&mut FnGen, &mut Compiler) -> Result<(), String>,
    ) -> Result<(), String> {
        if !self.guarding() {
            return matching(self, c);
        }
        self.emit(I::GlobalGet(rt::global::mode));
        self.emit(I::I32Const(REWINDING));
        self.emit(I::I32Eq);
        self.open(I::If(BlockType::Empty));
        self.emit(I::LocalGet(taken));
        self.emit(I::I32Const(i as i32));
        self.emit(I::I32Ne);
        self.br_if(next);
        self.emit(I::Else);
        matching(self, c)?;
        self.emit(I::I32Const(i as i32));
        self.emit(I::LocalSet(taken));
        self.close();
        Ok(())
    }

    /// Go to `label` if the function resumes in the code there.
    pub(super) fn resuming_in(&mut self, label: u32) {
        if self.guarding() {
            self.emit(I::GlobalGet(rt::global::mode));
            self.emit(I::I32Const(REWINDING));
            self.emit(I::I32Eq);
            self.br_if(label);
        }
    }

    /// After the call `e`: if it can suspend, and did, unwind.
    pub(super) fn site(&mut self, c: &mut Compiler, e: &Expr) -> Result<(), String> {
        if !self.call_site(c, e) {
            return Ok(());
        }
        self.suspended()
    }

    /// After code that may have suspended: if it did, unwind.
    pub(super) fn suspended(&mut self) -> Result<(), String> {
        let Some(susp) = self.suspending.susp.as_mut() else {
            return Err("internal error: a call that can suspend, in a function that cannot".into());
        };
        if susp.mode.is_some() {
            return Err("internal error: a cursor's Iter suspends".into());
        }
        let (k, resume, unwind) = (susp.sites, susp.resume, susp.unwind);
        susp.sites += 1;
        self.emit(I::GlobalGet(rt::global::mode));
        self.emit(I::I32Const(UNWINDING));
        self.emit(I::I32Eq);
        self.open(I::If(BlockType::Empty));
        self.emit(I::I32Const(k as i32));
        self.emit(I::LocalSet(resume));
        self.br(unwind);
        self.close();
        Ok(())
    }

    /// Check that a copy of `name` that can suspend is called where the
    /// call `e` was typed as one that can: the checker's effects and the
    /// copies the compiler makes must agree.
    pub(super) fn check_suspends(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        name: &str,
        args: &[Ty],
        effs: &[bool],
    ) -> Result<(), String> {
        let scheme = &c.checker.globals()[name].scheme;
        let own = super::concrete_in(&scheme.ty, args, effs);
        if suspends(&own) && !self.call_site(c, e) {
            return Err(format!(
                "internal error: {name} can suspend, but this call of it was typed as one that cannot"
            ));
        }
        Ok(())
    }

    /// Push the mode: running, unwinding or rewinding.
    fn emit_mode(&mut self) {
        match self.suspending.susp.as_ref().and_then(|s| s.mode) {
            Some(mode) => self.emit(I::LocalGet(mode)),
            None => self.emit(I::GlobalGet(rt::global::mode)),
        }
    }

    // A cursor's pull function: the code of its Iter, which stops at each
    // `yield` and returns the item, and picks up there at the next call.
    // It is a function that can suspend whose only sites are its yields;
    // its mode is a local, and its frame is its cursor (a struct with a
    // field for each local), so nothing else runs as it stops or goes on.

    /// Start compiling a pull function: its code goes in a block that
    /// leaving saves its locals in the cursor (see [`Self::end_pulling`]).
    pub(super) fn begin_pulling(&mut self) {
        let resume = self.local(ValType::I32);
        let mode = self.local(ValType::I32);
        let unwind = self.open(I::Block(BlockType::Empty));
        self.suspending.susp = Some(Susp {
            resume,
            unwind,
            sites: 0,
            path: true,
            mode: Some(mode),
        });
    }

    /// A `yield` in a pull function, with the item in the local `item` as
    /// `out` (the `Some` to return): stop here, returning it; or, going on
    /// from here, carry on (or, if the cursor is `stopped`, end the Iter's
    /// code: `stop` does that).
    pub(super) fn pull_site(
        &mut self,
        out: u32,
        some: impl FnOnce(&mut FnGen),
        stopped: impl FnOnce(&mut FnGen),
        stop: impl FnOnce(&mut FnGen) -> Result<(), String>,
    ) -> Result<(), String> {
        let susp = self.susp_mut();
        let (k, resume, unwind, mode) = (susp.sites, susp.resume, susp.unwind, susp.mode);
        let Some(mode) = mode else {
            return Err("internal error: a cursor's yield outside its pull function".into());
        };
        self.susp_mut().sites += 1;
        self.emit(I::LocalGet(mode));
        self.emit(I::I32Const(REWINDING));
        self.emit(I::I32Eq);
        self.open(I::If(BlockType::Empty));
        self.emit(I::I32Const(0));
        self.emit(I::LocalSet(mode));
        stopped(self);
        self.open(I::If(BlockType::Empty));
        stop(self)?;
        self.close();
        self.emit(I::Else);
        some(self);
        self.emit(I::LocalSet(out));
        self.emit(I::I32Const(k as i32));
        self.emit(I::LocalSet(resume));
        self.br(unwind);
        self.close();
        Ok(())
    }

    /// End what [`begin_pulling`](Self::begin_pulling) started, once the
    /// code has returned at its end (the Iter is done): unwinding, save
    /// the locals from `first` on in the cursor `st` (of struct type
    /// `state`, each local in field `fields + i`), mark it stopped at a
    /// yield (`set_stopped`) and return `out`. And as the function starts,
    /// `prologue` (which takes the cursor and returns if it is done), then
    /// take the locals back and, if it stopped at a yield (`was_stopped`),
    /// rewind to it; then `running` (which marks it done until it stops
    /// again, so that if its code fails, it is).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn end_pulling(
        &mut self,
        st: u32,
        state: u32,
        fields: u32,
        out: u32,
        prologue: Vec<I<'static>>,
        set_stopped: Vec<I<'static>>,
        was_stopped: Vec<I<'static>>,
        running: Vec<I<'static>>,
    ) -> Result<Vec<ValType>, String> {
        let mode = self.susp_mut().mode.expect("pulling");
        self.close();
        let first = st + 1;
        let total = self.all_locals();
        if (total - first) as usize > MAX_FRAME {
            return Err(format!(
                "a cursor's Iter keeps {} WebAssembly locals, more than the {MAX_FRAME} its cursor can hold: split its code into smaller functions",
                total - first
            ));
        }
        // Only what the code reads needs taking back, and only what it
        // also changes needs saving (the rest is in the cursor already);
        // the mode and the item returned need neither.
        let (read, written) = self.locals_used();
        let restored: Vec<u32> = (first..total)
            .filter(|&l| l != mode && l != out && read.contains(&l))
            .collect();
        for &l in restored.iter().filter(|l| written.contains(l)) {
            self.emit(I::LocalGet(st));
            self.emit(I::LocalGet(l));
            self.emit(I::StructSet {
                struct_type_index: state,
                field_index: fields + l - first,
            });
        }
        for i in set_stopped {
            self.emit(i);
        }
        self.emit(I::LocalGet(out));
        let mut code = prologue;
        for &l in &restored {
            code.push(I::LocalGet(st));
            code.push(I::StructGet {
                struct_type_index: state,
                field_index: fields + l - first,
            });
            code.push(I::LocalSet(l));
        }
        code.extend(was_stopped);
        code.push(I::If(BlockType::Empty));
        code.push(I::I32Const(REWINDING));
        code.push(I::LocalSet(mode));
        code.push(I::End);
        code.extend(running);
        self.prepend(code);
        Ok((first..total).map(|l| self.local_type(l)).collect())
    }

    fn susp_mut(&mut self) -> &mut Susp {
        self.suspending.susp.as_mut().expect("suspending")
    }

    /// `yield_now()`.
    pub(super) fn yield_now(&mut self, _c: &mut Compiler, _tys: &[Ty], _ret: &Ty) -> Result<(), String> {
        self.emit(I::Call(rt::func::yield_now));
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// `at_once(fs)`, the list on the stack.
    pub(super) fn at_once(&mut self, c: &mut Compiler, tys: &[Ty], ret: &Ty) -> Result<(), String> {
        let Some(Ty::List(f)) = tys.first() else {
            return Err("at_once takes a list of functions".into());
        };
        let func = match suspends(f) {
            true => at_once_tasks(c, f, ret)?,
            false => at_once_in_turn(c, f, ret)?,
        };
        self.emit(I::Call(func));
        Ok(())
    }
}

/// The parts of `at_once` for functions of type `f`, giving `ret`: the
/// list of functions' struct and array, the closure's struct and code
/// type, and the result list's struct and array.
struct Parts {
    fs: (u32, u32),
    closure: (u32, u32),
    out: (u32, u32),
}

fn parts(c: &mut Compiler, f: &Ty, ret: &Ty) -> Result<Parts, String> {
    let Lowered::List { list, array } = c.lower(&Ty::list(f.clone())) else {
        return Err("not a list".into());
    };
    let closure = c.fn_types(f);
    let Lowered::List {
        list: out,
        array: out_array,
    } = c.lower(ret)
    else {
        return Err("not a list".into());
    };
    Ok(Parts {
        fs: (list, array),
        closure,
        out: (out, out_array),
    })
}

/// Push the closure `fs[i]` (locals `fs` and `i`) and call it.
fn call_item(f: &mut FnGen, p: &Parts, fs: u32, i: u32) {
    let clo = f.local(reference(p.closure.0));
    f.emit(I::LocalGet(fs));
    f.emit(I::StructGet {
        struct_type_index: p.fs.0,
        field_index: 1,
    });
    f.emit(I::LocalGet(i));
    f.emit(I::ArrayGet(p.fs.1));
    f.emit(I::LocalTee(clo));
    f.emit(I::LocalGet(clo));
    f.emit(I::StructGet {
        struct_type_index: p.closure.0,
        field_index: 0,
    });
    f.emit(I::CallRef(p.closure.1));
}

/// `at_once` for functions that never suspend: call each in turn.
fn at_once_in_turn(c: &mut Compiler, f: &Ty, ret: &Ty) -> Result<u32, String> {
    let p = parts(c, f, ret)?;
    let Ty::List(item_ty) = ret else {
        return Err("not a list".into());
    };
    let item = c.val(item_ty);
    helper(
        c,
        "at_once in turn",
        f,
        vec![reference(p.fs.0)],
        Some(reference(p.out.0)),
        |_, g| {
            let (n, i, results) = (
                g.local(ValType::I32),
                g.local(ValType::I32),
                g.local(reference(p.out.1)),
            );
            g.emit(I::LocalGet(0));
            g.emit(I::StructGet {
                struct_type_index: p.fs.0,
                field_index: 0,
            });
            g.emit(I::LocalTee(n));
            g.emit(I::ArrayNewDefault(p.out.1));
            g.emit(I::LocalSet(results));
            let done = g.open(I::Block(BlockType::Empty));
            let next = g.open(I::Loop(BlockType::Empty));
            g.emit(I::LocalGet(i));
            g.emit(I::LocalGet(n));
            g.emit(I::I32GeU);
            g.br_if(done);
            let value = g.local(item);
            call_item(g, &p, 0, i);
            g.emit(I::LocalSet(value));
            g.emit(I::LocalGet(results));
            g.emit(I::LocalGet(i));
            g.emit(I::LocalGet(value));
            g.array_set(p.out.1, item_ty);
            g.emit(I::LocalGet(i));
            g.emit(I::I32Const(1));
            g.emit(I::I32Add);
            g.emit(I::LocalSet(i));
            g.br(next);
            g.close();
            g.close();
            g.emit(I::LocalGet(n));
            g.emit(I::LocalGet(results));
            // No loop is walking it yet.
            g.emit(I::I32Const(0));
            g.emit(I::StructNew(p.out.0));
            Ok(())
        },
    )
}

/// `at_once` for functions that can suspend: each a task of its own,
/// started in turn and run until it is done or first suspends; then, if
/// any is not done, the caller's task waits (it unwinds) until the last
/// is (`rt.wat`'s `child_done` queues it), and it resumes here. One that
/// fails ends the rest (`dead`), and the caller fails with its error.
fn at_once_tasks(c: &mut Compiler, f: &Ty, ret: &Ty) -> Result<u32, String> {
    let p = parts(c, f, ret)?;
    let Ty::List(item_ty) = ret else {
        return Err("not a list".into());
    };
    let item = c.val(item_ty);
    let run = run_task(c, f, &p, item_ty)?;
    let task = reference(rt::ty::task);
    let bytes = reference(rt::ty::bytes);
    helper(
        c,
        "at_once tasks",
        f,
        vec![reference(p.fs.0)],
        Some(reference(p.out.0)),
        |_, g| {
            let parent = g.local(task);
            let results = g.local(reference(p.out.1));
            let (n, i) = (g.local(ValType::I32), g.local(ValType::I32));
            let t = g.local(task);
            let value = g.local(item);
            g.emit(I::GlobalGet(rt::global::current));
            g.emit(I::LocalSet(parent));
            // Resumed: all are done, or one failed.
            g.emit(I::GlobalGet(rt::global::mode));
            g.emit(I::I32Const(REWINDING));
            g.emit(I::I32Eq);
            g.open(I::If(BlockType::Empty));
            g.emit(I::Call(rt::func::resumed));
            failed(g, parent);
            g.emit(I::LocalGet(parent));
            g.emit(I::StructGet {
                struct_type_index: rt::ty::task,
                field_index: TASK_RESULTS,
            });
            g.emit(I::RefCastNullable(HeapType::Concrete(p.out.1)));
            g.emit(I::LocalTee(results));
            g.emit(I::ArrayLen);
            g.emit(I::LocalGet(results));
            // No loop is walking it yet.
            g.emit(I::I32Const(0));
            g.emit(I::StructNew(p.out.0));
            g.emit(I::Return);
            g.close();
            // Start each.
            g.emit(I::LocalGet(0));
            g.emit(I::StructGet {
                struct_type_index: p.fs.0,
                field_index: 0,
            });
            g.emit(I::LocalTee(n));
            g.emit(I::ArrayNewDefault(p.out.1));
            g.emit(I::LocalSet(results));
            set_field(g, parent, TASK_RESULTS, |g| g.emit(I::LocalGet(results)));
            set_field(g, parent, TASK_LEFT, |g| g.emit(I::I32Const(0)));
            set_field(g, parent, TASK_FAILED, |g| {
                g.emit(I::RefNull(HeapType::Concrete(rt::ty::bytes)))
            });
            let done = g.open(I::Block(BlockType::Empty));
            let next = g.open(I::Loop(BlockType::Empty));
            g.emit(I::LocalGet(i));
            g.emit(I::LocalGet(n));
            g.emit(I::I32GeU);
            g.br_if(done);
            g.emit(I::LocalGet(parent));
            g.emit(I::LocalGet(i));
            g.emit(I::LocalGet(0));
            g.emit(I::StructGet {
                struct_type_index: p.fs.0,
                field_index: 1,
            });
            g.emit(I::LocalGet(i));
            g.emit(I::ArrayGet(p.fs.1));
            g.emit(I::RefFunc(run));
            g.emit(I::Call(rt::func::task_new));
            g.emit(I::LocalTee(t));
            g.emit(I::Call(rt::func::switch_to));
            // Its failure, as it starts, is the caller's: the ones started
            // before it end, and the caller fails with it.
            let caught = g.open(I::Block(BlockType::Result(bytes)));
            g.open(I::TryTable(
                BlockType::Empty,
                vec![wasm_encoder::Catch::One {
                    tag: rt::tag::fail,
                    label: 0,
                }]
                .into(),
            ));
            call_item(g, &p, 0, i);
            g.emit(I::LocalSet(value));
            g.close();
            // It returned: done, or suspended.
            g.emit(I::GlobalGet(rt::global::mode));
            g.emit(I::I32Const(UNWINDING));
            g.emit(I::I32Eq);
            g.open(I::If(BlockType::Empty));
            g.emit(I::I32Const(0));
            g.emit(I::GlobalSet(rt::global::mode));
            set_field(g, parent, TASK_LEFT, |g| {
                g.emit(I::LocalGet(parent));
                g.emit(I::StructGet {
                    struct_type_index: rt::ty::task,
                    field_index: TASK_LEFT,
                });
                g.emit(I::I32Const(1));
                g.emit(I::I32Add);
            });
            g.emit(I::Else);
            g.emit(I::LocalGet(results));
            g.emit(I::LocalGet(i));
            g.emit(I::LocalGet(value));
            g.array_set(p.out.1, item_ty);
            g.close();
            g.emit(I::LocalGet(parent));
            g.emit(I::Call(rt::func::switch_to));
            g.emit(I::LocalGet(i));
            g.emit(I::I32Const(1));
            g.emit(I::I32Add);
            g.emit(I::LocalSet(i));
            g.br(next);
            g.close();
            // Caught: the message is on the stack.
            let _ = caught;
            let message = g.local(bytes);
            g.emit(I::LocalSet(message));
            g.emit(I::LocalGet(parent));
            g.emit(I::Call(rt::func::switch_to));
            set_field(g, parent, TASK_FAILED, |g| g.emit(I::LocalGet(message)));
            g.emit(I::LocalGet(message));
            g.emit(I::Call(rt::func::fail));
            g.emit(I::Unreachable);
            g.close();
            g.close();
            // All started: wait for those not done, if any.
            g.emit(I::LocalGet(parent));
            g.emit(I::StructGet {
                struct_type_index: rt::ty::task,
                field_index: TASK_LEFT,
            });
            g.open(I::If(BlockType::Empty));
            g.emit(I::I32Const(UNWINDING));
            g.emit(I::GlobalSet(rt::global::mode));
            g.emit(I::RefNull(HeapType::Concrete(p.out.0)));
            g.emit(I::Return);
            g.close();
            g.emit(I::LocalGet(n));
            g.emit(I::LocalGet(results));
            // No loop is walking it yet.
            g.emit(I::I32Const(0));
            g.emit(I::StructNew(p.out.0));
            Ok(())
        },
    )
}

/// How the run loop runs (or resumes) a task `at_once` started, for
/// functions of type `f`: call it, and if it is done, put its result in
/// place.
fn run_task(c: &mut Compiler, f: &Ty, p: &Parts, item_ty: &Ty) -> Result<u32, String> {
    let item = c.val(item_ty);
    let index = c.helpers.get(&("run task", f.clone())).copied();
    if let Some(index) = index {
        return Ok(index);
    }
    let index = c.m.add_func(rt::ty::task_fn);
    c.m.declare(index);
    c.helpers.insert(("run task", f.clone()), index);
    let task = reference(rt::ty::task);
    let mut g = FnGen::new(std::rc::Rc::new([]), vec![task], Ty::Nil, false);
    g.name = format!("run task<{f}>");
    let (clo, value, results) = (
        g.local(reference(p.closure.0)),
        g.local(item),
        g.local(reference(p.out.1)),
    );
    g.emit(I::LocalGet(0));
    g.emit(I::StructGet {
        struct_type_index: rt::ty::task,
        field_index: TASK_F,
    });
    g.emit(I::RefCastNullable(HeapType::Concrete(p.closure.0)));
    g.emit(I::LocalTee(clo));
    g.emit(I::LocalGet(clo));
    g.emit(I::StructGet {
        struct_type_index: p.closure.0,
        field_index: 0,
    });
    g.emit(I::CallRef(p.closure.1));
    g.emit(I::LocalSet(value));
    g.emit(I::GlobalGet(rt::global::mode));
    g.emit(I::I32Const(UNWINDING));
    g.emit(I::I32Eq);
    g.open(I::If(BlockType::Empty));
    g.emit(I::Return);
    g.close();
    g.emit(I::LocalGet(0));
    g.emit(I::StructGet {
        struct_type_index: rt::ty::task,
        field_index: TASK_PARENT,
    });
    g.emit(I::StructGet {
        struct_type_index: rt::ty::task,
        field_index: TASK_RESULTS,
    });
    g.emit(I::RefCastNullable(HeapType::Concrete(p.out.1)));
    g.emit(I::LocalTee(results));
    g.emit(I::LocalGet(0));
    g.emit(I::StructGet {
        struct_type_index: rt::ty::task,
        field_index: TASK_INDEX,
    });
    g.emit(I::LocalGet(value));
    g.array_set(p.out.1, item_ty);
    g.emit(I::LocalGet(0));
    g.emit(I::Call(rt::func::child_done));
    g.define(c, index)?;
    Ok(index)
}

// The fields of rt.wat's $task.
const TASK_PARENT: u32 = 3;
const TASK_INDEX: u32 = 4;
const TASK_F: u32 = 5;
const TASK_LEFT: u32 = 7;
const TASK_RESULTS: u32 = 8;
const TASK_FAILED: u32 = 9;
pub(super) const TASK_MEMORY: u32 = 12;

/// Set the field `field` of the task in local `task` to what `value` pushes.
fn set_field(g: &mut FnGen, task: u32, field: u32, value: impl FnOnce(&mut FnGen)) {
    g.emit(I::LocalGet(task));
    value(g);
    g.emit(I::StructSet {
        struct_type_index: rt::ty::task,
        field_index: field,
    });
}

/// Fail with the failure of one of the tasks the task in local `task`
/// waited for, if one failed.
fn failed(g: &mut FnGen, task: u32) {
    let field = |g: &mut FnGen| {
        g.emit(I::LocalGet(task));
        g.emit(I::StructGet {
            struct_type_index: rt::ty::task,
            field_index: TASK_FAILED,
        });
    };
    field(g);
    g.emit(I::RefIsNull);
    g.emit(I::I32Eqz);
    g.open(I::If(BlockType::Empty));
    field(g);
    g.emit(I::Call(rt::func::fail));
    g.close();
}
