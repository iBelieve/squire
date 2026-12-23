//! Cursors, compiled: `let c = it.cursor()` makes a function of its own
//! (its *pull function*) running the Iter's code, compiled as for a loop
//! whose body returns the item; `c.next()` calls it. The cursor is a
//! struct holding the function and, between calls, everything its code
//! keeps: it stops at a `yield` as a function that can suspend does (see
//! `suspend`), saving its locals in the cursor, and the next call picks
//! up there. Only code using a cursor pays for this: a loop over an Iter
//! is still its code, compiled in place.
//!
//! A cursor's Iter cannot suspend (the checker sees to it), so the only
//! places its code stops are its yields. When the block that made the
//! cursor ends, its Iter's code ends too, as if it returned where it
//! yielded: dropping what it holds, as the interpreter's does.

use super::iter::{Body, ClosureArg, Consumer, IterCall};
use super::*;

/// The cursor struct's fields before the saved locals: the pull function,
/// its state, and whether the cursor's block ended.
const PULL: u32 = 0;
const STATE: u32 = 1;
const STOP: u32 = 2;
const FIELDS: u32 = 3;

/// A cursor's states.
const FRESH: i32 = 0;
const STOPPED_AT_YIELD: i32 = 1;
const DONE: i32 = 2;

/// What a pull function's yields need: the local holding the cursor (and
/// its base struct type), the local to return, and the `Option` type of
/// the items.
#[derive(Clone)]
pub(in crate::compile) struct Pulled {
    st: u32,
    base: u32,
    out: u32,
    option: Ty,
}

/// Where a value the pull function starts with comes from, in the code
/// making the cursor.
enum From {
    Local(u32),
    Field { local: u32, env: u32, field: u32 },
}

impl FnGen {
    /// `receiver.cursor()`: its pull function, and the cursor for it.
    pub(super) fn make_cursor(&mut self, c: &mut Compiler, receiver: &Expr) -> Gen {
        let Ty::Iter(item, _) = self.ty(c, receiver) else {
            return Err("cursor() of something that is not an Iter".into());
        };
        let item = (*item).clone();
        let call = self.iter_of(c, receiver)?;
        let (base, pull_ty) = c.cursor_types(&item);
        let state = c.m.reserve_type();
        let func = c.m.add_func(pull_ty);
        c.m.declare(func);

        let option = Ty::option(item.clone());
        let mut p = FnGen::new(self.subst.clone(), vec![reference(base)], option.clone(), false);
        p.effs = self.effs.clone();
        let st = p.local(reference(state));
        let mut moved = Vec::new();
        let call = self.move_call(c, &mut p, &call, &mut moved);
        let out = p.local(c.val(&option));
        p.begin_pulling();
        let pulled = Pulled {
            st,
            base,
            out,
            option: option.clone(),
        };
        p.pull_code(c, &call, &item, pulled)?;

        let (none, _) = option_cases(c, &option)?;
        let mut prologue = vec![
            I::LocalGet(0),
            I::RefCastNullable(HeapType::Concrete(state)),
            I::LocalSet(st),
            I::LocalGet(st),
            I::StructGet {
                struct_type_index: base,
                field_index: STATE,
            },
            I::I32Const(DONE),
            I::I32Eq,
            I::If(BlockType::Empty),
        ];
        prologue.extend(none);
        prologue.extend([I::Return, I::End]);
        let set_state = |state: i32| {
            vec![
                I::LocalGet(st),
                I::I32Const(state),
                I::StructSet {
                    struct_type_index: base,
                    field_index: STATE,
                },
            ]
        };
        let was_stopped = vec![
            I::LocalGet(st),
            I::StructGet {
                struct_type_index: base,
                field_index: STATE,
            },
            I::I32Const(STOPPED_AT_YIELD),
            I::I32Eq,
        ];
        let locals = p.end_pulling(
            st,
            state,
            FIELDS,
            out,
            prologue,
            set_state(STOPPED_AT_YIELD),
            was_stopped,
            set_state(DONE),
        )?;
        c.cursor_state(state, base, &locals);
        let body = p.finish(c)?;
        c.m.define_func(func, body);

        // The cursor: the values its code starts with in their fields.
        self.emit(I::RefFunc(func));
        self.emit(I::I32Const(FRESH));
        self.emit(I::I32Const(0));
        for (i, val) in locals.iter().enumerate() {
            let local = st + 1 + i as u32;
            match moved.iter().find(|(l, _)| *l == local) {
                Some((_, From::Local(from))) => self.emit(I::LocalGet(*from)),
                Some((_, From::Field { local, env, field })) => {
                    self.emit(I::LocalGet(*local));
                    self.emit(I::StructGet {
                        struct_type_index: *env,
                        field_index: *field,
                    });
                }
                None => emit_zero(self, *val),
            }
        }
        self.emit(I::StructNew(state));
        Ok(())
    }

    /// The Iter `call`, for the pull function `p`: each value it reaches
    /// here, in a local of `p`'s (noted in `moved`).
    fn move_call(
        &self,
        c: &mut Compiler,
        p: &mut FnGen,
        call: &IterCall,
        moved: &mut Vec<(u32, From)>,
    ) -> Rc<IterCall> {
        Rc::new(IterCall {
            name: call.name.clone(),
            def: call.def.clone(),
            subst: call.subst.clone(),
            effs: call.effs.clone(),
            args: call
                .args
                .iter()
                .map(|b| self.move_binding(c, p, b, moved))
                .collect(),
        })
    }

    fn move_binding(
        &self,
        c: &mut Compiler,
        p: &mut FnGen,
        binding: &Binding,
        moved: &mut Vec<(u32, From)>,
    ) -> Binding {
        let mut take = |val: ValType, from: From| {
            let local = p.local(val);
            moved.push((local, from));
            local
        };
        match binding {
            Binding::Local(l) => Binding::Local(take(self.local_type(*l), From::Local(*l))),
            Binding::Boxed(l, boxed) => Binding::Boxed(take(reference(*boxed), From::Local(*l)), *boxed),
            Binding::Captured { local, env, field } => {
                let val = c.env_field(*env, *field);
                Binding::Local(take(
                    val,
                    From::Field {
                        local: *local,
                        env: *env,
                        field: *field,
                    },
                ))
            }
            Binding::CapturedBox {
                local,
                env,
                field,
                boxed,
            } => Binding::Boxed(
                take(
                    reference(*boxed),
                    From::Field {
                        local: *local,
                        env: *env,
                        field: *field,
                    },
                ),
                *boxed,
            ),
            Binding::Iter(call) => Binding::Iter(self.move_call(c, p, call, moved)),
            Binding::Constant(i) => Binding::Constant(i.clone()),
            Binding::Closure(f) => {
                let value = take(self.local_type(f.value), From::Local(f.value));
                let captured = f
                    .captured
                    .iter()
                    .map(|(name, b)| (name.clone(), self.move_binding(c, p, b, moved)))
                    .collect();
                Binding::Closure(Rc::new(ClosureArg {
                    def: f.def.clone(),
                    ty: f.ty.clone(),
                    value,
                    captured,
                    subst: f.subst.clone(),
                    effs: f.effs.clone(),
                }))
            }
        }
    }

    /// A pull function's code: the Iter's, whose yields return their
    /// items; then, at its end, `None`.
    fn pull_code(&mut self, c: &mut Compiler, call: &IterCall, item: &Ty, pulled: Pulled) -> Gen {
        let option = pulled.option.clone();
        self.frames.push(Vec::new());
        let done = self.open(I::Block(BlockType::Empty));
        let consumer = Consumer {
            name: "".into(),
            site: 0,
            item: item.clone(),
            body: Body::Pull(pulled),
            done,
            frames: self.frames.len(),
            level: self.expansions.len(),
            list_of: None,
        };
        self.expand(c, call, consumer)?;
        self.close();
        self.close_frame(c)?;
        let (none, _) = option_cases(c, &option)?;
        for i in none {
            self.emit(i);
        }
        self.emit(I::Return);
        Ok(())
    }

    /// `yield value` in a pull function: return the item, and go on from
    /// here at the next call (or end, if the cursor's block ended).
    pub(super) fn pull_item(
        &mut self,
        c: &mut Compiler,
        value: &Expr,
        consumer: &Consumer,
        pulled: &Pulled,
    ) -> Gen {
        self.take(c, value)?;
        let item = self.local(c.val(&consumer.item));
        self.emit(I::LocalSet(item));
        let (_, some) = option_cases(c, &pulled.option)?;
        let (st, base) = (pulled.st, pulled.base);
        let (done, frames) = (consumer.done, consumer.frames);
        self.pull_site(
            pulled.out,
            |f| {
                f.emit(some.0);
                f.emit(I::LocalGet(item));
                f.emit(some.1);
            },
            |f| {
                f.emit(I::LocalGet(st));
                f.emit(I::StructGet {
                    struct_type_index: base,
                    field_index: STOP,
                });
            },
            |f| {
                f.unwind(c, frames)?;
                f.br(done);
                Ok(())
            },
        )
    }

    /// The cursor in the local `local` (of the [`Compiler::cursor_types`]
    /// `base` and `pull`) ends with its block: if its Iter's code stopped
    /// at a yield, it ends there.
    pub(super) fn stop_cursor(&mut self, local: u32, (base, pull): (u32, u32)) {
        self.emit(I::LocalGet(local));
        self.emit(I::StructGet {
            struct_type_index: base,
            field_index: STATE,
        });
        self.emit(I::I32Const(STOPPED_AT_YIELD));
        self.emit(I::I32Eq);
        self.open(I::If(BlockType::Empty));
        self.emit(I::LocalGet(local));
        self.emit(I::I32Const(1));
        self.emit(I::StructSet {
            struct_type_index: base,
            field_index: STOP,
        });
        self.emit(I::LocalGet(local));
        self.emit(I::LocalGet(local));
        self.emit(I::StructGet {
            struct_type_index: base,
            field_index: PULL,
        });
        self.emit(I::CallRef(pull));
        self.emit(I::Drop);
        self.close();
    }
}

/// `c.next()`, with the cursor on the stack: call its pull function.
pub(in crate::compile) fn next(f: &mut FnGen, c: &mut Compiler, item: &Ty) -> Gen {
    let (base, pull) = c.cursor_types(item);
    let cursor = f.local(reference(base));
    f.emit(I::LocalTee(cursor));
    f.emit(I::LocalGet(cursor));
    f.emit(I::StructGet {
        struct_type_index: base,
        field_index: PULL,
    });
    f.emit(I::CallRef(pull));
    Ok(())
}

/// The code making `None` of the `Option` type `option`, and the parts of
/// making `Some` around its value: its tag, then its struct.
fn option_cases(
    c: &mut Compiler,
    option: &Ty,
) -> Result<(Vec<I<'static>>, (I<'static>, I<'static>)), String> {
    let Lowered::Enum { base, cases } = c.lower(option) else {
        return Err(format!("{option} is not an Option"));
    };
    let tag = |name: &str| cases.iter().position(|(n, _)| &**n == name);
    let (Some(none), Some(some)) = (tag("None"), tag("Some")) else {
        return Err(format!("{option} is not an Option"));
    };
    let Some(CaseBody { ty: held, .. }) = &cases[some].1 else {
        return Err("Some holds nothing".into());
    };
    Ok((
        vec![I::I32Const(none as i32), I::StructNew(base)],
        (I::I32Const(some as i32), I::StructNew(*held)),
    ))
}
