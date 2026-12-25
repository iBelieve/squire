//! Calls of small functions, compiled in place: `self.peek(0)` is the
//! code of `peek`, not a call. A lexer looks at the next byte, and asks
//! what kind it is, for every byte: a call costs more than either.
//! Cranelift could do this too, but it looks at every call and takes about
//! three times as long; the compiler knows which functions are small.
//!
//! A function goes into its callers if its code is small ([`LIMIT`], by
//! [`Size`]) and has no loop (whose time dwarfs the call's), makes no
//! function, handles no resource (what a call replaced drops as it
//! returns) and cannot suspend. What it does is the same as when called:
//! its arguments are evaluated first, in order, and its names are its own.
//!
//! One argument can wait: text, as in `ports.get(name).ok_or("no port for
//! {name}")`, is made only where the function's code uses it. Most of the
//! time it does not, and making it costs far more than the rest. Nobody can
//! tell, as making it changes nothing and cannot fail
//! ([`FnGen::can_wait`]; a string of more than 256 MiB can, which is then an
//! error only if it is used), and the code does nothing before it that could
//! change what it says ([`Quiet`]).
//!
//! Text for a parameter used in one place, as in `out.push("{a}, {b}")`, is
//! handed over as its parts, so that `push_str` can add each of them with no
//! string made of them first ([`text`]).

use super::*;
use crate::ast::{Filled, Node, Stmt, walk};
use crate::prove::Proofs;

/// The biggest function compiled in place, by [`Size`]. What it calls is
/// too, as long as they fit in this together. This much takes in a check of
/// what kind a character is, or a read with a check for the end; twice as
/// much makes neither a lexer faster nor programs bigger.
const LIMIT: u32 = 24;

/// How much code a call is, with an operator as 1 and a name or a number
/// as nothing.
const CALL: u32 = 3;
/// How much code making an object is.
const MAKE: u32 = 8;

/// A function small enough to compile in place: about how much code it is.
pub(in crate::compile) struct Small {
    /// Whether this is it without the checks of what it asks of its caller.
    right: bool,
    size: u32,
    /// Whether it leaves before its end (`return` or `?`).
    leaves: bool,
    /// The types of its expressions: a generic function's depend on the copy.
    types: Vec<Ty>,
    /// Whether its last parameter can be made late: it is used in one place,
    /// and the code only looks at values until then.
    late: bool,
    /// Whether each parameter is used in one place at most.
    once: Vec<bool>,
    /// Whether the first thing it does is hand its parameters to a call, as
    /// `push` does: nothing can be seen before that.
    direct: Vec<bool>,
}

/// The functions being compiled in place, and the locals they use.
#[derive(Default)]
pub(super) struct Inlining {
    /// The name of each function whose code this is, the innermost last:
    /// none goes into itself.
    names: Vec<Rc<str>>,
    /// How much more code may go in the innermost one.
    left: Option<u32>,
    /// The locals that the innermost one has used.
    used: Vec<u32>,
    /// The locals that those done used, for the next to use again: a
    /// function that can suspend saves all its locals each time it does.
    free: Vec<(ValType, u32)>,
}

impl Inlining {
    /// In the code of the function `name`.
    pub(super) fn of(name: Rc<str>) -> Inlining {
        Inlining {
            names: vec![name],
            ..Inlining::default()
        }
    }

    /// Whether code is being compiled in place.
    pub(super) fn active(&self) -> bool {
        self.left.is_some()
    }
}

impl FnGen {
    /// The function `name`, in the copy for `type_args` and `effs`, if
    /// calls of it here are compiled in place.
    pub(super) fn small(
        &self,
        c: &mut Compiler,
        name: &Rc<str>,
        right: bool,
        type_args: &[Ty],
        effs: &[bool],
    ) -> Option<Rc<Small>> {
        let def = &c.fns[name];
        let small = c
            .small
            .entry((Rc::as_ptr(def), right))
            .or_insert_with(|| Size::of(def, &c.proofs, right).map(Rc::new))
            .clone()?;
        if small.size > self.inlining.left.unwrap_or(LIMIT) || self.inlining.names.contains(name) {
            return None;
        }
        let scheme = &c.checker.globals()[name].scheme;
        let Ty::Fn(params, _, eff) = concrete_in(&c.checker.plain(&scheme.ty), type_args, effs) else {
            return None;
        };
        let subst = c.body_types(name, type_args);
        let plain = |ty: &Ty| !matches!(ty, Ty::Iter(..)) && !c.checker.affine(ty);
        let plain = eff != crate::types::Eff::Suspends
            && params.iter().all(plain)
            && (small.types.iter()).all(|ty| plain(&concrete_in(ty, &subst, effs)));
        plain.then_some(small)
    }

    /// A call of the function `name` with `args` (its receiver first), as
    /// its code.
    pub(super) fn call_small(
        &mut self,
        c: &mut Compiler,
        name: &Rc<str>,
        small: &Small,
        (type_args, effs): (Vec<Ty>, Vec<bool>),
        args: &[&At<Expr>],
    ) -> Gen {
        let def = c.fns[name].clone();
        let (_, ret) = c.signature(name, &type_args)?;
        // The arguments: a number stays one in the function's code.
        let mut scope = Vec::new();
        let mut locals = Vec::new();
        for (i, (param, arg)) in def.params.iter().zip(args).enumerate() {
            if small.late && i + 1 == args.len() && self.can_wait(c, arg) {
                let start = self.code.len();
                // Its locals are its own until the function's code, where it
                // goes, is done.
                let free = std::mem::take(&mut self.inlining.free);
                self.expr(c, arg)?;
                let its = std::mem::replace(&mut self.inlining.free, free);
                locals.extend(its.into_iter().map(|(_, local)| local));
                let code = self.code.split_off(start);
                scope.push((param.name.clone(), Binding::Late(code.into())));
                continue;
            }
            if small.once[i]
                && let Some(parts) = self.text_parts(c, arg, &mut locals)?
            {
                let later = &args[i + 1..];
                if !small.direct[i] || !later.iter().all(|arg| self.is_quiet(c, arg)) {
                    self.check_length(c, &parts)?;
                }
                scope.push((param.name.clone(), Binding::Text(parts.into())));
                continue;
            }
            self.expr(c, arg)?;
            let binding = match self.take_number() {
                Some(i) => Binding::Constant(i),
                None => {
                    let val = c.val(&self.ty(arg));
                    let local = self.free_local(val);
                    self.emit(I::LocalSet(local));
                    locals.push(local);
                    Binding::Local(local)
                }
            };
            scope.push((param.name.clone(), binding));
        }
        let subst = c.body_types(name, &type_args).into();
        let val = c.val(&ret);
        // As the caller resumes, all of it ran before.
        self.resumable(c, false, Some(val), |f, c| {
            let left = f.inlining.left.unwrap_or(LIMIT) - small.size;
            let left = f.inlining.left.replace(left);
            let used = std::mem::replace(&mut f.inlining.used, locals);
            f.inlining.names.push(name.clone());
            let leaving = small.leaves.then(|| {
                let result = f.local(val);
                (f.open(I::Block(BlockType::Empty)), result)
            });
            let outer = f.swap_ctx(iter::Ctx {
                scopes: vec![scope],
                loops: Vec::new(),
                subst,
                effs: effs.into(),
                ret,
                inline: leaving.map(|(label, result)| iter::Inline {
                    label,
                    result: Some(result),
                    frames: f.frames.len(),
                }),
                right: small.right.then(|| def.clone()),
            });
            let memo = f.begin_inlined();
            let generated = f.block(c, &def.body);
            f.end_inlined(memo);
            f.swap_ctx(outer);
            generated?;
            if let Some((_, result)) = leaving {
                f.emit(I::LocalSet(result));
                f.close();
                f.emit(I::LocalGet(result));
            }
            f.inlining.names.pop();
            f.inlining.left = left;
            let locals = std::mem::replace(&mut f.inlining.used, used);
            f.free_locals(locals);
            Ok(())
        })
    }

    /// Whether `e` is text that can as well be made later, or never: its
    /// parts are names, fields and lengths, which cannot fail.
    pub(super) fn can_wait(&self, c: &Compiler, e: &Expr) -> bool {
        match e {
            Expr::Str(_) => true,
            Expr::Interp(pieces) => pieces.iter().all(|piece| match piece {
                Piece::Text(_) => true,
                Piece::Code(e) => self.is_quiet(c, e),
            }),
            _ => false,
        }
    }

    /// Whether `e` only reads what is there for sure.
    pub(super) fn only_reads(&self, c: &Compiler, e: &Expr) -> bool {
        match e {
            Expr::Str(_) | Expr::Int(..) | Expr::Bool(_) | Expr::Char(..) | Expr::Float(_) => true,
            // A global may have no value yet.
            Expr::Var(name) => self.lookup(name).is_some() || c.consts.contains_key(name),
            Expr::Field(of, _) => self.only_reads(c, of),
            Expr::Method(of, name, args, chosen) => {
                matches!(&**name, "len" | "byte_len" | "char_len")
                    && matches!(chosen, Callee::Builtin)
                    && args.all().is_empty()
                    && self.only_reads(c, of)
            }
            _ => false,
        }
    }

    /// A local that code compiled in place used before, or a new one.
    pub(super) fn free_local(&mut self, val: ValType) -> u32 {
        match self.inlining.free.iter().rposition(|(ty, _)| *ty == val) {
            Some(at) => self.inlining.free.swap_remove(at).1,
            None => self.new_local(val),
        }
    }

    /// The code that used these locals is done.
    pub(super) fn free_locals(&mut self, locals: Vec<u32>) {
        for local in locals {
            let val = self.local_type(local);
            self.inlining.free.push((val, local));
        }
    }

    /// Note that the code being compiled in place uses `local`.
    pub(super) fn use_local(&mut self, local: u32) {
        self.inlining.used.push(local);
    }
}

/// Adds up how much code a function is.
struct Size<'c> {
    proofs: &'c Proofs,
    right: bool,
    size: u32,
    leaves: bool,
    types: Vec<Ty>,
}

impl Size<'_> {
    /// `def`, if it is small and holds nothing that keeps it a call: without
    /// the checks of what it asks of its caller, if that is `right`.
    fn of(def: &FnDef, proofs: &Proofs, right: bool) -> Option<Small> {
        if def.keeps.get() && !proofs.proved(Check::Kept(def)) {
            return None;
        }
        let mut s = Size {
            proofs,
            right,
            size: 0,
            leaves: false,
            types: Vec::new(),
        };
        s.block(&def.body)?;
        let mut quiet = Quiet {
            name: def.params.last().map(|p| &*p.name),
            uses: 0,
        };
        let late = quiet.block(&def.body) && quiet.uses == 1;
        let mut uses = vec![0; def.params.len()];
        walk(&def.body, true, &mut |node, _| {
            if let Node::Expr(Expr::Var(name)) = node
                && let Some(i) = def.params.iter().position(|p| p.name == *name)
            {
                uses[i] += 1;
            }
        });
        Some(Small {
            right,
            late,
            once: uses.iter().map(|&n| n <= 1).collect(),
            direct: (def.params.iter()).map(|p| handed_on(def, &p.name)).collect(),
            size: s.size,
            leaves: s.leaves,
            types: s.types,
        })
    }

    /// `n` more; `None` once it is too much.
    fn add(&mut self, n: u32) -> Option<()> {
        self.size += n;
        (self.size <= LIMIT).then_some(())
    }

    fn block(&mut self, block: &Block) -> Option<()> {
        block.stmts.iter().try_for_each(|stmt| match &stmt.kind {
            StmtKind::Let(_, _, value, _) | StmtKind::Expr(value) => self.expr(value),
            StmtKind::Unpack(pattern, value) => {
                self.pattern(pattern)?;
                self.expr(value)
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                self.pattern(pattern)?;
                self.expr(value)?;
                self.block(otherwise)
            }
            StmtKind::Assign(target, op, value) => {
                self.add(1 + u32::from(op.is_some()))?;
                match target {
                    Target::Var(_) => {}
                    Target::Index(list, index) => {
                        self.add(CALL)?;
                        self.expr(list)?;
                        self.expr(index)?;
                    }
                    Target::Field(object, _) => self.expr(object)?,
                }
                self.expr(value)
            }
            StmtKind::Return(value) => {
                self.leaves = true;
                self.add(1)?;
                value.iter().try_for_each(|value| self.expr(value))
            }
            // One that cannot fail is no code.
            StmtKind::Contract(contract) => {
                let right = self.right && !contract.ensures;
                (right || self.proofs.proved(Check::Contract(&raw const **contract))).then_some(())
            }
            StmtKind::ToElse => Some(()),
            StmtKind::Fn(_)
            | StmtKind::Type(_)
            | StmtKind::Trait(_)
            | StmtKind::Impl(_)
            | StmtKind::Yield(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Test(..) => None,
        })
    }

    fn all<'e>(&mut self, exprs: impl IntoIterator<Item = &'e At<Expr>>) -> Option<()> {
        exprs.into_iter().try_for_each(|e| self.expr(e))
    }

    fn expr(&mut self, e: &At<Expr>) -> Option<()> {
        self.types.extend(e.known_ty().cloned());
        match &e.node {
            Expr::Nil
            | Expr::Bool(_)
            | Expr::Int(..)
            | Expr::Float(_)
            | Expr::Char(..)
            | Expr::Var(_)
            | Expr::Case(_) => Some(()),
            Expr::Str(_) => self.add(CALL),
            Expr::List(items, _) | Expr::Tuple(items) => {
                self.add(MAKE + items.len() as u32)?;
                self.all(items)
            }
            Expr::Await(x) => self.expr(x),
            Expr::Start(_) => None,
            Expr::Unary(_, x) | Expr::Field(x, _) => {
                self.add(1)?;
                self.expr(x)
            }
            Expr::Try(x) => {
                self.leaves = true;
                self.add(MAKE)?;
                self.expr(x)
            }
            Expr::Binary(_, a, b) | Expr::And(a, b) | Expr::Or(a, b) => {
                self.add(1)?;
                self.expr(a)?;
                self.expr(b)
            }
            Expr::Index(a, b) => {
                self.add(CALL)?;
                self.expr(a)?;
                self.expr(b)
            }
            Expr::Range(a, b) => {
                self.add(MAKE)?;
                self.expr(a)?;
                self.expr(b)
            }
            // `u8('a')`: a number.
            Expr::Call(callee, args, _)
                if matches!(&callee.node, Expr::Var(f) if Width::ALL.iter().any(|w| w.name().to_lowercase() == **f))
                    && matches!(&args.given[..], [arg] if matches!(arg.node, Expr::Int(..) | Expr::Char(..))) =>
            {
                Some(())
            }
            // Its message is code for when it fails: next to nothing where
            // the function is called, but it has to go somewhere.
            Expr::Call(callee, args, _)
                if matches!(&callee.node, Expr::Var(f) if &**f == "assert")
                    && matches!(args.given.get(1).map(|why| &why.node), Some(Expr::Interp(_))) =>
            {
                self.add(CALL)?;
                self.expr(&args.given[0])?;
                let Expr::Interp(pieces) = &args.given[1].node else {
                    unreachable!("seen above")
                };
                pieces.iter().try_for_each(|piece| match piece {
                    Piece::Text(_) => self.add(1),
                    Piece::Code(e) => {
                        self.add(CALL)?;
                        self.expr(e)
                    }
                })
            }
            // It only ends by failing, so there is no loop to speak of.
            Expr::While(cond, body) if matches!(cond.node, Expr::Bool(true)) && only_fails(body) => {
                self.block(body)
            }
            Expr::Call(callee, args, _) => {
                self.add(CALL)?;
                self.expr(callee)?;
                self.all(args.all())
            }
            Expr::Method(receiver, _, args, _) => {
                self.add(CALL)?;
                self.expr(receiver)?;
                self.all(args.all())
            }
            Expr::Record(_, fields, base, filled) => {
                // The fields left out are code here too.
                let defaults = Filled::defaults(filled);
                self.add(MAKE + fields.len() as u32 + defaults.len() as u32)?;
                self.all(defaults.iter().map(|(_, value)| value))?;
                self.all(fields.iter().map(|(_, value)| value))?;
                self.all(base.as_deref())
            }
            // A `return` in a Body only ends that.
            Expr::Block(block) | Expr::Body(block) => self.block(block),
            Expr::If(cond, then, otherwise) => {
                self.add(1)?;
                self.expr(cond)?;
                self.block(then)?;
                self.all(otherwise.as_deref())
            }
            Expr::IfAll(all, otherwise) => {
                self.expr(all)?;
                self.expr(otherwise)
            }
            Expr::Match(subject, arms, _) => {
                self.expr(subject)?;
                arms.iter().try_for_each(|arm| {
                    self.pattern(&arm.pattern)?;
                    self.all(arm.guard.as_ref())?;
                    self.expr(&arm.body)
                })
            }
            Expr::While(..) | Expr::WhileLet(..) | Expr::For(..) | Expr::Fn(_) | Expr::Interp(_) => None,
        }
    }

    fn pattern(&mut self, pattern: &Pattern) -> Option<()> {
        match pattern {
            Pattern::Any | Pattern::Bind(_) => Some(()),
            Pattern::Tuple(parts) => {
                self.add(parts.len() as u32)?;
                parts.iter().try_for_each(|p| self.pattern(p))
            }
            Pattern::Fields(p) => {
                self.add(p.fields.len() as u32)?;
                p.fields.iter().try_for_each(|(_, p)| self.pattern(p))
            }
            Pattern::Case(_, inner) => {
                self.add(2)?;
                inner.iter().try_for_each(|p| self.pattern(p))
            }
            Pattern::Or(either) => either.iter().try_for_each(|p| self.pattern(p)),
            _ => self.add(2),
        }
    }
}

/// Whether the first thing `def` does is call something with its parameter
/// `name`, and other parameters and their fields.
fn handed_on(def: &FnDef, name: &str) -> bool {
    // Reading a global can fail, or run code.
    fn plain(def: &FnDef, e: &At<Expr>) -> bool {
        match &e.node {
            Expr::Var(name) => def.params.iter().any(|p| p.name == *name),
            Expr::Field(of, _) => plain(def, of),
            _ => false,
        }
    }
    let Some(StmtKind::Expr(call)) = def.body.stmts.first().map(|stmt| &stmt.kind) else {
        return false;
    };
    let args: Vec<&At<Expr>> = match &call.node {
        Expr::Method(receiver, _, args, _) => std::iter::once(&**receiver).chain(args.all()).collect(),
        Expr::Call(_, args, _) => args.all(),
        _ => return false,
    };
    args.iter().all(|arg| plain(def, arg))
        && (args.iter()).any(|arg| matches!(&arg.node, Expr::Var(v) if **v == *name))
}

/// Whether `body` is just `assert(false, why)`: in a `while true`, code that
/// fails where a value of any type goes.
fn only_fails(body: &Block) -> bool {
    matches!(&body.stmts[..], [Stmt { kind: StmtKind::Expr(e), .. }] if matches!(&e.node, Expr::Call(callee, args, _)
        if matches!(&callee.node, Expr::Var(f) if &**f == "assert")
            && matches!(args.given.first().map(|ok| &ok.node), Some(Expr::Bool(false)))))
}

/// Looks for the uses of the parameter `name` in code that changes nothing
/// and calls nothing, but for an `assert`.
struct Quiet<'a> {
    name: Option<&'a str>,
    uses: u32,
}

impl Quiet<'_> {
    fn block(&mut self, block: &Block) -> bool {
        block.stmts.iter().all(|stmt| match &stmt.kind {
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::Return(e) => e.iter().all(|e| self.expr(e)),
            _ => false,
        })
    }

    fn expr(&mut self, e: &Expr) -> bool {
        match e {
            Expr::Var(name) => {
                self.uses += u32::from(self.name == Some(&**name));
                true
            }
            Expr::Nil
            | Expr::Bool(_)
            | Expr::Int(..)
            | Expr::Float(_)
            | Expr::Char(..)
            | Expr::Str(_)
            | Expr::Case(_) => true,
            Expr::Field(of, _) | Expr::Unary(_, of) => self.expr(of),
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Binary(_, a, b) => self.expr(a) && self.expr(b),
            Expr::Interp(pieces) => pieces.iter().all(|piece| match piece {
                Piece::Text(_) => true,
                Piece::Code(e) => self.expr(e),
            }),
            Expr::Call(callee, args, _) => {
                let quiet = match &callee.node {
                    Expr::Case(_) => true,
                    Expr::Var(f) => &**f == "assert",
                    _ => false,
                };
                quiet && args.all().iter().all(|arg| self.expr(arg))
            }
            Expr::Block(block) => self.block(block),
            Expr::If(cond, then, otherwise) => {
                self.expr(cond) && self.block(then) && otherwise.iter().all(|e| self.expr(e))
            }
            Expr::Match(subject, arms, _) => {
                self.expr(subject)
                    && arms
                        .iter()
                        .all(|arm| arm.guard.iter().all(|e| self.expr(e)) && self.expr(&arm.body))
            }
            Expr::While(_, body) => only_fails(body) && self.block(body),
            _ => false,
        }
    }
}
