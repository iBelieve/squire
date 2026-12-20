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
    scopes: Vec<Vec<(Rc<str>, Binding)>>,
    loops: Vec<(u32, u32, usize)>,
    subst: Rc<[Ty]>,
    effs: Rc<[bool]>,
    ret: Ty,
    inline: Option<Inline>,
}

/// Where `return` goes in a function compiled into its caller: the label
/// after its code, the local for its value (none for an Iter's code,
/// whose `return` ends it), and how many frames were open outside it.
#[derive(Clone, Copy)]
pub(super) struct Inline {
    label: u32,
    result: Option<u32>,
    frames: usize,
}

/// An Iter's code being compiled for `consumer`, and the code around it.
pub(super) struct Expansion {
    consumer: Consumer,
    outer: Ctx,
}

impl FnGen {
    /// Put `ctx` in place, giving back the one it replaces.
    fn swap_ctx(&mut self, ctx: Ctx) -> Ctx {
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
            Expr::Call(callee, args, new) => match (&**callee, &*new.borrow()) {
                (Expr::Var(name), None) => self.iter_call(c, e, name, None, args),
                _ => Err("this call cannot make an Iter".into()),
            },
            Expr::Method(receiver, _, args, chosen) => match chosen.borrow().clone() {
                Callee::Method(method) => self.iter_call(c, e, &method, Some(receiver), args),
                Callee::Static(f) => self.iter_call(c, e, &f, None, args),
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
        args: &[Expr],
    ) -> Result<Rc<IterCall>, String> {
        let CalleeDef {
            def,
            subst,
            effs,
            params,
        } = self.callee(c, e, name)?;
        let mut all: Vec<&Expr> = receiver.into_iter().collect();
        all.extend(args);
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
        args: &[Expr],
    ) -> Gen {
        self.inlining("a function")?;
        let Ty::Fn(params, ret, _) = &f.ty else {
            return Err("not a function".into());
        };
        let ret = (**ret).clone();
        let mut scope = Vec::new();
        for ((param, ty), arg) in f.def.params.iter().zip(params.iter()).zip(args) {
            self.take(c, arg)?;
            let local = self.local(c.val(ty));
            self.emit(I::LocalSet(local));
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
        };
        self.expand(c, &call, consumer)?;
        self.close();
        self.close_frame(c)?;
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// Compile the code of the Iter `call` for `consumer`.
    pub(super) fn expand(&mut self, c: &mut Compiler, call: &IterCall, consumer: Consumer) -> Gen {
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
        let body = match &consumer.body {
            Body::Loop(body) => body.clone(),
            Body::Pull(pulled) => {
                let generated = self.pull_item(c, value, &consumer, pulled);
                self.expansions.push(expansion);
                generated?;
                self.emit(I::I32Const(0));
                return Ok(());
            }
        };
        let item_ty = self.ty(c, value);
        self.take(c, value)?;
        let item = self.local(c.val(&item_ty));
        self.emit(I::LocalSet(item));
        let inner = self.swap_ctx(expansion.outer);
        let consumed = self.enter_consumer(consumer.level);
        let others = self.expansions.split_off(consumer.level);
        let next = self.open(I::Block(BlockType::Empty));
        self.loops.push((consumer.done, next, consumer.frames));
        self.scopes.push(Vec::new());
        self.emit(I::LocalGet(item));
        let lending = std::mem::replace(&mut self.lending, true);
        self.bind_value(c, &consumer.name, consumer.site, &consumer.item);
        self.lending = lending;
        let result = self.block(c, &body).and_then(|()| {
            let ty = self.block_ty(c, &body);
            self.discard(c, &ty)
        });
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

    /// The call `e` of `name` (with `receiver` as self if it is a method),
    /// a function taking an Iter: its code, compiled here.
    pub(super) fn inline_call(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        name: &Rc<str>,
        receiver: Option<&Expr>,
        args: &[Expr],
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
        all.extend(args);
        let bound = self.bind_args(c, &all, &params)?;
        if self.count_at_once(c, name, &bound)? {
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

    /// `count` of the items of a list, a range or a string, as their
    /// length, without walking them (nothing else happens as they are
    /// walked, so it is the same). Whether it was one.
    fn count_at_once(&mut self, c: &mut Compiler, name: &str, bound: &[Binding]) -> Result<bool, String> {
        let [Binding::Iter(call)] = bound else {
            return Ok(false);
        };
        // Only the prelude's own count and sources: a program may define
        // its own.
        let prelude = |name: &str| {
            c.fns
                .get(name)
                .is_some_and(|def| c.prelude.contains(&Rc::as_ptr(def)))
        };
        if name != "Iter.count" || call.args.len() != 1 || !prelude(name) || !prelude(&call.name) {
            return Ok(false);
        }
        let source = match &*call.name {
            "List.iter" => match call.subst.first() {
                Some(item) => Ty::list(item.clone()),
                None => return Ok(false),
            },
            "Range.iter" => Ty::Range,
            "Str.chars" => Ty::Str,
            _ => return Ok(false),
        };
        self.get(&call.args[0]);
        if source == Ty::Str {
            crate::compile::builtins::char_len(self, c, &[source], &Ty::Int)?;
        } else {
            crate::compile::builtins::len(self, c, &[source], &Ty::Int)?;
        }
        Ok(true)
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

/// Whether a call of `def` is compiled into its caller: it takes or makes
/// an Iter.
pub(super) fn inlined(def: &FnDef) -> bool {
    crate::check::mentions_iter(def)
}
