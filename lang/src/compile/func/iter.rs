//! Iters, compiled away: an `Iter` is never a value. Its function's code
//! is compiled where a loop uses it, and at each `yield` the loop's body,
//! so a chain like `xs.iter().map(f).filter(g).sum()` is one loop. A
//! function taking an Iter is compiled into its caller too.
//!
//! An Iter is the call of the function that makes it ([`IterCall`]): its
//! arguments are evaluated where the call is, as the interpreter does,
//! and its code runs where the Iter is used. The checker sees to it that
//! each Iter is used once, where it is made (never stored), and that the
//! code taking or making one cannot suspend.
//!
//! While an Iter's code is compiled for a loop ([`Expansion`]), its names
//! are its own: the code around it ([`Ctx`]) is set aside, and put back
//! for the loop's body at each `yield`.

use super::*;
use crate::ast::yields;

/// The most calls of functions taking or making an Iter compiled one
/// inside another: past it, they likely call themselves.
const MAX_INLINE: u32 = 64;

/// An Iter, as the compiler knows it: the call of the function that makes
/// its items, with its arguments evaluated.
pub(in crate::compile) struct IterCall {
    pub(super) name: Rc<str>,
    pub(super) def: Rc<FnDef>,
    pub(super) subst: Rc<[Ty]>,
    /// Whether each of its effect parameters suspends there.
    pub(super) effs: Rc<[bool]>,
    /// How each parameter is reached (an Iter parameter is an Iter).
    pub(super) args: Vec<Binding>,
}

/// A function literal passed to code compiled into its caller: a call of
/// it is its code, compiled there too (where the names it uses mean what
/// they meant where it was written). It is a value as well, for any other
/// use.
pub(in crate::compile) struct ClosureArg {
    pub(super) def: Rc<FnDef>,
    pub(super) ty: Ty,
    pub(super) value: u32,
    pub(super) captured: Vec<(Rc<str>, Binding)>,
    pub(super) subst: Rc<[Ty]>,
    pub(super) effs: Rc<[bool]>,
}

/// The function a call calls, as [`FnGen::callee`] finds it.
struct CalleeDef {
    def: Rc<FnDef>,
    /// Its type arguments there.
    subst: Rc<[Ty]>,
    /// Whether each of its effect parameters suspends there.
    effs: Rc<[bool]>,
    /// Its parameters' types.
    params: Vec<Ty>,
}

/// A loop using an Iter: its body runs where the Iter's code yields.
#[derive(Clone)]
pub(super) struct Consumer {
    pub(super) name: Rc<str>,
    pub(super) site: usize,
    pub(super) item: Ty,
    pub(super) body: Body,
    /// The label after the loop (`break`), and how many frames were open
    /// inside the loop's own.
    pub(super) done: u32,
    pub(super) frames: usize,
    /// How many Iters were being compiled where the loop is.
    pub(super) level: usize,
    /// What the Iter's Bytes become a list of first (see
    /// [`FnGen::chunks_at_once`]).
    pub(super) list_of: Option<Width>,
}

/// What runs where an Iter's code yields.
#[derive(Clone)]
pub(super) enum Body {
    /// A loop's body.
    Loop(Rc<Block>),
    /// A cursor's pull function returns the item (see `cursor`).
    Pull(super::cursor::Pulled),
}

/// What names mean in the code being compiled, and where `break`,
/// `continue` and `return` go.
pub(super) struct Ctx {
    pub(super) scopes: Vec<Vec<(Rc<str>, Binding)>>,
    pub(super) loops: Vec<Loop>,
    pub(super) subst: Rc<[Ty]>,
    pub(super) effs: Rc<[bool]>,
    pub(super) ret: Ty,
    pub(super) inline: Option<Inline>,
}

/// Where `return` goes in a function compiled into its caller: the label
/// after its code, the local for its value (none for an Iter's code,
/// whose `return` ends it), and how many frames were open outside it.
#[derive(Clone, Copy)]
pub(super) struct Inline {
    pub(super) label: u32,
    pub(super) result: Option<u32>,
    pub(super) frames: usize,
}

/// An Iter's code being compiled for `consumer`, and the code around it.
pub(super) struct Expansion {
    consumer: Consumer,
    outer: Ctx,
}

impl FnGen {
    /// Put `ctx` in place, giving back the one it replaces.
    pub(super) fn swap_ctx(&mut self, ctx: Ctx) -> Ctx {
        Ctx {
            scopes: std::mem::replace(&mut self.scopes, ctx.scopes),
            loops: std::mem::replace(&mut self.loops, ctx.loops),
            subst: std::mem::replace(&mut self.subst, ctx.subst),
            effs: std::mem::replace(&mut self.effs, ctx.effs),
            ret: std::mem::replace(&mut self.ret, ctx.ret),
            inline: std::mem::replace(&mut self.inline, ctx.inline),
        }
    }

    /// The Iter that `e` (of an Iter type) is, evaluating the arguments of
    /// the call that makes it.
    pub(super) fn iter_of(&mut self, c: &mut Compiler, e: &Expr) -> Result<Rc<IterCall>, String> {
        match e {
            Expr::Await(inner) => self.iter_of(c, inner),
            Expr::Var(name) => match self.lookup(name) {
                Some(Binding::Iter(call)) => Ok(call),
                _ => Err(format!("{name} is not an Iter here")),
            },
            Expr::Call(callee, args, new) => match (&callee.node, &*new.borrow()) {
                (Expr::Var(name), None) => self.iter_call(c, e, name, None, &args.all()),
                _ => Err("this call cannot make an Iter".into()),
            },
            Expr::Method(receiver, _, args, chosen) => match chosen.borrow().clone() {
                Callee::Method(method) => self.iter_call(c, e, &method, Some(receiver), &args.all()),
                Callee::Static(f) => self.iter_call(c, e, &f, None, &args.all()),
                _ => Err("a trait's method cannot make an Iter (not yet)".into()),
            },
            _ => Err("only a call makes an Iter".into()),
        }
    }

    /// The call `e` of `name`, with `receiver` as self if it is a method,
    /// making an Iter.
    fn iter_call(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        name: &Rc<str>,
        receiver: Option<&Expr>,
        args: &[&At<Expr>],
    ) -> Result<Rc<IterCall>, String> {
        let CalleeDef {
            def,
            subst,
            effs,
            params,
        } = self.callee(c, e, name)?;
        let mut all: Vec<&Expr> = receiver.into_iter().collect();
        all.extend(args.iter().map(|a| &a.node));
        let args = self.bind_args(c, &all, &params)?;
        Ok(Rc::new(IterCall {
            name: name.clone(),
            def,
            subst,
            effs,
            args,
        }))
    }

    /// The function `name` that the call `e` calls, its type arguments
    /// there, and its parameters' types.
    fn callee(&mut self, c: &mut Compiler, e: &Expr, name: &Rc<str>) -> Result<CalleeDef, String> {
        let callee_ty = self.concrete(
            c.rec
                .callees
                .get(&(e as *const Expr))
                .ok_or_else(|| format!("a call of {name} without a type"))?,
        );
        let def = c
            .fns
            .get(name)
            .cloned()
            .ok_or_else(|| format!("{name} is not a function the compiler knows"))?;
        let Ty::Fn(params, ..) = &callee_ty else {
            return Err(format!("{name} is not a function"));
        };
        let params = params.to_vec();
        let subst: Rc<[Ty]> = c.type_args(name, &callee_ty).into();
        let effs: Rc<[bool]> = c.effect_args(name, &callee_ty).into();
        Ok(CalleeDef {
            def,
            subst,
            effs,
            params,
        })
    }

    /// Evaluate `args`, for parameters of types `params`, in order: how
    /// the code they are passed to reaches each.
    fn bind_args(&mut self, c: &mut Compiler, args: &[&Expr], params: &[Ty]) -> Result<Vec<Binding>, String> {
        let mut out = Vec::new();
        for (arg, ty) in args.iter().zip(params) {
            if matches!(ty, Ty::Iter(..)) {
                out.push(Binding::Iter(self.iter_of(c, arg)?));
                continue;
            }
            match arg {
                Expr::Fn(def) => {
                    out.push(self.closure_arg(c, arg, def)?);
                    continue;
                }
                Expr::Var(name) => {
                    if let Some(binding @ Binding::Closure(_)) = self.lookup(name) {
                        out.push(binding);
                        continue;
                    }
                }
                _ => {}
            }
            self.take(c, arg)?;
            let local = self.local(c.val(ty));
            self.emit(I::LocalSet(local));
            out.push(Binding::Local(local));
        }
        Ok(out)
    }

    /// The function literal `e` (`def`), passed to code compiled here.
    fn closure_arg(&mut self, c: &mut Compiler, e: &Expr, def: &Rc<FnDef>) -> Result<Binding, String> {
        let ty = self.ty(c, e);
        self.closure(c, def, &ty)?;
        let value = self.local(c.val(&ty));
        self.emit(I::LocalSet(value));
        let captured = crate::compile::resolve::free_names(def)
            .into_iter()
            .filter_map(|name| self.lookup(&name).map(|binding| (name, binding)))
            .collect();
        Ok(Binding::Closure(Rc::new(ClosureArg {
            def: def.clone(),
            ty,
            value,
            captured,
            subst: self.subst.clone(),
            effs: self.effs.clone(),
        })))
    }

    /// The call `e` of the function literal `f` with `args`: its code,
    /// compiled here.
    pub(super) fn inline_closure(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        f: &ClosureArg,
        args: &[&At<Expr>],
    ) -> Gen {
        self.inlining("a function")?;
        let Ty::Fn(params, ret, _) = &f.ty else {
            return Err("not a function".into());
        };
        let ret = (**ret).clone();
        // A function literal is lent what it is given: what was made just
        // for that drops once it returns.
        let nodes: Vec<&Expr> = args.iter().map(|arg| &arg.node).collect();
        let temps = self.args(c, &nodes, &[])?;
        let mut scope = Vec::new();
        for (param, ty) in f.def.params.iter().zip(params.iter()).rev() {
            let local = self.local(c.val(ty));
            self.emit(I::LocalSet(local));
            self.lent.insert(local);
            scope.push((param.name.clone(), Binding::Local(local)));
        }
        let _ = e;
        let result = self.local(c.val(&ret));
        let end = self.open(I::Block(BlockType::Empty));
        let outer = self.swap_ctx(Ctx {
            scopes: vec![f.captured.clone(), scope],
            loops: Vec::new(),
            subst: f.subst.clone(),
            effs: f.effs.clone(),
            ret,
            inline: Some(Inline {
                label: end,
                result: Some(result),
                frames: self.frames.len(),
            }),
        });
        let generated = self.block(c, &f.def.body);
        if generated.is_ok() {
            self.emit(I::LocalSet(result));
        }
        self.swap_ctx(outer);
        generated?;
        self.close();
        self.drop_all(c, &temps, true)?;
        self.emit(I::LocalGet(result));
        self.inlined -= 1;
        Ok(())
    }

    /// Code going into a function's code compiled here: one too many
    /// inside another fails.
    fn inlining(&mut self, name: &str) -> Gen {
        self.inlined += 1;
        if self.inlined > MAX_INLINE {
            return Err(format!(
                "{name} takes or makes an Iter and calls itself, which cannot compile (not yet): pass it a function instead"
            ));
        }
        Ok(())
    }

    /// The scope of a function's parameters, bound to `args`.
    fn param_scope(def: &FnDef, args: &[Binding]) -> Vec<(Rc<str>, Binding)> {
        def.params
            .iter()
            .zip(args)
            .map(|(param, binding)| (param.name.clone(), binding.clone()))
            .collect()
    }

    /// `for name in iter { body }`, over an Iter: its code, compiled here,
    /// with the body where it yields.
    pub(super) fn for_iter(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        name: &Rc<str>,
        iter: &Expr,
        body: &Rc<Block>,
    ) -> Gen {
        let call = self.iter_of(c, iter)?;
        let Ty::Iter(item, _) = self.ty(c, iter) else {
            return Err("not an Iter".into());
        };
        self.frames.push(Vec::new());
        let done = self.open(I::Block(BlockType::Empty));
        let consumer = Consumer {
            name: name.clone(),
            site: key(e),
            item: (*item).clone(),
            body: Body::Loop(body.clone()),
            done,
            frames: self.frames.len(),
            level: self.expansions.len(),
            list_of: None,
        };
        self.expand(c, &call, consumer)?;
        self.close();
        self.close_frame(c)?;
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// Compile the code of the Iter `call` for `consumer`.
    pub(super) fn expand(&mut self, c: &mut Compiler, call: &IterCall, mut consumer: Consumer) -> Gen {
        let at_once = self.chunks_at_once(c, call);
        let call = match &at_once {
            Some((chunks, width)) => {
                consumer.list_of = Some(*width);
                chunks
            }
            None => call,
        };
        self.inlining(&call.name)?;
        let def = call.def.clone();
        let body = match &consumer.body {
            Body::Loop(body) => Some(&**body),
            Body::Pull(_) => None,
        };
        self.begin_expansion(c, body);
        let end = self.open(I::Block(BlockType::Empty));
        let inline = Inline {
            label: end,
            result: None,
            frames: self.frames.len(),
        };
        let outer = self.swap_ctx(Ctx {
            scopes: vec![Self::param_scope(&def, &call.args)],
            loops: Vec::new(),
            subst: call.subst.clone(),
            effs: call.effs.clone(),
            ret: Ty::Nil,
            inline: Some(inline),
        });
        self.expansions.push(Expansion {
            consumer: consumer.clone(),
            outer,
        });
        let result = if yields(&def.body) {
            self.block(c, &def.body).map(|()| self.emit(I::Drop))
        } else {
            self.hand_on(c, &def.body)
        };
        let expansion = self.expansions.pop();
        if let Some(expansion) = expansion {
            self.swap_ctx(expansion.outer);
        }
        self.end_expansion();
        result?;
        // Its code handed on an Iter: that one's code, for the same loop.
        if let Some(inner) = self.handed_on.take() {
            self.expand(c, &inner, consumer)?;
        }
        self.close();
        self.inlined -= 1;
        Ok(())
    }

    /// The code of a function making an Iter without yielding: its last
    /// line is the Iter it hands on, which [`Self::expand`] then compiles
    /// for the same loop (with the code around this one in place).
    fn hand_on(&mut self, c: &mut Compiler, body: &Block) -> Gen {
        let Some((last, rest)) = body.stmts.split_last() else {
            return Err("a function making an Iter without yielding has no last line".into());
        };
        let StmtKind::Expr(e) = &last.kind else {
            return Err("a function making an Iter without yielding ends with the Iter it hands on".into());
        };
        self.scopes.push(Vec::new());
        self.frames.push(Vec::new());
        self.resumable(c, false, None, |f, c| f.block_start(c, body))?;
        for stmt in rest {
            self.stmt(c, &stmt.kind, stmt)?;
            self.emit(I::Drop);
        }
        let inner = self.iter_of(c, e)?;
        self.handed_on = Some(inner);
        self.scopes.pop();
        self.close_frame(c)
    }

    /// `yield value`: the loop's body, with its variable the value, in the
    /// loop's own code (its names, its `break` and `continue`).
    pub(super) fn yield_item(&mut self, c: &mut Compiler, value: &Expr) -> Gen {
        let Some(expansion) = self.expansions.pop() else {
            return Err("yield outside an Iter's code".into());
        };
        let consumer = expansion.consumer.clone();
        match &consumer.body {
            Body::Loop(_) => {}
            Body::Pull(pulled) => {
                let generated = self.pull_item(c, value, &consumer, pulled);
                self.expansions.push(expansion);
                generated?;
                self.emit(I::I32Const(0));
                return Ok(());
            }
        }
        let value_ty = self.ty(c, value);
        self.take(c, value)?;
        let mut item = self.local(c.val(&value_ty));
        self.emit(I::LocalSet(item));
        if let Some(width) = consumer.list_of {
            let list = self.local(c.val(&Ty::list(width.ty())));
            let from = Source {
                of: value_ty,
                item: Width::U8,
                to: Some(width),
            };
            // As the loop's body resumes, it has its list.
            self.resumable(c, false, None, |f, c| {
                f.emit(I::LocalGet(item));
                f.list_at_once(c, &from)?;
                f.emit(I::LocalSet(list));
                Ok(())
            })?;
            item = list;
        }
        let inner = self.swap_ctx(expansion.outer);
        let consumed = self.enter_consumer(consumer.level);
        let others = self.expansions.split_off(consumer.level);
        let next = self.open(I::Block(BlockType::Empty));
        self.loops.push(Loop {
            done: consumer.done,
            next,
            outside: consumer.frames,
            round: self.frames.len(),
        });
        self.scopes.push(Vec::new());
        // The round owns its item, unless it moves it on.
        self.frames.push(Vec::new());
        let result = self.round(c, &consumer, item);
        self.scopes.pop();
        self.loops.pop();
        self.close();
        self.expansions.extend(others);
        self.leave_consumer(consumed);
        let outer = self.swap_ctx(inner);
        self.expansions.push(Expansion { consumer, outer });
        result?;
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// A round of the loop `consumer`, whose item is in the local `item`.
    fn round(&mut self, c: &mut Compiler, consumer: &Consumer, item: u32) -> Gen {
        // As it resumes, the round under way has its item, or moved it on.
        self.resumable(c, false, None, |f, c| {
            f.emit(I::LocalGet(item));
            f.bind_value(c, &consumer.name, consumer.site, &consumer.item);
            Ok(())
        })?;
        let Body::Loop(body) = &consumer.body else {
            return Err("internal error: a cursor's yield as a loop's".into());
        };
        self.block(c, body)?;
        let ty = self.block_ty(c, body);
        self.discard(c, &ty)?;
        self.close_frame(c)
    }

    /// The call `e` of `name` (with `receiver` as self if it is a method),
    /// a function taking an Iter: its code, compiled here.
    pub(super) fn inline_call(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        name: &Rc<str>,
        receiver: Option<&Expr>,
        args: &[&At<Expr>],
    ) -> Gen {
        // A call making an Iter is compiled where the Iter is used: here,
        // only its arguments.
        if matches!(self.ty(c, e), Ty::Iter(..)) {
            self.iter_of(c, e)?;
            self.emit(I::I32Const(0));
            return Ok(());
        }
        let CalleeDef {
            def,
            subst,
            effs,
            params,
        } = self.callee(c, e, name)?;
        let mut all: Vec<&Expr> = receiver.into_iter().collect();
        all.extend(args.iter().map(|a| &a.node));
        let bound = self.bind_args(c, &all, &params)?;
        if self.count_at_once(c, name, &bound)? || self.collect_at_once(c, name, &bound)? {
            return Ok(());
        }
        self.inlining(name)?;
        let ret = self.ty(c, e);
        let result = self.local(c.val(&ret));
        let end = self.open(I::Block(BlockType::Empty));
        let outer = self.swap_ctx(Ctx {
            scopes: vec![Self::param_scope(&def, &bound)],
            loops: Vec::new(),
            subst,
            effs,
            ret,
            inline: Some(Inline {
                label: end,
                result: Some(result),
                frames: self.frames.len(),
            }),
        });
        let memo = self.begin_inlined();
        let generated = self.block(c, &def.body);
        self.end_inlined(memo);
        if generated.is_ok() {
            self.emit(I::LocalSet(result));
        }
        self.swap_ctx(outer);
        generated?;
        self.close();
        self.emit(I::LocalGet(result));
        self.inlined -= 1;
        Ok(())
    }

    /// `count` of the items of a list, a range, a string or Bytes, as their
    /// length, without walking them (nothing else happens as they are
    /// walked, so it is the same). Whether it was one.
    fn count_at_once(&mut self, c: &mut Compiler, name: &str, bound: &[Binding]) -> Result<bool, String> {
        let [Binding::Iter(call)] = bound else {
            return Ok(false);
        };
        if name != "Iter.count" || !in_prelude(c, name) {
            return Ok(false);
        }
        let Some(source) = source_of(c, call) else {
            return Ok(false);
        };
        self.get(&call.args[0]);
        if source == Ty::Str {
            crate::compile::builtins::char_len(self, c, &[source], &Ty::Int)?;
        } else {
            crate::compile::builtins::len(self, c, &[source], &Ty::Int)?;
        }
        Ok(true)
    }

    /// `to_list` of the integers of a list or Bytes, or of all of them
    /// made bigger (`bytes.iter().map(u32)`): the whole array at once.
    /// Whether it was one.
    fn collect_at_once(&mut self, c: &mut Compiler, name: &str, bound: &[Binding]) -> Result<bool, String> {
        let [Binding::Iter(call)] = bound else {
            return Ok(false);
        };
        if name != "Iter.to_list" || !in_prelude(c, name) {
            return Ok(false);
        }
        let Some((binding, source)) = widened(c, call) else {
            return Ok(false);
        };
        self.get(&binding);
        self.list_at_once(c, &source)?;
        Ok(true)
    }

    /// If `call` is `chunks` of the integers of Bytes, or of all of them
    /// made bigger: the call of `Bytes.chunks` whose items, as lists of the
    /// integers returned, are the same.
    fn chunks_at_once(&self, c: &Compiler, call: &IterCall) -> Option<(IterCall, Width)> {
        let ("Iter.chunks", [Binding::Iter(items), n]) = (&*call.name, &*call.args) else {
            return None;
        };
        let (bytes, source) = widened(c, items).filter(|_| in_prelude(c, &call.name))?;
        if source.of != Ty::Bytes {
            return None;
        }
        let name = "Bytes.chunks";
        let def = c.fns.get(name).filter(|_| in_prelude(c, name))?;
        let chunks = IterCall {
            name: name.into(),
            def: def.clone(),
            subst: Rc::new([]),
            effs: Rc::new([]),
            args: vec![bytes, n.clone()],
        };
        Some((chunks, source.to.unwrap_or(source.item)))
    }

    /// The integers of the list or Bytes on the stack, as `source` has
    /// them, in a new list.
    fn list_at_once(&mut self, c: &mut Compiler, source: &Source) -> Gen {
        use rt::func::*;
        let Some(to) = source.to.filter(|to| *to != source.item) else {
            return crate::compile::builtins::list(
                self,
                c,
                std::slice::from_ref(&source.of),
                &Ty::list(source.item.ty()),
            );
        };
        let from = source.item;
        let widen = match (from.signed(), from.bits(), to.bits()) {
            (false, 8, 16) => widen_u8_16,
            (false, 8, 32) => widen_u8_32,
            (false, 8, 64) => widen_u8_64,
            (false, 16, 32) => widen_u16_32,
            (false, 16, 64) => widen_u16_64,
            (false, 32, 64) => widen_u32_64,
            (true, 8, 16) => widen_s8_16,
            (true, 8, 32) => widen_s8_32,
            (true, 8, 64) => widen_s8_64,
            (true, 16, 32) => widen_s16_32,
            (true, 16, 64) => widen_s16_64,
            (true, 32, 64) => widen_s32_64,
            _ => return Err(format!("{} does not widen to {}", from.name(), to.name())),
        };
        let st = match &source.of {
            Ty::Bytes => rt::ty::buf,
            ty => match c.lower(ty) {
                Lowered::List { list, .. } => list,
                _ => return Err(format!("a {ty} is not a list")),
            },
        };
        let Lowered::List { list, .. } = c.lower(&Ty::list(to.ty())) else {
            return Err("not a list".into());
        };
        let xs = self.scratch(reference(st), 0);
        self.emit(I::LocalSet(xs));
        // The length twice: the new list's, and how many to widen.
        for field_index in [0, 1, 0] {
            self.emit(I::LocalGet(xs));
            self.emit(I::StructGet {
                struct_type_index: st,
                field_index,
            });
        }
        self.emit(I::Call(widen));
        // No loop is walking it yet.
        self.emit(I::I32Const(0));
        self.emit(I::StructNew(list));
        Ok(())
    }

    /// `return`, with its value on the stack, in a function compiled into
    /// its caller: to the end of its code. Whether it was one.
    pub(super) fn leave_inline(&mut self, c: &mut Compiler) -> Result<bool, String> {
        let Some(inline) = self.inline else {
            return Ok(false);
        };
        match inline.result {
            Some(result) => self.emit(I::LocalSet(result)),
            None => self.emit(I::Drop),
        }
        self.unwind(c, inline.frames)?;
        self.br(inline.label);
        Ok(true)
    }
}

/// Integers walked in order: those of a list or Bytes.
struct Source {
    /// The type of what holds them.
    of: Ty,
    item: Width,
    /// What `map` makes each of them, if it does: a type holding them all.
    to: Option<Width>,
}

/// Whether `name` is the prelude's own function: a program may define its
/// own.
fn in_prelude(c: &Compiler, name: &str) -> bool {
    c.fns
        .get(name)
        .is_some_and(|def| c.prelude.contains(&Rc::as_ptr(def)))
}

/// What `call` walks from end to end, if it is the prelude's Iter of all
/// the items of a list, a range, a string or Bytes: the type of its one
/// argument.
fn source_of(c: &Compiler, call: &IterCall) -> Option<Ty> {
    if !in_prelude(c, &call.name) {
        return None;
    }
    match &*call.name {
        "List.iter" => call.subst.first().map(|item| Ty::list(item.clone())),
        "Range.iter" => Some(Ty::Range),
        "Str.chars" => Some(Ty::Str),
        "Bytes.iter" => Some(Ty::Bytes),
        _ => None,
    }
}

/// If `call` walks all the integers of a list or Bytes, each perhaps made
/// a bigger one by `map(u32)` or the like: what it walks, and how.
/// A conversion that can fail does so at its item, so it is not one.
fn widened(c: &Compiler, call: &IterCall) -> Option<(Binding, Source)> {
    if let ("Iter.map", [Binding::Iter(inner), Binding::Closure(f)]) = (&*call.name, &*call.args) {
        let to = converts_to(&f.def, &f.captured).filter(|_| in_prelude(c, &call.name))?;
        let (binding, mut source) = widened(c, inner)?;
        let from = source.to.unwrap_or(source.item);
        if to.min() > from.min() || to.max() < from.max() {
            return None;
        }
        source.to = Some(to);
        return Some((binding, source));
    }
    let of = source_of(c, call)?;
    let item = match &of {
        Ty::Bytes => Width::U8,
        Ty::List(item) => item.width()?,
        _ => return None,
    };
    Some((call.args.first()?.clone(), Source { of, item, to: None }))
}

/// The integers `f` converts its argument to, if that is all it does:
/// `u32` as a function, or `fn(x) { u32(x) }`.
fn converts_to(f: &FnDef, captured: &[(Rc<str>, Binding)]) -> Option<Width> {
    let ([param], [stmt]) = (&*f.params, &*f.body.stmts) else {
        return None;
    };
    let StmtKind::Expr(e) = &stmt.kind else {
        return None;
    };
    let Expr::Call(callee, args, _) = &**e else {
        return None;
    };
    let (Expr::Var(name), [arg]) = (&callee.node, &*args.given) else {
        return None;
    };
    let is_param = matches!(&arg.node, Expr::Var(x) if *x == param.name);
    if !is_param || *name == param.name || captured.iter().any(|(n, _)| n == name) {
        return None;
    }
    Width::ALL.into_iter().find(|w| w.name().to_lowercase() == **name)
}

/// Whether a call of `def` is compiled into its caller: it takes or makes
/// an Iter.
pub(super) fn inlined(def: &FnDef) -> bool {
    crate::check::mentions_iter(def)
}
