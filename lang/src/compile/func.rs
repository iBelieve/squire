//! Generating one function's code: Squire's expressions and statements as
//! WebAssembly instructions.
//!
//! Every expression leaves exactly one value of its type's WebAssembly
//! type on the stack (Nil leaves an i32 0), so a block's value is its last
//! statement's, as in the interpreter. Control flow is structured: `if`,
//! loops and `match` are blocks, `break`, `continue` and `return` branch
//! out of them, and a branch leaves the code after it unreachable, which
//! WebAssembly accepts whatever it would have left on the stack.

use super::coverage::{self, kind, note};
use super::helpers::{self, Owed};
use super::ints;
use super::layout;
use super::module::Code;
use super::resolve::{self, key};
use super::suspend::{Suspending, suspends};
use super::{CaseBody, Compiler, Constant, Lowered, concrete_in, reference, rt};
use crate::ast::{
    At, BinOp, Block, Callee, Contract, Expr, FieldsPattern, Filled, FnDef, Form, Holds, Maker, Node,
    Pattern, Piece, Share, StmtKind, Target, UnOp, changes_late, shares_late, walk, walk_expr, walk_stmt,
};
use crate::check::{collection, is_self, map_types, type_key};
use crate::interp::stays;
use crate::prove::Check;
use crate::types::{Ty, Width};
use crate::value::Floats;
use std::collections::BTreeMap;
use std::rc::Rc;
use wasm_encoder::{BlockType, HeapType, Instruction as I, ValType};

type Gen = Result<(), String>;

mod constant;
mod filled;
mod iter;
mod small;
mod text;

pub(super) use small::Small;

/// How code reaches a name.
#[derive(Clone)]
pub(super) enum Binding {
    /// In a local.
    Local(u32),
    /// In a box (of this struct type) held by a local.
    Boxed(u32, u32),
    /// Captured by this closure: a field of its environment, which the
    /// local holds as this struct type.
    Captured { local: u32, env: u32, field: u32 },
    /// A box captured by this closure.
    CapturedBox {
        local: u32,
        env: u32,
        field: u32,
        boxed: u32,
    },
    /// A Range: where it starts and ends, in two locals.
    Range(u32, u32),
    /// An Iter: no value, but the call making it (see [`iter`]).
    Iter(Rc<iter::IterCall>),
    /// A function literal passed to code compiled into its caller: its
    /// value is in a local, and a call of it is its code (see [`iter`]).
    Closure(Rc<iter::ClosureArg>),
    /// The function of this name passed to code compiled into its caller:
    /// its value is in the local, and a call of it is one of the function.
    Function(Rc<str>, u32),
    /// Always this number.
    Constant(I<'static>),
    /// Code that makes the value, once it is needed (see [`small`]).
    Late(Rc<[I<'static>]>),
    /// The parts of a string that is made once it is needed, or never (see
    /// [`text`]).
    Text(Rc<[text::Part]>),
    /// A list held in locals, an item in each (see [`super::split`]).
    Split(Rc<[u32]>),
}

/// The items that make a list held in locals, and whether the one item is
/// repeated: `[item].repeat(n)`, or `[a, b, c]`.
fn split_items(value: &At<Expr>) -> Option<(&[At<Expr>], bool)> {
    match &value.node {
        Expr::List(items, _) => Some((items, false)),
        Expr::Method(base, ..) => match &base.node {
            Expr::List(items, _) => Some((items, true)),
            _ => None,
        },
        _ => None,
    }
}

/// The most locals a function may have: what engines accept
/// (wasmparser's limit, which Wasmtime uses).
const MAX_LOCALS: usize = 50_000;

/// The runtime's functions that always fail (throw `$fail`).
const NEVER_RETURN: [u32; 18] = [
    rt::func::fail,
    rt::func::fail_assert,
    rt::func::fail_todo,
    rt::func::fail_overflow,
    rt::func::fail_div0,
    rt::func::fail_index,
    rt::func::fail_index_in,
    rt::func::fail_place,
    rt::func::fail_walked,
    rt::func::fail_walked_in,
    rt::func::fail_pop,
    rt::func::fail_empty_in,
    rt::func::fail_too_long,
    rt::func::fail_too_long_in,
    rt::func::fail_slice,
    rt::func::fail_slice_in,
    rt::func::fail_byte_at,
    rt::func::fail_added,
];

/// A step on the way to an item that changes where it is: the locals of
/// the list (or Map) it goes into, of type `ty`, and of the index there.
struct Step {
    list: u32,
    index: u32,
    ty: Ty,
}

/// A list a loop walks: its local and struct type, and the local that is
/// 1 until the walk ends.
#[derive(Clone, Copy)]
struct Walk {
    l: u32,
    list: u32,
    on: u32,
    /// If the loop may wait, the local with the runtime's note of it
    /// (`$walk`), for tasks that change the list meanwhile.
    noted: Option<u32>,
    /// Whether it is a list of resources, which may drop once the walk ends.
    owns: bool,
}

/// Where the runtime's `$walk` keeps a list's items as they were.
const WALK_WAS: u32 = 2;

/// What a call was lent, and was made for it, both to give up after it.
#[derive(Default, Clone)]
pub(super) struct Passed {
    /// What is in use, in locals, that stays where it is.
    lent: Vec<(u32, Ty)>,
    /// What was made just to be lent.
    temps: Temps,
}

/// Locals holding what was made, or lent, just for a call, with their types.
type Temps = Vec<(u32, Ty)>;

/// A part of a value matched, holding a resource, that the pattern does not
/// name.
struct Unbound {
    local: u32,
    ty: Ty,
    /// Left out only if each of these locals holds the number beside it:
    /// the patterns between `|`s it is in, and which of them fits.
    when: Vec<(u32, i32)>,
}

/// What a pattern between `|`s names: the name, the local its value is in,
/// and its type.
type Named = (Rc<str>, u32, Ty);

/// A loop whose body is being compiled.
#[derive(Clone, Copy)]
struct Loop {
    /// The labels `break` and `continue` branch to.
    done: u32,
    next: u32,
    /// How many frames were open outside the loop, and outside this round
    /// of it: over an Iter, that one's code has frames in between.
    outside: usize,
    round: usize,
}

/// A list in the local `list`, of type `ty`, that only the `let` name in the
/// local `name` reads: see [`helpers::lend`].
#[derive(Clone)]
struct Reading {
    list: u32,
    name: u32,
    ty: Ty,
    /// The statement of its block that is the last to use the name.
    until: usize,
}

pub struct FnGen {
    /// What each type parameter stands for in this copy of the function.
    subst: Rc<[Ty]>,
    /// Whether each of its effect parameters suspends, in this copy.
    pub(super) effs: Rc<[bool]>,
    params: u32,
    param_types: Vec<ValType>,
    locals: Vec<ValType>,
    code: Vec<I<'static>>,
    scopes: Vec<Vec<(Rc<str>, Binding)>>,
    /// The function's result type.
    ret: Ty,
    /// How many blocks are open: labels are numbered by this.
    depth: u32,
    /// The innermost loops.
    loops: Vec<Loop>,
    /// For each [`Expr::IfAll`] whose conditions are being compiled, the
    /// innermost last: the label its else is at, and how many frames were
    /// open outside it.
    elses: Vec<(u32, usize)>,
    /// What leaving code must drop, innermost last: for each block, the
    /// locals that own a resource (or a value holding one), and for each
    /// call whose arguments are running, what it has taken so far. Each
    /// is dropped the last first, as the interpreter's `drop_all`.
    frames: Vec<Vec<(u32, Ty)>>,
    /// The lists loops are walking, innermost last: the frame of each
    /// loop, and the list's [`Walk`]. Leaving the frame ends the walk, so
    /// the list can change again.
    walking: Vec<(usize, Walk)>,
    /// The values in locals that code uses where they stay (see
    /// [`crate::interp`]'s `lend`), innermost last: leaving the frame ends that.
    lends: Vec<(usize, (u32, Ty))>,
    /// The `let` names that only read a list, which are not done with yet:
    /// the frame of each, and what it reads. Leaving the frame gives the
    /// list back, so it can change without a copy again.
    reading: Vec<(usize, Reading)>,
    /// Locals short code sequences share, by type (see [`Self::scratch`]).
    scratch: Vec<(ValType, Vec<u32>)>,
    /// Locals lent a resource (parameters not marked `own`, and what a
    /// match that only looks binds): never moved or dropped here.
    lent: std::collections::HashSet<u32>,
    /// Whether the pattern being compiled binds lent names.
    lending: bool,
    /// Whether what is being given names is lent by a function: the names
    /// lend it on, and it ends with their scope.
    naming_loan: bool,
    /// Whether the pattern being compiled is a `let`'s, whose boxed names
    /// have boxes from when the block started.
    unpacking: bool,
    /// The parts holding resources that the pattern being compiled does
    /// not name, in locals: if it matches (and does not lend), they drop.
    unbound: Vec<Unbound>,
    /// In a pattern between `|`s: what it names, each in a local. It is
    /// bound once one of them fits.
    named: Option<Vec<Named>>,
    /// Whether this is `main`, where names outside any block are globals.
    top: bool,
    /// The function's name, for the name section and its closures' names.
    pub name: String,
    /// If its code writes a Stream, the local holding the writer (see
    /// `stream`).
    pub(super) writer: Option<u32>,
    /// Its parameters' and locals' names, for the name section.
    local_names: BTreeMap<u32, String>,
    /// Whether it can suspend, and how (see `suspend`).
    pub(super) suspending: Suspending,
    /// In a function compiled into its caller, where `return` goes.
    inline: Option<iter::Inline>,
    /// The function whose code this is, if all that it asks is known to be
    /// true ([`crate::prove::Proofs::is_right`]).
    pub(super) right: Option<Rc<FnDef>>,
    /// The Iters whose code is being compiled here, the innermost last.
    expansions: Vec<iter::Expansion>,
    /// The Iter that the code of an Iter that does not yield hands on.
    handed_on: Option<(Rc<iter::IterCall>, Passed)>,
    /// How many functions' code is being compiled into this one.
    inlined: u32,
    /// The small functions whose code is being compiled in place.
    inlining: small::Inlining,
}

impl FnGen {
    pub fn new(subst: Rc<[Ty]>, params: Vec<ValType>, ret: Ty, top: bool) -> FnGen {
        FnGen {
            subst,
            effs: Rc::new([]),
            params: params.len() as u32,
            param_types: params,
            locals: Vec::new(),
            code: Vec::new(),
            scopes: Vec::new(),
            ret,
            depth: 0,
            loops: Vec::new(),
            elses: Vec::new(),
            frames: Vec::new(),
            walking: Vec::new(),
            lends: Vec::new(),
            reading: Vec::new(),
            scratch: Vec::new(),
            lent: Default::default(),
            lending: false,
            naming_loan: false,
            unpacking: false,
            unbound: Vec::new(),
            named: None,
            top,
            name: String::new(),
            writer: None,
            local_names: BTreeMap::new(),
            suspending: Suspending::default(),
            inline: None,
            right: None,
            expansions: Vec::new(),
            handed_on: None,
            inlined: 0,
            inlining: Default::default(),
        }
    }

    /// Note that this is the code of the top-level function `name`.
    pub(super) fn is_code_of(&mut self, name: &Rc<str>) {
        self.inlining = small::Inlining::of(name.clone());
    }

    /// Finish the function (see [`finish`](Self::finish)) as function
    /// `index` of the module, with its names.
    pub fn define(mut self, c: &mut Compiler, index: u32) -> Result<(), String> {
        c.m.name_func(index, std::mem::take(&mut self.name));
        c.m.name_locals(index, std::mem::take(&mut self.local_names));
        let body = self.finish(c)?;
        c.m.define_func(index, body);
        Ok(())
    }

    /// The function's code, or an error if it needs more locals than
    /// WebAssembly engines accept.
    pub fn finish(self, c: &Compiler) -> Result<Code, String> {
        let mut locals = self.param_types;
        locals.extend(self.locals);
        let code = layout::pack(self.code, c.m.layouts(), &mut locals);
        let locals = locals.split_off(self.params as usize);
        if locals.len() > MAX_LOCALS {
            return Err(format!(
                "a function needs {} WebAssembly locals, more than the {MAX_LOCALS} engines accept: split it into smaller functions",
                locals.len()
            ));
        }
        Ok(Code::func(locals, &code))
    }

    /// How many locals the function has.
    pub fn locals(&self) -> usize {
        self.locals.len()
    }

    pub(super) fn emit(&mut self, i: I<'static>) {
        // A call that always fails does not come back: saying so keeps
        // values the code around it uses out of the stack (Cranelift keeps
        // what lives across a call in memory, even on a path rarely taken).
        let fails = matches!(i, I::Call(func) if NEVER_RETURN.contains(&func));
        self.code.push(i);
        if fails {
            self.code.push(I::Unreachable);
        }
    }

    /// Take back an integer constant, if the code so far ends with one (an
    /// integer's, or a character's made an integer).
    pub(super) fn take_constant(&mut self) -> Option<i64> {
        match self.code[..] {
            [.., I::I64Const(n)] => {
                self.code.pop();
                Some(n)
            }
            [.., I::I32Const(n), I::I64ExtendI32U] => {
                self.code.truncate(self.code.len() - 2);
                Some(i64::from(n as u32))
            }
            _ => None,
        }
    }

    /// Cut the i64 on the stack to an i32. One that was just made of an
    /// i32 is that again: the parts of a calculation on 32-bit integers are
    /// i64s only where something else looks at them.
    pub(super) fn wrap(&mut self) {
        if let Some(n) = self.take_constant() {
            self.emit(I::I32Const(n as i32));
        } else if let Some(I::I64ExtendI32U | I::I64ExtendI32S) = self.code.last() {
            self.code.pop();
        } else {
            self.emit(I::I32WrapI64);
        }
    }

    /// Take back the constant the code so far ends with, if it does: an
    /// integer, a character or a Bool.
    fn take_number(&mut self) -> Option<I<'static>> {
        if let Some(I::I32Const(_)) = self.code.last() {
            return self.code.pop();
        }
        self.take_constant().map(I::I64Const)
    }

    /// Leave the start and the end of the Range on the stack there instead.
    /// One that the code so far ends with making is not made.
    pub(super) fn range_ends(&mut self) {
        if let Some(I::StructNew(rt::ty::range)) = self.code.last() {
            self.code.pop();
            return;
        }
        let r = self.local(reference(rt::ty::range));
        self.emit(I::LocalTee(r));
        self.emit(I::StructGet {
            struct_type_index: rt::ty::range,
            field_index: 0,
        });
        self.emit(I::LocalGet(r));
        self.emit(I::StructGet {
            struct_type_index: rt::ty::range,
            field_index: 1,
        });
    }

    /// How many instructions so far.
    pub(super) fn code_len(&self) -> usize {
        self.code.len()
    }

    /// Replace the instruction at `at`.
    pub(super) fn patch(&mut self, at: usize, i: I<'static>) {
        self.code[at] = i;
    }

    /// Put `code` before all the code so far: a whole block, or straight
    /// code, so the labels of what follows stay as they are.
    pub(super) fn prepend(&mut self, code: Vec<I<'static>>) {
        self.code.splice(0..0, code);
    }

    pub(super) fn local(&mut self, val: ValType) -> u32 {
        if self.inlining.active() {
            let local = self.free_local(val);
            self.use_local(local);
            return local;
        }
        self.new_local(val)
    }

    /// A local nothing used before.
    fn new_local(&mut self, val: ValType) -> u32 {
        self.locals.push(val);
        self.params + self.locals.len() as u32 - 1
    }

    /// The `n`th scratch local of type `val`: shared by every short
    /// sequence that sets and reads it with no other code (nor another
    /// sequence) in between, so a long function needs a few, not one per
    /// `+` (which a function that can suspend saves at each pause).
    pub(super) fn scratch(&mut self, val: ValType, n: usize) -> u32 {
        let at = match self.scratch.iter().position(|(ty, _)| *ty == val) {
            Some(at) => at,
            None => {
                self.scratch.push((val, Vec::new()));
                self.scratch.len() - 1
            }
        };
        while self.scratch[at].1.len() <= n {
            let l = self.new_local(val);
            self.scratch[at].1.push(l);
        }
        self.scratch[at].1[n]
    }

    /// Open a block, loop or if: its label.
    pub(super) fn open(&mut self, i: I<'static>) -> u32 {
        self.emit(i);
        self.depth += 1;
        self.depth
    }

    pub(super) fn close(&mut self) {
        self.emit(I::End);
        self.depth -= 1;
    }

    /// Branch to `label`.
    pub(super) fn br(&mut self, label: u32) {
        self.emit(I::Br(self.depth - label));
    }

    /// Branch to `labels[i]` for the i32 `i` on the stack, or to
    /// `default`.
    pub(super) fn br_table(&mut self, labels: &[u32], default: u32) {
        let targets: Vec<u32> = labels.iter().map(|l| self.depth - l).collect();
        self.emit(I::BrTable(targets.into(), self.depth - default));
    }

    pub(super) fn br_if(&mut self, label: u32) {
        self.emit(I::BrIf(self.depth - label));
    }

    /// The type of `e`, for code that only uses its value: a secret is as what
    /// it is a secret of.
    pub(super) fn ty(&self, e: &At<Expr>) -> Ty {
        self.shown_ty(e).open().clone()
    }

    /// The type of `e` as it shows, which a secret does not.
    pub(super) fn shown_ty(&self, e: &At<Expr>) -> Ty {
        self.concrete(e.ty()).unlent()
    }

    /// The type of `e`, for code that keeps or drops its value: it says
    /// whether that is lent.
    pub(super) fn held(&self, c: &Compiler, e: &At<Expr>) -> Ty {
        let ty = self.concrete(e.ty());
        match e.is_lent() && c.checker.affine(&ty) {
            true => Ty::lent(&ty),
            false => ty,
        }
    }

    pub(super) fn concrete(&self, ty: &Ty) -> Ty {
        concrete_in(ty, &self.subst, &self.effs)
    }

    fn lookup(&self, name: &str) -> Option<Binding> {
        self.scopes
            .iter()
            .rev()
            .flat_map(|s| s.iter().rev())
            .find(|(n, _)| **n == *name)
            .map(|(_, b)| b.clone())
    }

    fn bind(&mut self, name: &Rc<str>, binding: Binding) {
        // Internal names (" box f") start with a space. Locals of code
        // compiled in place are used again, so have no one name.
        if !self.inlining.active()
            && let Binding::Local(local) | Binding::Boxed(local, _) = binding
            && !name.starts_with(' ')
        {
            self.local_names.entry(local).or_insert_with(|| name.to_string());
        }
        self.scopes
            .last_mut()
            .expect("in a scope")
            .push((name.clone(), binding));
    }

    /// Whether the `var` statement `kind` makes a list held in locals: the
    /// program's walk found it never needs the list, and its items are
    /// numbers or Bools, in a function that cannot suspend.
    fn splits(&mut self, c: &mut Compiler, kind: &StmtKind, value: &At<Expr>) -> bool {
        if !c.split.contains_key(&key(kind)) || self.can_suspend() {
            return false;
        }
        let Some((items, _)) = split_items(value) else {
            return false;
        };
        let val = c.val(&self.ty(&items[0]));
        matches!(val, ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64)
    }

    /// `var name = [item].repeat(size)`, held in locals: `item` in each. Or
    /// `var name = [a, b, c]`: each item in its own, in order.
    fn split_list(&mut self, c: &mut Compiler, name: &Rc<str>, value: &At<Expr>, size: u32) -> Gen {
        let Some((items, repeated)) = split_items(value) else {
            return Err("a list held in locals that is made by neither repeat nor a list literal".into());
        };
        let val = c.val(&self.ty(&items[0]));
        let mut locals = Vec::new();
        for item in items {
            self.expr(c, item)?;
            let local = self.local(val);
            self.emit(I::LocalSet(local));
            locals.push(local);
        }
        if repeated {
            let first = locals[0];
            for _ in 1..size {
                let local = self.local(val);
                self.emit(I::LocalGet(first));
                self.emit(I::LocalSet(local));
                locals.push(local);
            }
        }
        self.bind(name, Binding::Split(locals.into()));
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// The local that holds `list[index]`, if the list is held in locals.
    fn split_at(&self, list: &At<Expr>, index: &At<Expr>) -> Option<u32> {
        let Expr::Var(name) = &list.node else { return None };
        let Some(Binding::Split(locals)) = self.lookup(name) else {
            return None;
        };
        let at = usize::try_from(super::split::known(&index.node)?).ok()?;
        locals.get(at).copied()
    }

    /// Bind `name` to the value on the stack: in a new local, or a new box
    /// if `site` needs one.
    fn bind_value(&mut self, c: &mut Compiler, name: &Rc<str>, site: usize, ty: &Ty) {
        let val = c.val(ty);
        // A `let`'s box, made when its block started.
        if self.unpacking
            && c.boxed.contains(&site)
            && let Some(binding @ Binding::Boxed(..)) = self.lookup(&format!(" box {name}"))
        {
            let tmp = self.local(val);
            self.emit(I::LocalSet(tmp));
            self.set(&binding, tmp);
            self.bind(name, binding);
            return;
        }
        if c.boxed.contains(&site) {
            let boxed = c.box_type(val);
            let local = self.local(reference(boxed));
            self.emit(I::StructNew(boxed));
            self.emit(I::LocalSet(local));
            self.bind(name, Binding::Boxed(local, boxed));
        } else {
            let local = self.local(val);
            self.emit(I::LocalSet(local));
            self.bind(name, Binding::Local(local));
            if self.lending {
                self.lent.insert(local);
            } else {
                self.own(c, local, ty);
                if self.naming_loan {
                    self.lent.insert(local);
                }
            }
        }
    }

    /// Push the value of `binding`.
    fn get(&mut self, binding: &Binding) {
        match *binding {
            // No value: the checker lets an Iter be used only where it is
            // compiled away.
            Binding::Iter(_) => self.emit(I::I32Const(0)),
            Binding::Range(start, end) => {
                self.emit(I::LocalGet(start));
                self.emit(I::LocalGet(end));
                self.emit(I::StructNew(rt::ty::range));
            }
            Binding::Closure(ref f) => self.emit(I::LocalGet(f.value)),
            Binding::Function(_, value) => self.emit(I::LocalGet(value)),
            Binding::Constant(ref i) => self.emit(i.clone()),
            Binding::Late(ref code) => self.code.extend(code.iter().cloned()),
            Binding::Text(_) => unreachable!("only a name's value makes the string"),
            Binding::Split(_) => unreachable!("a list held in locals is only named to reach an item"),
            Binding::Local(local) => self.emit(I::LocalGet(local)),
            Binding::Boxed(local, boxed) => {
                self.emit(I::LocalGet(local));
                self.emit(I::StructGet {
                    struct_type_index: boxed,
                    field_index: 0,
                });
            }
            Binding::Captured { local, env, field } => {
                self.emit(I::LocalGet(local));
                self.emit(I::StructGet {
                    struct_type_index: env,
                    field_index: field,
                });
            }
            Binding::CapturedBox {
                local,
                env,
                field,
                boxed,
            } => {
                self.emit(I::LocalGet(local));
                self.emit(I::StructGet {
                    struct_type_index: env,
                    field_index: field,
                });
                self.emit(I::StructGet {
                    struct_type_index: boxed,
                    field_index: 0,
                });
            }
        }
    }

    /// Take the value (of type `val`) on the stack off it, to
    /// [`get`](Self::get) again: a number as it is, anything else in a
    /// local.
    fn keep(&mut self, val: ValType) -> Binding {
        if let Some(number) = self.take_number() {
            return Binding::Constant(number);
        }
        let local = self.local(val);
        self.emit(I::LocalSet(local));
        Binding::Local(local)
    }

    /// Store the value in local `value` to `binding`.
    fn set(&mut self, binding: &Binding, value: u32) {
        match *binding {
            Binding::Range(..) | Binding::Iter(_) | Binding::Closure(_) | Binding::Function(..) => {}
            Binding::Local(local) => {
                self.emit(I::LocalGet(value));
                self.emit(I::LocalSet(local));
            }
            Binding::Boxed(local, boxed) => {
                self.emit(I::LocalGet(local));
                self.emit(I::LocalGet(value));
                self.emit(I::StructSet {
                    struct_type_index: boxed,
                    field_index: 0,
                });
            }
            Binding::CapturedBox {
                local,
                env,
                field,
                boxed,
            } => {
                self.emit(I::LocalGet(local));
                self.emit(I::StructGet {
                    struct_type_index: env,
                    field_index: field,
                });
                self.emit(I::LocalGet(value));
                self.emit(I::StructSet {
                    struct_type_index: boxed,
                    field_index: 0,
                });
            }
            Binding::Captured { .. } => unreachable!("a captured variable that can change is boxed"),
            Binding::Constant(_) | Binding::Late(_) | Binding::Text(_) | Binding::Split(_) => {
                unreachable!("a constant never changes")
            }
        }
    }

    // Functions.

    /// Top-level statements, as the body of `main` (or of one part of it).
    pub fn top_level(&mut self, c: &mut Compiler, stmts: &[crate::ast::Stmt]) -> Gen {
        for stmt in stmts {
            let sites = self.can_suspend() && self.stmt_has_sites(c, &stmt.kind);
            self.resumable(c, sites, None, |f, c| {
                // A resource the statement makes and does not keep.
                let mut made = None;
                match &stmt.kind {
                    StmtKind::Fn(_) | StmtKind::Type(_) => note(|| coverage::stmt(&stmt.kind).into()),
                    // The build checked it.
                    StmtKind::Expr(_) if stmt.comptime => note(|| "stmt comptime assert".into()),
                    // The build worked it out: its value goes in as it is.
                    StmtKind::Let(name, ..) if stmt.comptime => {
                        note(|| "stmt const".into());
                        let value = c
                            .checker
                            .built
                            .get(name)
                            .cloned()
                            .ok_or_else(|| format!("{name} has no value from the build"))?;
                        let ty = c.globals[name].1.clone();
                        f.constant_value(c, &value, &ty)?;
                        f.set_global(c, name);
                    }
                    // A resource it holds drops once the program is done:
                    // the next `_`, maybe of another type, retires it.
                    StmtKind::Let(name, _, value, _) if &**name == "_" => {
                        note(|| coverage::stmt(&stmt.kind).into());
                        f.take(c, value)?;
                        let ty = f.ty(value);
                        if let Some((_, held)) = c.globals.get(name).cloned() {
                            f.retire_global(c, name, &held)?;
                            c.globals.remove(name);
                        }
                        if c.checker.affine(&ty) {
                            let global = c.define_global(name, ty);
                            f.emit(I::GlobalSet(global));
                        } else {
                            f.emit(I::Drop);
                        }
                    }
                    StmtKind::Let(name, _, value, _) => {
                        note(|| coverage::stmt(&stmt.kind).into());
                        f.take(c, value)?;
                        let ty = f.ty(value);
                        // A global defined again drops what it held once the
                        // program is done.
                        if c.checker.affine(&ty) {
                            f.retire_global(c, name, &ty)?;
                        }
                        f.set_global(c, name);
                    }
                    // Its names are globals.
                    StmtKind::Unpack(pattern, value) => {
                        note(|| coverage::stmt(&stmt.kind).into());
                        f.take(c, value)?;
                        let ty = f.ty(value);
                        let s = f.local(c.val(&ty));
                        f.emit(I::LocalSet(s));
                        let mut named = Vec::new();
                        let mut unbound = Vec::new();
                        f.unpack_top(c, pattern, s, &ty, &mut named, &mut unbound)?;
                        // What the pattern does not name drops; then the
                        // globals take the rest, as a `let` each.
                        f.drop_all(c, &unbound, true)?;
                        for (name, local, ty) in named {
                            if c.checker.affine(&ty) {
                                f.retire_global(c, name, &ty)?;
                            }
                            f.emit(I::LocalGet(local));
                            f.set_global(c, name);
                        }
                    }
                    StmtKind::Expr(e) if !stays(e) && c.checker.affine(&f.ty(e)) => {
                        let ty = f.held(c, e);
                        f.stmt(c, &stmt.kind, stmt)?;
                        let local = f.local(c.val(&ty));
                        f.emit(I::LocalSet(local));
                        made = Some((local, ty));
                    }
                    kind => {
                        f.stmt(c, kind, stmt)?;
                        f.emit(I::Drop);
                    }
                }
                if let Some((local, ty)) = made {
                    f.emit(I::LocalGet(local));
                    let drop = helpers::drop(c, &ty)?;
                    f.emit(I::Call(drop));
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Drop the resources the program's globals hold, once it is done: the
    /// ones globals held before they were defined again (in order), then
    /// those globals still hold, by name. One failing does not stop the
    /// rest: the first failure is thrown at the end.
    pub fn drop_globals(&mut self, c: &mut Compiler) -> Gen {
        let first = self.local(reference(rt::ty::bytes));
        let settle = helpers::settle(c, Owed::Retired);
        self.emit(I::Call(settle));
        self.emit(I::LocalSet(first));
        let mut held: Vec<(Rc<str>, u32, Ty)> = c
            .globals
            .iter()
            .filter(|(_, (_, ty))| c.checker.affine(ty))
            .map(|(name, (global, ty))| (name.clone(), *global, ty.clone()))
            .collect();
        held.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, global, ty) in held {
            let drop = helpers::drop(c, &ty)?;
            self.guarded(c, first, |f| {
                f.emit(I::GlobalGet(global));
                f.emit(I::Call(drop));
                Ok(())
            })?;
        }
        self.throw_first(first);
        Ok(())
    }

    /// Take apart the tuple or record in the local `s` (of type `ty`) for a top-level
    /// `let`: the parts `pattern` names, in locals, go in `named`, and
    /// those holding resources that it does not name in `unbound`.
    fn unpack_top<'p>(
        &mut self,
        c: &mut Compiler,
        pattern: &'p Pattern,
        s: u32,
        ty: &Ty,
        named: &mut Vec<(&'p str, u32, Ty)>,
        unbound: &mut Vec<(u32, Ty)>,
    ) -> Gen {
        note(|| coverage::pattern(pattern).into());
        match pattern {
            Pattern::Bind(name) => named.push((name, s, ty.clone())),
            Pattern::Any if c.checker.affine(ty) => unbound.push((s, ty.clone())),
            Pattern::Any => {}
            pattern => {
                let Lowered::Record { ty: st, fields } = c.lower(ty) else {
                    return Err(format!("a {ty} does not come apart"));
                };
                for (i, (part, (_, part_ty))) in inner_patterns(pattern, &fields).zip(&fields).enumerate() {
                    let local = self.local(c.val(part_ty));
                    self.get_field(s, st, i);
                    self.emit(I::LocalSet(local));
                    self.unpack_top(c, part, local, part_ty, named, unbound)?;
                }
            }
        }
        Ok(())
    }

    /// The global `name` (of type `ty`, holding a resource) is defined
    /// again: what it held drops when the program is done.
    fn retire_global(&mut self, c: &mut Compiler, name: &str, ty: &Ty) -> Gen {
        let (global, _) = c.globals[name].clone();
        let drop = helpers::drop_any(c, ty)?;
        let owe = helpers::owe(c, Owed::Retired);
        self.emit(I::GlobalGet(global));
        self.emit(I::RefFunc(drop));
        self.emit(I::Call(owe));
        Ok(())
    }

    /// A function's body: its parameters bound (`params` are their types,
    /// numbered from `first`), and its value left as its result.
    pub(super) fn function_body(
        &mut self,
        c: &mut Compiler,
        def: &FnDef,
        params: &[Ty],
        env: Option<Vec<(Rc<str>, Binding)>>,
    ) -> Gen {
        if self.block_has_sites(c, &def.body) {
            self.begin_suspending();
        }
        self.scopes.push(Vec::new());
        self.frames.push(Vec::new());
        // As it resumes, all this was done before it suspended.
        self.resumable(c, false, None, |f, c| {
            let first = u32::from(env.is_some());
            if let Some(captures) = env {
                for (name, binding) in captures {
                    f.bind(&name, binding);
                }
            }
            for (i, (param, ty)) in def.params.iter().zip(params).enumerate() {
                let index = first + i as u32;
                if c.boxed.contains(&key(param)) {
                    f.emit(I::LocalGet(index));
                    f.bind_value(c, &param.name, key(param), ty);
                } else {
                    f.bind(&param.name, Binding::Local(index));
                    // A parameter not marked own is lent: the caller drops it.
                    if param.own {
                        f.own(c, index, ty);
                    } else {
                        f.lent.insert(index);
                    }
                }
            }
            // Never read: it ends as it starts.
            match f.writer {
                Some(writer) => f.leave_if_stopped(c, writer),
                None => Ok(()),
            }
        })?;
        match Self::keeps(c, def) {
            true => self.keeping(c, &def.body, &params[0])?,
            false => self.block_in_scope(c, &def.body)?,
        }
        if self.writer.is_some() {
            // Its last line has no value.
            self.emit(I::Drop);
            self.ended_well(c)?;
        }
        self.scopes.pop();
        self.close_frame(c)?;
        if self.can_suspend() {
            let ret = c.val(&self.ret);
            self.end_suspending(c, Some(ret))?;
        }
        Ok(())
    }

    /// The code from here on uses the value of the place `e`, in `local` and
    /// of type `ty`, where it stays, until the innermost frame closes or
    /// code leaves that: if it holds resources, they do not drop meanwhile.
    /// (A variable's cannot, if it was lent them all along, or if it owns
    /// them and the code run before then does not name it: `named`.)
    fn lend(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        local: u32,
        ty: &Ty,
        named: impl FnOnce(&str) -> bool,
    ) -> Gen {
        if !c.checker.affine(ty) {
            return Ok(());
        }
        if let Expr::Var(name) = e
            && let Some(binding) = self.lookup(name)
            && (matches!(binding, Binding::Local(local) if self.lent.contains(&local)) || !named(name))
        {
            return Ok(());
        }
        let lend = helpers::in_use(c, "use", ty)?;
        self.resumable(c, false, None, |f, _| {
            f.emit(I::LocalGet(local));
            f.emit(I::Call(lend));
            Ok(())
        })?;
        self.lends.push((self.frames.len() - 1, (local, ty.clone())));
        Ok(())
    }

    /// The values in the locals `lent` are used no more: drop what waited
    /// for that.
    pub(super) fn end_lends(&mut self, c: &mut Compiler, lent: &[(u32, Ty)]) -> Gen {
        for (local, ty) in lent.iter().rev() {
            let unlend = helpers::in_use(c, "end use", ty)?;
            self.emit(I::LocalGet(*local));
            self.emit(I::Call(unlend));
        }
        if !lent.is_empty() {
            self.drop_unused(c);
        }
        Ok(())
    }

    /// Drop what waited until nothing used it, if that is so now, throwing
    /// the first failure.
    fn drop_unused(&mut self, c: &mut Compiler) {
        let first = self.settle_unowned(c);
        self.throw_first(first);
    }

    /// Drop what waited until nothing used it, if that is so now: gives the
    /// local that the first failure is in, or null.
    pub(super) fn settle_unowned(&mut self, c: &mut Compiler) -> u32 {
        let settle = helpers::settle(c, Owed::Unowned);
        let first = self.local(reference(rt::ty::bytes));
        self.emit(I::RefNull(HeapType::Concrete(rt::ty::bytes)));
        self.emit(I::LocalSet(first));
        self.emit(I::GlobalGet(rt::global::may_drop));
        self.open(I::If(BlockType::Empty));
        self.emit(I::I32Const(0));
        self.emit(I::GlobalSet(rt::global::may_drop));
        self.emit(I::Call(settle));
        self.emit(I::LocalSet(first));
        self.close();
        first
    }

    /// After a call: what it was lent is used no more, and what was made
    /// just for it drops. The call's value on the stack stays.
    pub(super) fn after(&mut self, c: &mut Compiler, passed: &Passed) -> Gen {
        self.end_lends(c, &passed.lent)?;
        self.drop_all(c, &passed.temps, true)
    }

    /// Make a closure of `def` (whose type is `ty`) from the names in scope
    /// it uses.
    fn closure(&mut self, c: &mut Compiler, def: &FnDef, ty: &Ty) -> Gen {
        self.closure_of(c, def, ty, false)
    }

    /// [`closure`](Self::closure); a named local function (`named`) is made
    /// as its block starts, so it also captures the boxes of names the
    /// block defines later.
    fn closure_of(&mut self, c: &mut Compiler, def: &FnDef, ty: &Ty, named: bool) -> Gen {
        let (closure, func_ty) = c.fn_types(ty);
        let Ty::Fn(params, ret, _) = ty else {
            return Err("a function value of a type that is not a function".into());
        };
        // What it captures: the names it uses that are locals here.
        let mut captured = Vec::new();
        for name in resolve::free_names(def) {
            let binding = match self.lookup(&name) {
                Some(binding) => Some(binding),
                None if named => self.lookup(&format!(" box {name}")),
                None => None,
            };
            // (A function cannot capture an Iter: the checker sees to it.)
            if let Some(binding) = binding.filter(|b| !matches!(b, Binding::Iter(_))) {
                captured.push((name, binding));
            }
        }
        let mut vals = Vec::new();
        for (_, binding) in &captured {
            vals.push(match binding {
                Binding::Local(local) => self.local_type(*local),
                Binding::Range(..) => reference(rt::ty::range),
                Binding::Closure(f) => self.local_type(f.value),
                Binding::Function(_, value) => self.local_type(*value),
                Binding::Iter(_) => ValType::I32,
                Binding::Constant(_) | Binding::Late(_) | Binding::Text(_) | Binding::Split(_) => {
                    unreachable!("code compiled in place makes no function")
                }
                Binding::Captured { env, field, .. } => self.field_type(c, *env, *field),
                Binding::Boxed(_, boxed) | Binding::CapturedBox { boxed, .. } => reference(*boxed),
            });
        }
        let env = c.env_type(closure, func_ty, vals.clone());
        let func = c.m.add_func(func_ty);
        c.m.declare(func);

        // The closure's code.
        let mut param_vals = vec![reference(closure)];
        param_vals.extend(params.iter().map(|p| c.val(p)));
        let mut inner = FnGen::new(self.subst.clone(), param_vals, (**ret).clone(), false);
        c.closures += 1;
        inner.name = format!("{}.fn#{}", self.name, c.closures);
        inner.local_names.insert(0, "closure".into());
        inner.effs = self.effs.clone();
        let env_local = inner.local(reference(env));
        inner.local_names.insert(env_local, "env".into());
        inner.emit(I::LocalGet(0));
        inner.emit(I::RefCastNullable(HeapType::Concrete(env)));
        inner.emit(I::LocalSet(env_local));
        let mut bindings = Vec::new();
        for (i, (name, binding)) in captured.iter().enumerate() {
            let field = i as u32 + 2;
            bindings.push((
                name.clone(),
                match binding {
                    Binding::Local(_)
                    | Binding::Range(..)
                    | Binding::Iter(_)
                    | Binding::Closure(_)
                    | Binding::Function(..)
                    | Binding::Captured { .. } => Binding::Captured {
                        local: env_local,
                        env,
                        field,
                    },
                    Binding::Constant(_) | Binding::Late(_) | Binding::Text(_) | Binding::Split(_) => {
                        unreachable!("code compiled in place makes no function")
                    }
                    Binding::Boxed(_, boxed) | Binding::CapturedBox { boxed, .. } => Binding::CapturedBox {
                        local: env_local,
                        env,
                        field,
                        boxed: *boxed,
                    },
                },
            ));
        }
        inner.function_body(c, def, params, Some(bindings))?;
        if inner.can_suspend() && !suspends(ty) {
            return Err("internal error: a function that can suspend, typed as one that cannot".into());
        }
        inner.define(c, func)?;

        // The closure itself.
        self.emit(I::RefFunc(func));
        self.text(c, &def.shown());
        for (_, binding) in &captured {
            match *binding {
                Binding::Local(local) => self.emit(I::LocalGet(local)),
                Binding::Range(..) => self.get(binding),
                Binding::Iter(_) => self.emit(I::I32Const(0)),
                Binding::Constant(_) | Binding::Late(_) | Binding::Text(_) | Binding::Split(_) => {
                    unreachable!("code compiled in place makes no function")
                }
                Binding::Closure(ref f) => self.emit(I::LocalGet(f.value)),
                Binding::Function(_, value) => self.emit(I::LocalGet(value)),
                Binding::Boxed(local, _) => self.emit(I::LocalGet(local)),
                Binding::Captured { local, env, field }
                | Binding::CapturedBox {
                    local, env, field, ..
                } => {
                    self.emit(I::LocalGet(local));
                    self.emit(I::StructGet {
                        struct_type_index: env,
                        field_index: field,
                    });
                }
            }
        }
        self.emit(I::StructNew(env));
        Ok(())
    }

    pub(super) fn local_type(&self, local: u32) -> ValType {
        if local < self.params {
            return self.param_types[local as usize];
        }
        self.locals[(local - self.params) as usize]
    }

    fn field_type(&self, c: &mut Compiler, env: u32, field: u32) -> ValType {
        c.env_field(env, field)
    }

    // Blocks and statements.

    fn block(&mut self, c: &mut Compiler, block: &Block) -> Gen {
        self.scopes.push(Vec::new());
        self.frames.push(Vec::new());
        let result = self.block_in_scope(c, block);
        self.scopes.pop();
        result?;
        self.close_frame(c)
    }

    /// The type of a block's value: its last statement's, if that is an
    /// expression.
    fn block_ty(&self, c: &Compiler, block: &Block) -> Ty {
        match block.stmts.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => self.held(c, e),
            _ => Ty::Nil,
        }
    }

    /// Close the innermost frame: drop what it owns. The value on the
    /// stack (the block's) stays: the code dropping is in blocks of its
    /// own, which leave what is below them alone.
    fn close_frame(&mut self, c: &mut Compiler) -> Gen {
        let owned = self.frames.pop().expect("a frame");
        let at = self.frames.len();
        self.end_uses(c, at)?;
        self.walking.retain(|(frame, _)| *frame != at);
        self.reading.retain(|(frame, _)| *frame != at);
        self.lends.retain(|(frame, _)| *frame != at);
        self.drop_all(c, &owned, true)
    }

    /// End the walks, reads and lends of frame `at`, as code leaves it.
    fn end_uses(&mut self, c: &mut Compiler, at: usize) -> Gen {
        let walks: Vec<Walk> = self
            .walking
            .iter()
            .filter(|(f, _)| *f == at)
            .map(|&(_, w)| w)
            .collect();
        for walk in walks.iter().rev() {
            self.end_walk(*walk);
        }
        let lent: Vec<(u32, Ty)> = self
            .lends
            .iter()
            .filter(|(f, _)| *f == at)
            .map(|(_, l)| l.clone())
            .collect();
        let read: Vec<Reading> = self
            .reading
            .iter()
            .filter(|(f, _)| *f == at)
            .map(|(_, reading)| reading.clone())
            .collect();
        for reading in &read {
            self.give_back(c, reading)?;
        }
        self.end_lends(c, &lent)?;
        if lent.is_empty() && walks.iter().any(|walk| walk.owns) {
            self.drop_unused(c);
        }
        Ok(())
    }

    /// End `walk`, if it has not ended yet: code leaving the loop ends it,
    /// and so does a failure passing through it (which may come after,
    /// as what leaving drops fails).
    fn end_walk(&mut self, walk: Walk) {
        self.emit(I::LocalGet(walk.on));
        self.open(I::If(BlockType::Empty));
        if let Some(noted) = walk.noted {
            self.emit(I::LocalGet(noted));
            self.emit(I::Call(rt::func::walk_off));
        }
        self.walk(walk.l, walk.list, -1);
        if walk.owns {
            self.emit(I::LocalGet(walk.l));
            self.emit(I::Call(rt::func::given_up));
        }
        self.emit(I::I32Const(0));
        self.emit(I::LocalSet(walk.on));
        self.close();
    }

    /// Add `by` to the count of loops walking the list in local `l`, of
    /// struct type `list`.
    fn walk(&mut self, l: u32, list: u32, by: i32) {
        self.emit(I::LocalGet(l));
        self.emit(I::LocalGet(l));
        self.emit(I::StructGet {
            struct_type_index: list,
            field_index: helpers::WALKERS,
        });
        self.emit(I::I32Const(by));
        self.emit(I::I32Add);
        self.emit(I::StructSet {
            struct_type_index: list,
            field_index: helpers::WALKERS,
        });
    }

    /// The code of a function with an `ensures`: a `return` in it goes to
    /// its end.
    fn body(&mut self, c: &mut Compiler, block: &Block) -> Gen {
        let ret = self.ret.clone();
        let result = self.local(c.val(&ret));
        let inline = iter::Inline {
            label: self.open(I::Block(BlockType::Empty)),
            result: Some(result),
            frames: self.frames.len(),
        };
        let outer = self.inline.replace(inline);
        let generated = self.block(c, block);
        self.inline = outer;
        generated?;
        self.emit(I::LocalSet(result));
        self.close();
        self.emit(I::LocalGet(result));
        Ok(())
    }

    /// The code `block` of a method that changes its object, a `ty`, and
    /// after it the check of the object's rules.
    fn keeping(&mut self, c: &mut Compiler, block: &Block, ty: &Ty) -> Gen {
        self.body(c, block)?;
        let object = self.lookup("self").ok_or("a method without a self")?;
        self.get(&object);
        self.keep_rules(c, ty)?;
        self.emit(I::Drop);
        Ok(())
    }

    /// Whether the method `def`, as it returns, checks the invariants of its
    /// object.
    pub(super) fn keeps(c: &Compiler, def: &FnDef) -> bool {
        def.keeps.get() && !c.proofs.proved(Check::Kept(def))
    }

    /// Fail if the value on the stack, a `ty`, breaks one of its rules. It
    /// stays there.
    fn keep_rules(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        let Ty::Named(name, args) = ty else {
            return Ok(());
        };
        if c.checker.type_info(name).is_none_or(|info| info.rules.is_none()) {
            return Ok(());
        }
        let keeper = format!("{name}.{}", crate::rules::KEEPER).into();
        let func = c.instance(&keeper, args.to_vec(), Vec::new())?;
        let value = self.local(c.val(ty));
        self.emit(I::LocalTee(value));
        self.emit(I::Call(func));
        self.emit(I::Drop);
        self.emit(I::LocalGet(value));
        Ok(())
    }

    /// Fail, as `contract` is broken: with what it says, and the values it
    /// shows.
    fn broken(&mut self, c: &mut Compiler, contract: &Contract) -> Gen {
        let (before, after) = contract.failure();
        self.text(c, "");
        for (i, text) in before.iter().enumerate() {
            self.text(c, text);
            self.emit(I::Call(rt::func::concat));
            if let Some((_, value)) = contract.shown.get(i) {
                let ty = self.ty(value);
                self.expr(c, value)?;
                let show = helpers::show(c, &ty)?;
                self.emit(I::Call(show));
                self.emit(I::Call(rt::func::clip));
                self.emit(I::Call(rt::func::concat));
            }
        }
        self.text(c, after);
        self.emit(I::Call(rt::func::concat));
        self.emit(I::Call(rt::func::fail));
        Ok(())
    }

    /// Return the value on the stack: what the function owns drops first,
    /// then the fields its call replaced.
    pub(super) fn leave(&mut self, c: &mut Compiler) -> Gen {
        if self.leave_inline(c)? {
            return Ok(());
        }
        self.unwind(c, 0)?;
        self.emit(I::Return);
        Ok(())
    }

    /// The code that follows is the body of a loop: `break` goes to `done`,
    /// and `continue` to `next`.
    fn enter_loop(&mut self, done: u32, next: u32) {
        let frames = self.frames.len();
        self.loops.push(Loop {
            done,
            next,
            outside: frames,
            round: frames,
        });
    }

    /// Drop what the frames from `from` up own, the innermost first, as
    /// code leaving them does (`return`, `break`, `continue`, `?`).
    pub(super) fn unwind(&mut self, c: &mut Compiler, from: usize) -> Gen {
        let frames: Vec<(usize, Vec<(u32, Ty)>)> =
            self.frames.iter().cloned().enumerate().skip(from).rev().collect();
        for (at, owned) in frames {
            self.end_uses(c, at)?;
            self.drop_all(c, &owned, true)?;
        }
        Ok(())
    }

    /// Drop the values in the locals `owned` (`last_first`, or in order),
    /// as the interpreter's `drop_all`: one failing does not stop the
    /// rest, and the first failure is thrown once all are dropped.
    pub(super) fn drop_all(&mut self, c: &mut Compiler, owned: &[(u32, Ty)], last_first: bool) -> Gen {
        if owned.is_empty() {
            return Ok(());
        }
        let first = self.local(reference(rt::ty::bytes));
        let order: Vec<&(u32, Ty)> = match last_first {
            true => owned.iter().rev().collect(),
            false => owned.iter().collect(),
        };
        for (local, ty) in order {
            self.drop_guarded(c, *local, ty, first)?;
        }
        self.throw_first(first);
        Ok(())
    }

    /// Drop the value in `local`, of type `ty`, catching what that throws
    /// (see [`Self::guarded`]).
    fn drop_guarded(&mut self, c: &mut Compiler, local: u32, ty: &Ty, first: u32) -> Gen {
        let drop = helpers::drop(c, ty)?;
        self.guarded(c, first, |f| {
            f.emit(I::LocalGet(local));
            f.emit(I::Call(drop));
            Ok(())
        })
    }

    /// Run `code`, catching what it throws: the first message caught goes
    /// in the local `first`. What it was using then, it uses no more.
    pub(super) fn guarded(
        &mut self,
        c: &mut Compiler,
        first: u32,
        code: impl FnOnce(&mut FnGen) -> Gen,
    ) -> Gen {
        let bytes = reference(rt::ty::bytes);
        let lent = c.resources.then(|| {
            let saved = self.local(ValType::I32);
            self.emit(I::GlobalGet(rt::global::lent_len));
            self.emit(I::LocalSet(saved));
            saved
        });
        let ok = self.open(I::Block(BlockType::Empty));
        self.open(I::Block(BlockType::Result(bytes)));
        self.open(I::TryTable(
            BlockType::Empty,
            vec![wasm_encoder::Catch::One {
                tag: rt::tag::fail,
                label: 0,
            }]
            .into(),
        ));
        code(self)?;
        self.close();
        self.br(ok);
        self.close();
        // Caught: keep it if it is the first.
        let message = self.local(bytes);
        self.emit(I::LocalSet(message));
        if let Some(saved) = lent {
            self.emit(I::LocalGet(saved));
            self.emit(I::Call(rt::func::caught));
        }
        self.emit(I::LocalGet(first));
        self.emit(I::RefIsNull);
        self.open(I::If(BlockType::Empty));
        self.emit(I::LocalGet(message));
        self.emit(I::LocalSet(first));
        self.close();
        self.close();
        Ok(())
    }

    /// Throw the message in the local `first`, if there is one.
    pub(super) fn throw_first(&mut self, first: u32) {
        self.emit(I::LocalGet(first));
        self.emit(I::RefIsNull);
        self.emit(I::I32Eqz);
        self.open(I::If(BlockType::Empty));
        self.emit(I::LocalGet(first));
        self.emit(I::Call(rt::func::fail));
        self.close();
    }

    /// The value of type `ty` on the stack is not kept: drop it if it
    /// holds a resource.
    fn discard(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        if c.checker.affine(ty) {
            let drop = helpers::drop(c, ty)?;
            self.emit(I::Call(drop));
        } else {
            self.emit(I::Drop);
        }
        Ok(())
    }

    /// The value of `e`, moved out of the local that holds it if it holds
    /// a resource: the local is not read again (the checker made sure),
    /// and not dropped when its block ends. An Iter that lends its items
    /// yields what is lent to it, which stays where it is.
    pub(super) fn take(&mut self, c: &mut Compiler, e: &At<Expr>) -> Gen {
        if !self.can_suspend() {
            return self.take_raw(c, e);
        }
        let sites = self.has_sites(c, e);
        let val = c.val(&self.ty(e));
        self.resumable(c, sites, Some(val), |f, c| f.take_raw(c, e))
    }

    fn take_raw(&mut self, c: &mut Compiler, e: &At<Expr>) -> Gen {
        self.expr_raw(c, e)?;
        // It stays where it is.
        if e.is_lent() {
            return Ok(());
        }
        if let Expr::Var(name) = &e.node
            && let Some(Binding::Local(local)) = self.lookup(name)
            && !self.lent.contains(&local)
            && c.checker.affine(&self.ty(e))
        {
            let ValType::Ref(r) = self.local_type(local) else {
                return Err("a resource that is not a reference".into());
            };
            self.emit(I::RefNull(r.heap_type));
            self.emit(I::LocalSet(local));
        }
        if let Expr::Field(..) = e.node
            && c.checker.affine(&self.ty(e))
        {
            self.leave_field(c, e)?;
        }
        Ok(())
    }

    /// The field `e` of a local was moved out: leave the local a copy of
    /// its record with nothing there, so what else it holds drops when its
    /// block ends.
    fn leave_field(&mut self, c: &mut Compiler, e: &Expr) -> Gen {
        let mut path = Vec::new();
        let mut place = e;
        while let Expr::Field(base, field) = place {
            path.push((&**base, field));
            place = base;
        }
        let Expr::Var(name) = place else {
            return Err("a resource moved out of a field of no variable".into());
        };
        let Some(Binding::Local(root)) = self.lookup(name) else {
            return Err(format!("a resource moved out of {name}, which is not a local"));
        };
        if self.lent.contains(&root) {
            return Ok(());
        }
        // From the variable in, the fields before the moved one are left
        // on the stack, and those after it follow once it is replaced.
        let mut record = root;
        let mut open = Vec::new();
        for (base, field) in path.into_iter().rev() {
            let ty = self.ty(base);
            let Lowered::Record { ty: st, fields } = c.lower(&ty) else {
                return Err(format!("a {ty} has no fields"));
            };
            let index = fields
                .iter()
                .position(|(f, _)| f == field)
                .ok_or_else(|| format!("{ty} has no field {field}"))?;
            for i in 0..index {
                self.get_field(record, st, i);
            }
            open.push((record, st, index, fields.len()));
            let ValType::Ref(r) = c.val(&fields[index].1) else {
                return Err("a resource that is not a reference".into());
            };
            let inner = self.local(ValType::Ref(r));
            self.get_field(record, st, index);
            self.emit(I::LocalSet(inner));
            record = inner;
        }
        let ValType::Ref(r) = self.local_type(record) else {
            return Err("a resource that is not a reference".into());
        };
        self.emit(I::RefNull(r.heap_type));
        for (record, st, index, len) in open.into_iter().rev() {
            for i in index + 1..len {
                self.get_field(record, st, i);
            }
            self.emit(I::StructNew(st));
        }
        self.emit(I::LocalSet(root));
        Ok(())
    }

    /// Field `index` of the record (of the struct type `st`) in `local`.
    pub(super) fn get_field(&mut self, local: u32, st: u32, index: usize) {
        self.emit(I::LocalGet(local));
        self.emit(I::StructGet {
            struct_type_index: st,
            field_index: index as u32,
        });
    }

    /// Note that the local `local` (of type `ty`) owns its value, if it
    /// holds a resource: it drops when the innermost frame closes.
    fn own(&mut self, c: &Compiler, local: u32, ty: &Ty) {
        if c.checker.affine(ty)
            && !self.lent.contains(&local)
            && let Some(frame) = self.frames.last_mut()
        {
            frame.push((local, ty.clone()));
        }
    }

    /// `let name = value`, where the name only reads the list at the place
    /// `value`.
    fn let_reading(
        &mut self,
        c: &mut Compiler,
        name: &Rc<str>,
        value: &At<Expr>,
        site: usize,
        until: usize,
    ) -> Gen {
        let ty = self.ty(value);
        let val = c.val(&ty);
        let lend = helpers::lend(c, &ty)?;
        self.expr_plain(c, value)?;
        let list = self.local(val);
        self.emit(I::LocalTee(list));
        self.emit(I::Call(lend));
        self.bind_value(c, name, site, &ty);
        let Some(Binding::Local(name)) = self.lookup(name) else {
            return Err(format!("{name}, which only reads a list, is not a local"));
        };
        self.reading.push((
            self.frames.len() - 1,
            Reading {
                list,
                name,
                ty,
                until,
            },
        ));
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// Statement `at` of the block that the innermost frame is for has run: the
    /// names that it was the last to use are done with.
    fn done_reading(&mut self, c: &mut Compiler, at: usize) -> Gen {
        let frame = self.frames.len() - 1;
        let is_done = |(of, reading): &(usize, Reading)| *of == frame && reading.until == at;
        let done: Vec<_> = self.reading.extract_if(.., |one| is_done(one)).collect();
        if done.is_empty() {
            return Ok(());
        }
        self.resumable(c, false, None, |f, c| {
            done.iter().try_for_each(|(_, reading)| f.give_back(c, reading))
        })
    }

    /// The name of `reading` is done with.
    fn give_back(&mut self, c: &mut Compiler, reading: &Reading) -> Gen {
        let give_back = helpers::give_back(c, &reading.ty)?;
        self.emit(I::LocalGet(reading.list));
        self.emit(I::LocalGet(reading.name));
        self.emit(I::Call(give_back));
        Ok(())
    }

    /// The statement of `block` after which the name that its statement `at`
    /// defines is done with, if that is a `let` name that only reads a list
    /// that can change where it is, and nothing can have the list through
    /// the name after that. (What the name is lent to can: the list knows,
    /// as it runs.)
    fn read_until(&mut self, c: &mut Compiler, block: &Block, at: usize) -> Option<usize> {
        let kind = &block.stmts[at].kind;
        let StmtKind::Let(name, _, value, _) = kind else {
            return None;
        };
        // `old(x)` is read where the function ends, wherever that is.
        let reads = value.note.as_ref().is_some_and(|note| note.only_read);
        if !reads || value.share() != Share::Yes || name.contains('(') || c.boxed.contains(&key(kind)) {
            return None;
        }
        if self.can_suspend() && self.has_sites(c, value) {
            return None;
        }
        // An Iter walks the list later.
        if matches!(self.block_ty(c, block), Ty::Iter(..)) {
            return None;
        }
        let mut until = at;
        for (i, stmt) in block.stmts.iter().enumerate().skip(at + 1) {
            let uses = |into_fns| {
                let mut n = 0;
                walk_stmt(stmt, into_fns, &mut |node, _| {
                    n += u32::from(matches!(node, Node::Expr(Expr::Var(used)) if used == name));
                });
                n
            };
            let all = uses(true);
            if all == 0 {
                continue;
            }
            let is_iter =
                matches!(&stmt.kind, StmtKind::Let(_, _, value, _) if matches!(self.ty(value), Ty::Iter(..)));
            // A function in it can run later too.
            if is_iter || uses(false) != all {
                return None;
            }
            until = i;
        }
        Some(until)
    }

    /// A block's statements, leaving its value.
    fn block_in_scope(&mut self, c: &mut Compiler, block: &Block) -> Gen {
        // As a function that suspended resumes, its boxes and functions
        // are made already.
        self.resumable(c, false, None, |f, c| f.block_start(c, block))?;
        let n = block.stmts.len();
        if n == 0 {
            self.emit(I::I32Const(0));
        }
        for (i, stmt) in block.stmts.iter().enumerate() {
            let last = i + 1 == n;
            let until = self.read_until(c, block, i);
            match &stmt.kind {
                // The block's value moves out of it.
                StmtKind::Expr(e) if last => {
                    note(|| coverage::stmt(&stmt.kind).into());
                    self.take(c, e)?;
                }
                kind => {
                    let sites = self.can_suspend() && self.stmt_has_sites(c, kind);
                    // Code that leaves here gives no value, and nothing after
                    // it runs: the block's can be of any type.
                    let leaves = matches!(
                        kind,
                        StmtKind::Return(_) | StmtKind::Break | StmtKind::Continue | StmtKind::ToElse
                    );
                    let result = (last && !leaves).then_some(ValType::I32);
                    self.resumable(c, sites, result, |f, c| match kind {
                        // A resource made and not kept ends here.
                        StmtKind::Expr(e) if !stays(e) => {
                            note(|| coverage::stmt(&stmt.kind).into());
                            let ty = f.held(c, e);
                            f.expr(c, e)?;
                            f.discard(c, &ty)
                        }
                        kind => {
                            match kind {
                                StmtKind::Let(name, _, value, _) if let Some(until) = until => {
                                    note(|| coverage::stmt(kind).into());
                                    f.let_reading(c, name, value, key(kind), until)?;
                                }
                                kind => f.stmt(c, kind, stmt)?,
                            }
                            if !last && !leaves {
                                f.emit(I::Drop);
                            }
                            Ok(())
                        }
                    })?;
                    if leaves {
                        self.emit(I::Unreachable);
                    }
                }
            }
            // The block's value may be on the stack: after the last statement,
            // closing the frame does it.
            if !last {
                self.done_reading(c, i)?;
            }
        }
        Ok(())
    }

    /// As a block starts: boxes for its boxed names first, so the named
    /// functions made next can capture them; then the named functions.
    fn block_start(&mut self, c: &mut Compiler, block: &Block) -> Gen {
        let mut fns = Vec::new();
        for stmt in &block.stmts {
            match &stmt.kind {
                StmtKind::Fn(def) if c.boxed.contains(&key(&**def)) => {
                    let ty = self.concrete(def.ty.as_ref().expect("the checker has seen it"));
                    self.new_box(c, def.name.as_ref().expect("named"), &ty, None);
                    fns.push(def.clone());
                }
                StmtKind::Fn(def) => fns.push(def.clone()),
                StmtKind::Let(name, _, value, _) if c.boxed.contains(&key(&stmt.kind)) => {
                    let ty = self.ty(value);
                    self.new_box(c, name, &ty, Some(key(&stmt.kind)));
                }
                StmtKind::Unpack(pattern, value) | StmtKind::LetElse(At { node: pattern, .. }, value, _) => {
                    let ty = self.ty(value);
                    for (name, site, ty) in parts_of(c, pattern, &ty)? {
                        if c.boxed.contains(&site) {
                            self.new_box(c, name, &ty, Some(site));
                        }
                    }
                }
                _ => {}
            }
        }
        for def in &fns {
            let name = def.name.as_ref().expect("named");
            let ty = self.concrete(def.ty.as_ref().expect("the checker has seen it"));
            self.closure_of(c, def, &ty, true)?;
            match self.lookup(name) {
                Some(binding @ Binding::Boxed(..)) if c.boxed.contains(&key(&**def)) => {
                    let val = c.val(&ty);
                    let tmp = self.local(val);
                    self.emit(I::LocalSet(tmp));
                    self.set(&binding, tmp);
                }
                _ => {
                    let val = c.val(&ty);
                    let local = self.local(val);
                    self.emit(I::LocalSet(local));
                    self.bind(name, Binding::Local(local));
                }
            }
        }
        Ok(())
    }

    /// A box for `name`, holding the zero of its type until it is set.
    /// Bound under a hidden name until its `let` runs (`site`), so the
    /// name is not in scope before its definition.
    fn new_box(&mut self, c: &mut Compiler, name: &Rc<str>, ty: &Ty, site: Option<usize>) {
        let val = c.val(ty);
        let boxed = c.box_type(val);
        let local = self.local(reference(boxed));
        emit_zero(self, val);
        self.emit(I::StructNew(boxed));
        self.emit(I::LocalSet(local));
        let hidden: Rc<str> = match site {
            Some(_) => format!(" box {name}").into(),
            None => name.clone(),
        };
        self.bind(&hidden, Binding::Boxed(local, boxed));
    }

    /// A statement, leaving its value (Nil for all but expressions).
    fn stmt(&mut self, c: &mut Compiler, kind: &StmtKind, stmt: &crate::ast::Stmt) -> Gen {
        let _ = stmt;
        note(|| coverage::stmt(kind).into());
        match kind {
            StmtKind::Expr(e) | StmtKind::Test(_, e) => self.expr(c, e)?,
            StmtKind::Yield(value) if self.is_writers() => self.yield_part(c, value)?,
            StmtKind::Yield(value) => self.yield_item(c, value)?,
            StmtKind::Let(name, _, value, _) if self.splits(c, kind, value) => {
                self.split_list(c, name, value, c.split[&key(kind)])?
            }
            StmtKind::Let(name, _, value, _) if matches!(self.ty(value), Ty::Iter(..)) => {
                let call = self.iter_of(c, value)?;
                self.bind(name, Binding::Iter(call));
                self.emit(I::I32Const(0));
            }
            StmtKind::Let(name, _, value, _) => {
                self.take(c, value)?;
                let site = key(kind);
                let boxed = c.boxed.contains(&site);
                if let (true, Some(binding @ Binding::Boxed(..))) =
                    (boxed, self.lookup(&format!(" box {name}")))
                {
                    let ty = self.ty(value);
                    let val = c.val(&ty);
                    let tmp = self.local(val);
                    self.emit(I::LocalSet(tmp));
                    self.set(&binding, tmp);
                    self.bind(name, binding);
                } else {
                    let ty = self.held(c, value);
                    let outer = std::mem::replace(&mut self.naming_loan, value.is_lent());
                    self.bind_value(c, name, site, &ty);
                    self.naming_loan = outer;
                }
                self.emit(I::I32Const(0));
            }
            // As a match with one arm, whose names are the block's.
            StmtKind::Unpack(pattern, value) => {
                let ty = self.held(c, value);
                let lends = self.lends(value);
                match lends {
                    true => self.expr(c, value)?,
                    false => self.take(c, value)?,
                }
                let s = self.local(c.val(&ty));
                self.emit(I::LocalSet(s));
                let unbound = self.match_pattern(c, value, pattern, s, &ty, lends, true, None)?;
                self.drop_unbound(c, &unbound)?;
                self.emit(I::I32Const(0));
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                self.let_else(c, pattern, value, otherwise)?;
                self.emit(I::I32Const(0));
            }
            StmtKind::Fn(_) | StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) => {
                self.emit(I::I32Const(0))
            }
            StmtKind::Assign(Target::Field(object, field), op, value) => {
                let ty = self.ty(object);
                let Lowered::Record { ty: st, fields } = c.lower(&ty) else {
                    return Err(format!("a {ty} has no fields"));
                };
                let index = fields
                    .iter()
                    .position(|(f, _)| f == field)
                    .ok_or_else(|| format!("{ty} has no field {field}"))? as u32;
                let field_ty = fields[index as usize].1.clone();
                let val = c.val(&field_ty);
                // The object first, then the value, as the interpreter.
                self.expr(c, object)?;
                let o = self.local(reference(st));
                self.emit(I::LocalSet(o));
                self.take(c, value)?;
                let mut v = self.keep(val);
                if let Some(op) = op {
                    self.emit(I::LocalGet(o));
                    self.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: index,
                    });
                    self.get(&v);
                    self.assign_op(c, *op, &field_ty, value)?;
                    v = self.keep(val);
                }
                // What the field held drops once it has the new value.
                let old = c.checker.affine(&field_ty).then(|| self.local(val));
                if let Some(old) = old {
                    self.get_field(o, st, index as usize);
                    self.emit(I::LocalSet(old));
                }
                self.emit(I::LocalGet(o));
                self.get(&v);
                self.emit(I::StructSet {
                    struct_type_index: st,
                    field_index: index,
                });
                if let Some(old) = old {
                    let drop = helpers::drop(c, &field_ty)?;
                    self.emit(I::LocalGet(old));
                    self.emit(I::Call(drop));
                }
                // A method's own object is checked when it returns.
                if !is_self(object) && !c.proofs.proved(Check::Set(&raw const value.node)) {
                    self.emit(I::LocalGet(o));
                    self.keep_rules(c, &ty)?;
                    self.emit(I::Drop);
                }
                self.emit(I::I32Const(0));
            }
            StmtKind::Assign(Target::Var(name), op, value) => {
                let value_ty = self.ty(value);
                // The variable's type (a shift's value may differ).
                let ty = match value.note.as_ref().and_then(|note| note.target.as_ref()) {
                    Some(ty) => self.concrete(ty),
                    None => self.held(c, value),
                };
                let val = c.val(&ty);
                self.take(c, value)?;
                if let Some(op) = op {
                    let by = self.keep(c.val(&value_ty));
                    match self.lookup(name) {
                        Some(binding) => self.get(&binding),
                        None => self.get_global(c, name, &format!("{name} has no value yet")),
                    }
                    self.get(&by);
                    self.assign_op(c, *op, &ty, value)?;
                }
                let tmp = self.local(val);
                self.emit(I::LocalSet(tmp));
                // What the variable held drops: a local's now, a global's
                // when the program is done.
                if op.is_none() && c.checker.affine(&ty) {
                    match self.lookup(name) {
                        Some(binding) => {
                            self.get(&binding);
                            let old = self.local(val);
                            self.emit(I::LocalSet(old));
                            self.set(&binding, tmp);
                            self.emit(I::LocalGet(old));
                            let drop = helpers::drop(c, &ty)?;
                            self.emit(I::Call(drop));
                        }
                        None => {
                            self.retire_global(c, name, &ty)?;
                            self.emit(I::LocalGet(tmp));
                            self.set_global(c, name);
                        }
                    }
                    self.emit(I::I32Const(0));
                    return Ok(());
                }
                match self.lookup(name) {
                    Some(binding) => self.set(&binding, tmp),
                    None => {
                        self.emit(I::LocalGet(tmp));
                        self.set_global(c, name);
                    }
                }
                self.emit(I::I32Const(0));
            }
            StmtKind::Assign(Target::Index(list, index), op, value)
                if self.split_at(list, index).is_some() =>
            {
                let local = self.split_at(list, index).expect("held in locals");
                let Ty::List(item_ty) = self.ty(list) else {
                    return Err("a list held in locals that is not a list".into());
                };
                let value_ty = self.ty(value);
                self.take(c, value)?;
                if let Some(op) = op {
                    let v = self.keep(c.val(&value_ty));
                    self.emit(I::LocalGet(local));
                    self.get(&v);
                    self.binary_op(c, *op, &item_ty, &value_ty)?;
                }
                self.emit(I::LocalSet(local));
                self.emit(I::I32Const(0));
            }
            StmtKind::Assign(Target::Index(list, index), op, value) => {
                let list_ty = self.ty(list);
                note(|| format!("index= {}", coverage::kind(c.checker, &self.shown_ty(list))));
                let map = map_types(&list_ty);
                let (index_ty, item_ty) = match (&map, &list_ty) {
                    (Some((key, value)), _) => (key.clone(), value.clone()),
                    (None, Ty::List(item)) => (Ty::Int, (**item).clone()),
                    _ => (Ty::Int, Ty::Sized(Width::U8)),
                };
                let item_val = c.val(&item_ty);
                let checked = !c.proofs.proved(Check::SetIndex(&raw const value.node));
                let (l, i, v) =
                    self.item_to_change(c, (list, &list_ty), (index, &index_ty), Some(value), checked)?;
                let v = v.expect("it is given one");
                let v = match op {
                    Some(op) => {
                        self.item(c, &list_ty, l, i)?;
                        self.emit(I::LocalGet(v));
                        self.assign_op(c, *op, &item_ty, value)?;
                        let result = self.local(item_val);
                        self.emit(I::LocalSet(result));
                        result
                    }
                    None => v,
                };
                // As for a field.
                let old = c.checker.affine(&item_ty).then(|| self.local(item_val));
                if let Some(old) = old {
                    self.item(c, &list_ty, l, i)?;
                    self.emit(I::LocalSet(old));
                }
                if map.is_some() {
                    self.emit(I::LocalGet(l));
                    self.emit(I::LocalGet(i));
                    self.emit(I::LocalGet(v));
                    // A function like any other: it gives a Nil itself.
                    let insert = helpers::map_method(c, "Map.insert", &list_ty)?;
                    self.emit(I::Call(insert));
                } else {
                    let array = self.items_at(c, &list_ty, l, i);
                    self.emit(I::LocalGet(v));
                    self.array_set(array, &item_ty);
                    if let Some(old) = old {
                        let drop = helpers::drop(c, &item_ty)?;
                        self.emit(I::LocalGet(old));
                        self.emit(I::Call(drop));
                    }
                    self.emit(I::I32Const(0));
                }
            }
            StmtKind::Return(value) => {
                match value {
                    Some(value) => self.take(c, value)?,
                    None if self.is_writers() => self.ended_well(c)?,
                    None => self.emit(I::I32Const(0)),
                }
                self.leave(c)?;
            }
            StmtKind::Contract(contract)
                if c.proofs.proved(Check::Contract(&raw const **contract)) || self.is_right(contract) =>
            {
                self.emit(I::I32Const(0));
            }
            StmtKind::Contract(contract) => {
                self.expr(c, &contract.condition)?;
                self.emit(I::I32Eqz);
                self.open(I::If(BlockType::Empty));
                self.broken(c, contract)?;
                self.close();
                self.emit(I::I32Const(0));
            }
            StmtKind::Break => {
                let at = *self.loops.last().ok_or("break outside a loop")?;
                self.unwind(c, at.outside)?;
                self.br(at.done);
            }
            StmtKind::Continue => {
                let at = *self.loops.last().ok_or("continue outside a loop")?;
                self.unwind(c, at.round)?;
                self.br(at.next);
            }
            StmtKind::ToElse => {
                let (label, outside) = *self.elses.last().ok_or("no else to go to")?;
                self.unwind(c, outside)?;
                self.br(label);
            }
        }
        Ok(())
    }

    // Expressions.

    pub fn expr(&mut self, c: &mut Compiler, e: &At<Expr>) -> Gen {
        // `await` only marks the calls in it.
        if let Expr::Await(inner) = &e.node {
            note(|| coverage::expr(e).into());
            return self.expr(c, inner);
        }
        if !self.can_suspend() {
            return self.expr_raw(c, e);
        }
        let sites = self.has_sites(c, e);
        let val = c.val(&self.ty(e));
        self.resumable(c, sites, Some(val), |f, c| f.expr_raw(c, e))
    }

    fn expr_raw(&mut self, c: &mut Compiler, e: &At<Expr>) -> Gen {
        self.expr_plain(c, e)?;
        // A part of a value it lends before that ends.
        if e.borrows()
            && !matches!(e.node, Expr::Field(..) | Expr::Index(..))
            && c.checker.affine(&self.ty(e))
        {
            return self.borrow(c, e);
        }
        if !e.changes() && e.share() == Share::No {
            return Ok(());
        }
        let ty = self.ty(e);
        if e.changes() {
            let own = helpers::own_items(c, &ty)?;
            self.keep_calling(c, &ty, own);
        }
        let shared = match e.share() {
            Share::No => None,
            Share::IfHeld => helpers::taken_out(c, &ty)?,
            Share::Yes => helpers::second_name(c, &ty)?,
        };
        if let Some(shared) = shared {
            note(|| format!("second name {}", kind(c.checker, &ty)));
            self.emit(I::Call(shared));
        }
        Ok(())
    }

    /// Note that the resources in the value of `e`, which is on the stack,
    /// are lent once more, and leave it there.
    fn borrow(&mut self, c: &mut Compiler, e: &At<Expr>) -> Gen {
        let ty = self.ty(e);
        if c.checker.affine(&ty) {
            let lend = helpers::in_use(c, "use", &ty)?;
            self.keep_calling(c, &ty, Some(lend));
        }
        Ok(())
    }

    /// The value on the stack is the part of the value of `base` that `e`
    /// reads: if that was made, or lent, just for this, it ends now. It is in
    /// the local `held`, of the type `ty`, if so.
    fn part_of(&mut self, c: &mut Compiler, e: &At<Expr>, held: Option<(u32, Ty)>) -> Gen {
        if e.borrows() {
            self.borrow(c, e)?;
        }
        if let Some((local, ty)) = held {
            let drop = helpers::drop(c, &ty)?;
            self.emit(I::LocalGet(local));
            self.emit(I::Call(drop));
        }
        Ok(())
    }

    /// The type of the value of `base`, if code that reads a part of it has to
    /// drop it.
    fn ends_after(&self, c: &Compiler, base: &At<Expr>) -> Option<Ty> {
        (!stays(base))
            .then(|| self.held(c, base))
            .filter(|ty| c.checker.affine(ty))
    }

    /// Call `func`, if there is one, with the value of type `ty` on the
    /// stack, and leave that there.
    fn keep_calling(&mut self, c: &mut Compiler, ty: &Ty, func: Option<u32>) {
        if let Some(func) = func {
            let value = self.local(c.val(ty));
            self.emit(I::LocalTee(value));
            self.emit(I::Call(func));
            self.emit(I::LocalGet(value));
        }
    }

    fn expr_plain(&mut self, c: &mut Compiler, e: &At<Expr>) -> Gen {
        note(|| coverage::expr(e).into());
        match &e.node {
            Expr::Await(inner) => self.expr(c, inner)?,
            Expr::Start(call) => self.start_work(c, call)?,
            Expr::Nil => self.emit(I::I32Const(0)),
            Expr::Bool(b) => self.emit(I::I32Const(i32::from(*b))),
            Expr::Int(n, width) => {
                note(|| format!("integer {}", width.name()));
                self.emit(I::I64Const(ints::repr(*n)));
            }
            Expr::Float(x) => self.emit(I::F64Const((*x).into())),
            Expr::Char(ch, true) => self.emit(I::I64Const(*ch as i64)),
            Expr::Char(ch, _) => self.emit(I::I32Const(*ch as i32)),
            Expr::Str(s) => self.text(c, s),
            Expr::List(items, _) => {
                let ty = self.ty(e);
                let Lowered::List { list, array } = c.lower(&ty) else {
                    return Err("a list of a type that is not a list".into());
                };
                self.emit(I::I32Const(items.len() as i32));
                let numbers = match &ty {
                    Ty::List(item_ty) if items.len() > 1 => constant::literal_numbers(items, item_ty),
                    _ => None,
                };
                if let Some(bytes) = numbers {
                    note(|| "expr list of number literals".into());
                    self.data(c, &bytes, array, items.len());
                } else if items.is_empty() {
                    self.emit(I::I32Const(4));
                    self.emit(I::ArrayNewDefault(array));
                } else {
                    // Moved in; what is taken drops if a later item leaves.
                    let Ty::List(item_ty) = &ty else {
                        return Err("a list of a type that is not a list".into());
                    };
                    let val = c.val(item_ty);
                    let affine = c.checker.affine(item_ty);
                    let mut locals = Vec::new();
                    self.frames.push(Vec::new());
                    let mut result = Ok(());
                    for item in items {
                        result = self.take(c, item);
                        if result.is_err() {
                            break;
                        }
                        let local = self.local(val);
                        self.emit(I::LocalSet(local));
                        locals.push(local);
                        if affine {
                            self.frames
                                .last_mut()
                                .expect("pushed")
                                .push((local, (**item_ty).clone()));
                        }
                    }
                    self.frames.pop();
                    result?;
                    for local in locals {
                        self.emit(I::LocalGet(local));
                        self.stored(item_ty);
                    }
                    self.emit(I::ArrayNewFixed {
                        array_type_index: array,
                        array_size: items.len() as u32,
                    });
                }
                // No loop is walking it yet.
                self.emit(I::I32Const(0));
                self.emit(I::StructNew(list));
            }
            Expr::Var(name) => {
                let ty = self.ty(e);
                self.var(c, name, &ty)?;
            }
            Expr::Unary(op, operand) => {
                let ty = self.ty(operand);
                note(|| {
                    format!(
                        "unary {} {}",
                        unary_text(*op),
                        kind(c.checker, &self.shown_ty(operand))
                    )
                });
                self.expr(c, operand)?;
                match op {
                    UnOp::Neg => match ty {
                        Ty::Float => self.emit(I::F64Neg),
                        ty => match ty.width() {
                            Some(width) => {
                                let checked = !c.proofs.proved(Check::Math(&raw const e.node));
                                ints::negate(c, self, width, checked)?;
                            }
                            None => return Err(format!("cannot negate a {ty}")),
                        },
                    },
                    UnOp::Not => match ty {
                        Ty::Bool => self.emit(I::I32Eqz),
                        Ty::Mask16 => self.emit(I::V128Not),
                        ty => match ty.width() {
                            Some(width) => ints::not(self, width),
                            None => return Err(format!("! takes a Bool or an integer, not a {ty}")),
                        },
                    },
                }
            }
            Expr::Binary(op, left, right) => {
                let (lty, rty) = (self.shown_ty(left), self.shown_ty(right));
                self.expr(c, left)?;
                if let (Some(width), BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor) = (lty.open().width(), op)
                    && width.bits() == 32
                {
                    self.wrap();
                    self.expr(c, right)?;
                    self.wrap();
                    self.note_binary(c, *op, &lty, &rty);
                    ints::bits_32(self, *op, width);
                    return Ok(());
                }
                self.expr(c, right)?;
                // A number known here can make the check for overflow simpler.
                let known = self.known_int(c, right);
                let checked = !c.proofs.proved(Check::Math(&raw const e.node));
                self.binary_known(c, *op, &lty, &rty, (known, checked))?;
            }
            Expr::And(left, right) => {
                self.expr(c, left)?;
                self.open(I::If(BlockType::Result(ValType::I32)));
                self.expr(c, right)?;
                self.emit(I::Else);
                self.emit(I::I32Const(0));
                self.close();
            }
            Expr::Or(left, right) => {
                self.expr(c, left)?;
                self.open(I::If(BlockType::Result(ValType::I32)));
                self.emit(I::I32Const(1));
                self.emit(I::Else);
                self.expr(c, right)?;
                self.close();
            }
            Expr::Range(start, end) => {
                self.expr(c, start)?;
                self.expr(c, end)?;
                self.emit(I::StructNew(rt::ty::range));
            }
            Expr::Call(callee, args, new) => {
                coverage::args(args);
                match new {
                    // `Counter(args)`: `Counter.new(args)`.
                    Some(f) => self.call_global(c, e, f, None, &args.all())?,
                    None => self.call(c, e, callee, &args.all())?,
                }
            }
            Expr::Method(receiver, name, args, chosen) => {
                coverage::args(args);
                note(|| coverage::callee(chosen).into());
                if let Some(n) = super::case_number(c.checker, &e.node) {
                    self.emit(I::I64Const(n));
                    return Ok(());
                }
                match chosen {
                    Callee::Method(method) if self.filled(c, method, receiver, &args.all())? => {}
                    Callee::Method(method) => self.call_global(c, e, method, Some(receiver), &args.all())?,
                    Callee::Static(f) => self.call_global(c, e, f, None, &args.all())?,
                    // With the program's types known, a trait's method is
                    // the method of the receiver's type.
                    Callee::Trait(_) => {
                        let ty = self.ty(receiver);
                        let key = type_key(&ty).ok_or_else(|| format!("a {ty} has no methods"))?;
                        let method: Rc<str> = format!("{key}.{name}").into();
                        self.call_global(c, e, &method, Some(receiver), &args.all())?;
                    }
                    Callee::Cases(_) => {
                        let ty = self.ty(e);
                        self.cases(c, &ty)?;
                    }
                    Callee::CaseIndex => {
                        let ty = self.ty(receiver);
                        let Lowered::Enum { base, .. } = c.lower(&ty) else {
                            return Err(format!("{ty} is not an enum"));
                        };
                        self.expr(c, receiver)?;
                        // A case's tag is its index.
                        self.emit(I::StructGet {
                            struct_type_index: base,
                            field_index: 0,
                        });
                        self.emit(I::I64ExtendI32U);
                    }
                    Callee::Builtin => {
                        let mut all: Vec<&At<Expr>> = vec![receiver];
                        all.extend(&args.given);
                        self.builtin(c, e, name, &all)?;
                    }
                }
            }
            Expr::Index(base, index) if self.split_at(base, index).is_some() => {
                let local = self.split_at(base, index).expect("held in locals");
                self.emit(I::LocalGet(local));
            }
            Expr::Index(base, index) => {
                let ty = self.ty(base);
                note(|| format!("index {}", kind(c.checker, &self.shown_ty(base))));
                self.expr(c, base)?;
                let checked = !c.proofs.proved(Check::Index(&raw const e.node));
                if ty == Ty::Range && !checked {
                    // Within the range, so it is no larger than its end.
                    self.range_ends();
                    self.emit(I::Drop);
                    self.expr(c, index)?;
                    self.emit(I::I64Add);
                    return Ok(());
                }
                let ends = self.ends_after(c, base).map(|held| {
                    let local = self.local(c.val(&held));
                    self.emit(I::LocalTee(local));
                    (local, held)
                });
                // It ends too if the index leaves.
                self.frames.push(ends.iter().cloned().collect());
                let indexed = self.expr(c, index);
                self.frames.pop();
                indexed?;
                if map_types(&ty).is_some() {
                    let at = helpers::map_method(c, "Map.at", &ty)?;
                    self.emit(I::Call(at));
                    return Ok(());
                }
                match ty {
                    Ty::List(_) => {
                        let Lowered::List { list, .. } = c.lower(&ty) else {
                            return Err("not a list".into());
                        };
                        // Base and index are on the stack already.
                        let (l, i) = (self.scratch(reference(list), 0), self.scratch(ValType::I64, 0));
                        self.emit(I::LocalSet(i));
                        self.emit(I::LocalSet(l));
                        if checked {
                            self.check_index(list, l, i);
                        }
                        self.item(c, &ty, l, i)?;
                    }
                    Ty::Bytes => {
                        let buf = rt::ty::buf;
                        let (b, i) = (self.scratch(reference(buf), 0), self.scratch(ValType::I64, 0));
                        self.emit(I::LocalSet(i));
                        self.emit(I::LocalSet(b));
                        if checked {
                            self.check_index(buf, b, i);
                        }
                        self.item(c, &ty, b, i)?;
                    }
                    Ty::Range => self.emit(I::Call(rt::func::range_index)),
                    ty => return Err(format!("cannot index a {ty}")),
                }
                self.part_of(c, e, ends)?;
            }
            Expr::Block(block) => {
                let ty = self.ty(e);
                let val = c.val(&ty);
                self.open(I::Block(BlockType::Result(val)));
                self.block(c, block)?;
                self.close();
            }
            Expr::Body(block) => self.body(c, block)?,
            Expr::If(cond, then, otherwise) => {
                self.expr(c, cond)?;
                match otherwise {
                    Some(otherwise) => {
                        let ty = self.ty(e);
                        let val = c.val(&ty);
                        self.open(I::If(BlockType::Result(val)));
                        self.block(c, then)?;
                        self.emit(I::Else);
                        self.expr(c, otherwise)?;
                        self.close();
                    }
                    None => {
                        self.open(I::If(BlockType::Empty));
                        self.block(c, then)?;
                        let ty = self.block_ty(c, then);
                        self.discard(c, &ty)?;
                        self.close();
                        self.emit(I::I32Const(0));
                    }
                }
            }
            Expr::IfAll(all, otherwise) => self.if_all(c, e, all, otherwise)?,
            Expr::While(cond, body) => {
                let done = self.open(I::Block(BlockType::Empty));
                let top = self.open(I::Loop(BlockType::Empty));
                let endless = e.note.as_ref().is_some_and(|note| note.endless);
                self.expr(c, cond)?;
                self.emit(I::I32Eqz);
                self.br_if(done);
                self.enter_loop(done, top);
                let result = self.block(c, body);
                self.loops.pop();
                result?;
                let ty = self.block_ty(c, body);
                self.discard(c, &ty)?;
                self.br(top);
                self.close();
                self.close();
                // Of any type: nothing after a loop that never ends runs.
                self.emit(if endless { I::Unreachable } else { I::I32Const(0) });
            }
            Expr::WhileLet(pattern, value, body) => {
                let ty = self.held(c, value);
                let s = self.local(c.val(&ty));
                let done = self.open(I::Block(BlockType::Empty));
                let top = self.open(I::Loop(BlockType::Empty));
                let lends = self.subject(c, value)?;
                self.emit(I::LocalSet(s));
                let misfit = self.open(I::Block(BlockType::Empty));
                self.enter_loop(done, top);
                self.scopes.push(Vec::new());
                self.frames.push(Vec::new());
                let result = self.while_let_body(c, pattern, value, s, &ty, lends, misfit, body);
                self.scopes.pop();
                self.loops.pop();
                result?;
                self.close_frame(c)?;
                self.br(top);
                self.close();
                // What does not fit ends here, and so does the loop.
                if !lends && c.checker.affine(&ty) {
                    self.drop_all(c, &[(s, ty)], true)?;
                }
                self.close();
                self.close();
                self.emit(I::I32Const(0));
            }
            Expr::For(_, iter, _, Some(stream)) => {
                note(|| "for Stream".into());
                self.for_stream(c, e, iter, stream)?;
            }
            Expr::For(name, iter, body, _) => self.for_loop(c, e, name, iter, body)?,
            Expr::Fn(def) => {
                let ty = self.ty(e);
                self.closure(c, def, &ty)?;
            }
            Expr::Interp(pieces) => self.interpolated(c, pieces)?,
            Expr::Case(case) => {
                let ty = self.ty(e);
                self.case(c, &case.name, &ty, None)?;
            }
            Expr::Record(name, fields, base, filled) => {
                let ty = self.ty(e);
                // A case's fields come after its tag.
                let (st, order, tag) = match c.lower(&ty) {
                    Lowered::Record { ty, fields } => (ty, fields, None),
                    Lowered::Enum { cases, .. } => {
                        note(|| "expr case with fields".into());
                        let (tag, st, fields) = case_fields(&ty, cases, name.own())?;
                        (st, fields, Some(tag))
                    }
                    _ => return Err(format!("{name} is not a record")),
                };
                // The fields as written, in order (moved in), then the
                // defaults or the base. What is taken drops if a later field leaves.
                let mut values = Vec::new();
                self.frames.push(Vec::new());
                let mut result = Ok(());
                for (field, value) in fields.iter().chain(Filled::defaults(filled)) {
                    let fty = self.held(c, value);
                    let val = c.val(&fty);
                    result = self.take(c, value);
                    if result.is_err() {
                        break;
                    }
                    let local = self.local(val);
                    self.emit(I::LocalSet(local));
                    values.push((field.clone(), local));
                    if c.checker.affine(&fty) {
                        self.frames.last_mut().expect("pushed").push((local, fty));
                    }
                }
                self.frames.pop();
                result?;
                let base_local = match base {
                    Some(base) => {
                        self.expr(c, base)?;
                        let local = self.local(reference(st));
                        self.emit(I::LocalSet(local));
                        Some(local)
                    }
                    None => None,
                };
                if let Some(tag) = tag {
                    self.emit(I::I32Const(tag));
                }
                for (i, (field, _)) in order.iter().enumerate() {
                    match values.iter().find(|(f, _)| f == field) {
                        Some((_, local)) => self.emit(I::LocalGet(*local)),
                        None => {
                            let base =
                                base_local.ok_or_else(|| format!("{name} has no value for {field}"))?;
                            self.emit(I::LocalGet(base));
                            self.emit(I::StructGet {
                                struct_type_index: st,
                                field_index: i as u32,
                            });
                            // The base goes on having it.
                            if let Some(shared) = helpers::second_name(c, &order[i].1)? {
                                self.emit(I::Call(shared));
                            }
                        }
                    }
                }
                self.emit(I::StructNew(st));
                if let Maker::Record(_) = name
                    && !c.proofs.proved(Check::Made(&raw const e.node))
                {
                    self.keep_rules(c, &ty)?;
                }
            }
            // Each part moved in as it comes: what is taken drops if a
            // later part leaves.
            Expr::Tuple(parts) => {
                let ty = self.ty(e);
                let Lowered::Record { ty: st, .. } = c.lower(&ty) else {
                    return Err(format!("a {ty} is not a tuple"));
                };
                self.frames.push(Vec::new());
                let mut locals = Vec::new();
                let mut result = Ok(());
                for part in parts {
                    let part_ty = self.held(c, part);
                    result = self.take(c, part);
                    if result.is_err() {
                        break;
                    }
                    let local = self.local(c.val(&part_ty));
                    self.emit(I::LocalSet(local));
                    locals.push(local);
                    if c.checker.affine(&part_ty) {
                        self.frames.last_mut().expect("pushed").push((local, part_ty));
                    }
                }
                self.frames.pop();
                result?;
                for local in locals {
                    self.emit(I::LocalGet(local));
                }
                self.emit(I::StructNew(st));
            }
            Expr::Field(base, field) => {
                let ty = self.ty(base);
                let Lowered::Record { ty: st, fields } = c.lower(&ty) else {
                    return Err(format!("a {ty} has no fields"));
                };
                let index = fields
                    .iter()
                    .position(|(f, _)| f == field)
                    .ok_or_else(|| format!("{ty} has no field {field}"))?;
                self.expr(c, base)?;
                // A resource made just to read its field ends here.
                let ends = self
                    .ends_after(c, base)
                    .map(|held| (self.local(reference(st)), held));
                if let Some((b, _)) = &ends {
                    self.emit(I::LocalTee(*b));
                }
                self.emit(I::StructGet {
                    struct_type_index: st,
                    field_index: index as u32,
                });
                self.part_of(c, e, ends)?;
            }
            Expr::Match(subject, arms, form) => {
                let subject_ty = self.held(c, subject);
                let sval = c.val(&subject_ty);
                let ty = self.ty(e);
                let val = c.val(&ty);
                let lends = match form {
                    // It only looks at a variable too.
                    Form::Is if stays(subject) => {
                        self.expr(c, subject)?;
                        true
                    }
                    _ => self.subject(c, subject)?,
                };
                let s = self.local(sval);
                self.emit(I::LocalSet(s));
                self.frames.push(Vec::new());
                if lends {
                    self.lend(c, subject, s, &subject_ty, |name| {
                        crate::ast::names(name, |mut visit| {
                            for arm in arms {
                                let guard = arm.guard.iter();
                                guard
                                    .chain([&arm.body])
                                    .for_each(|e| walk_expr(e, true, &mut visit));
                            }
                        })
                    })?;
                }
                let done = self.open(I::Block(BlockType::Result(val)));
                let taken = self.local(ValType::I32);
                for (i, arm) in arms.iter().enumerate() {
                    let next = self.open(I::Block(BlockType::Empty));
                    self.scopes.push(Vec::new());
                    self.frames.push(Vec::new());
                    let mut unbound = Vec::new();
                    self.chosen(c, taken, i, next, |f, c| {
                        let pattern = &arm.pattern;
                        unbound =
                            f.match_pattern(c, subject, pattern, s, &subject_ty, lends, false, Some(next))?;
                        Ok(())
                    })?;
                    if let Some(guard) = &arm.guard {
                        self.guard(c, guard, s, &subject_ty, lends, next)?;
                    }
                    // Resources the pattern does not name end here; those
                    // it names are the arm's.
                    self.resumable(c, false, None, |f, c| f.drop_unbound(c, &unbound))?;
                    let body = self.take(c, &arm.body);
                    self.scopes.pop();
                    body?;
                    // Without an else, nothing takes the value.
                    if *form == Form::IfLet {
                        let ty = self.held(c, &arm.body);
                        self.discard(c, &ty)?;
                        self.emit(I::I32Const(0));
                    }
                    self.close_frame(c)?;
                    self.br(done);
                    self.close();
                }
                // The checker made sure some arm fits.
                self.emit(I::Unreachable);
                self.close();
                self.close_frame(c)?;
            }
            Expr::Try(inner) => self.try_op(c, inner)?,
        }
        Ok(())
    }

    /// An [`Expr::IfAll`], `e`, leaving its value.
    fn if_all(&mut self, c: &mut Compiler, e: &At<Expr>, all: &At<Expr>, otherwise: &At<Expr>) -> Gen {
        let val = c.val(&self.ty(e));
        let done = self.open(I::Block(BlockType::Result(val)));
        let past = self.open(I::Block(BlockType::Empty));
        // As the function resumes in the else, all this is passed over.
        let sites = self.can_suspend() && self.has_sites(c, all);
        self.resumable(c, sites, None, |f, c| {
            f.elses.push((past, f.frames.len()));
            let result = f.expr(c, all);
            f.elses.pop();
            result?;
            f.br(done);
            Ok(())
        })?;
        self.close();
        self.expr(c, otherwise)?;
        self.close();
        Ok(())
    }

    /// The value a match or a `while let` matches, and whether it only
    /// looks at it: what it names in a field, a global or a lent variable
    /// is lent to its body. Otherwise it takes the value.
    fn subject(&mut self, c: &mut Compiler, subject: &At<Expr>) -> Result<bool, String> {
        let lends = self.lends(subject);
        match lends {
            true => self.expr(c, subject)?,
            false => self.take(c, subject)?,
        }
        Ok(lends)
    }

    /// The guard of a match's arm whose pattern fits: go to `next` if it is
    /// false. It only looks at what the pattern names; until it is true,
    /// the value matched, in the local `s`, is whole and the match's.
    fn guard(&mut self, c: &mut Compiler, guard: &At<Expr>, s: u32, ty: &Ty, lends: bool, next: u32) -> Gen {
        note(|| "expr match with a guard".into());
        let sites = self.can_suspend() && self.has_sites(c, guard);
        if sites {
            note(|| "expr match with a guard that suspends".into());
        }
        let names = self.scopes.last().expect("the arm's").iter();
        let named: Vec<u32> = names
            .filter_map(|(_, binding)| match binding {
                Binding::Local(local) if !self.lent.contains(local) => Some(*local),
                _ => None,
            })
            .collect();
        self.lent.extend(&named);
        let mut whole = Vec::new();
        if !lends && c.checker.affine(ty) {
            whole.push((s, ty.clone()));
        }
        let owned = std::mem::replace(self.frames.last_mut().expect("the arm's"), whole);
        self.resumable(c, sites, Some(ValType::I32), |f, c| f.expr(c, guard))?;
        self.emit(I::I32Eqz);
        self.br_if(next);
        *self.frames.last_mut().expect("the arm's") = owned;
        named.iter().for_each(|local| _ = self.lent.remove(local));
        Ok(())
    }

    /// `let pattern = value else { ... }`: the names are the block's, and
    /// so are the resources they hold, but not in the `else`.
    fn let_else(&mut self, c: &mut Compiler, pattern: &Pattern, value: &At<Expr>, otherwise: &Block) -> Gen {
        let ty = self.held(c, value);
        let lends = self.subject(c, value)?;
        let s = self.local(c.val(&ty));
        self.emit(I::LocalSet(s));
        let fits = self.open(I::Block(BlockType::Empty));
        let misfit = self.open(I::Block(BlockType::Empty));
        self.resuming_in(misfit);
        self.scopes.push(Vec::new());
        self.frames.push(Vec::new());
        let unbound = self.match_pattern(c, value, pattern, s, &ty, lends, true, Some(misfit));
        let named = self.scopes.pop().expect("pushed");
        let owned = self.frames.pop().expect("pushed");
        self.drop_unbound(c, &unbound?)?;
        self.br(fits);
        self.close();
        if !lends && c.checker.affine(&ty) {
            self.resumable(c, false, None, |f, c| f.drop_all(c, &[(s, ty.clone())], true))?;
        }
        self.block(c, otherwise)?;
        self.emit(I::Unreachable);
        self.close();
        self.scopes.last_mut().expect("the block's").extend(named);
        self.frames.last_mut().expect("the block's").extend(owned);
        Ok(())
    }

    /// One round of a `while let`, in a scope and a frame of its own: match
    /// the value in the local `s`, going to `misfit` if it does not fit,
    /// and run `body`.
    #[allow(clippy::too_many_arguments)]
    fn while_let_body(
        &mut self,
        c: &mut Compiler,
        pattern: &Pattern,
        value: &At<Expr>,
        s: u32,
        ty: &Ty,
        lends: bool,
        misfit: u32,
        body: &Block,
    ) -> Gen {
        // Resuming in the body, its names have their values already.
        self.resumable(c, false, None, |f, c| {
            let unbound = f.match_pattern(c, value, pattern, s, ty, lends, false, Some(misfit))?;
            f.drop_unbound(c, &unbound)
        })?;
        if lends {
            self.lend(c, value, s, ty, |name| {
                crate::ast::names(name, |mut visit| walk(body, true, &mut visit))
            })?;
        }
        self.block(c, body)?;
        let ty = self.block_ty(c, body);
        self.discard(c, &ty)
    }

    /// A loop over the Stream `iter` (the loop `e`): it takes the Stream,
    /// runs the `while let` that `stream` is, and drops it.
    fn for_stream(&mut self, c: &mut Compiler, e: &At<Expr>, iter: &At<Expr>, stream: &At<Expr>) -> Gen {
        let iter = crate::ast::loop_head(iter);
        let ty = self.ty(iter);
        self.scopes.push(Vec::new());
        self.frames.push(Vec::new());
        let sites = self.has_sites(c, iter);
        let result = self
            .resumable(c, sites, None, |f, c| {
                f.take(c, iter)?;
                f.bind_value(c, &crate::ast::LOOP_STREAM.into(), key(e), &ty);
                Ok(())
            })
            .and_then(|()| self.expr(c, stream));
        self.scopes.pop();
        result?;
        self.close_frame(c)
    }

    /// Whether the code being compiled is the function's own, not another's
    /// compiled into it.
    pub(super) fn in_own_code(&self) -> bool {
        self.inline.is_none() && self.expansions.is_empty()
    }

    /// The type of what the code being compiled returns.
    pub(super) fn ret_ty(&self) -> Ty {
        self.ret.clone()
    }

    /// A string constant.
    pub(super) fn text(&mut self, c: &mut Compiler, s: &str) {
        let (number, at, text) = c.m.text(s.as_bytes());
        self.emit(I::I32Const(number as i32));
        self.emit(I::I32Const(at as i32));
        self.emit(I::I32Const(s.len() as i32));
        self.emit(I::Call(text));
    }

    /// The value of the name `name`, of type `ty`.
    fn var(&mut self, c: &mut Compiler, name: &Rc<str>, ty: &Ty) -> Gen {
        if let Some(binding) = self.lookup(name) {
            if let Binding::Text(parts) = &binding {
                return self.make_text(c, parts);
            }
            self.get(&binding);
            return Ok(());
        }
        // A constant is its value: it has one before any code can run.
        if let Some(&n) = c.consts.get(name) {
            self.emit(I::I64Const(n));
            return Ok(());
        }
        if c.globals.contains_key(name) {
            self.get_global(
                c,
                name,
                &format!("{name} has no value yet (its definition has not run)"),
            );
            return Ok(());
        }
        if c.fns.contains_key(name) {
            let args = c.type_args(name, ty);
            let global = c.fn_value(name, args, ty)?;
            self.emit(I::GlobalGet(global));
            return Ok(());
        }
        let _ = self.top;
        Err(format!("{name} is not defined"))
    }

    /// Read the top-level variable `name`, failing with `message` if it
    /// has no value yet.
    fn get_global(&mut self, c: &mut Compiler, name: &str, message: &str) {
        let (global, _) = c.globals[name].clone();
        self.emit(I::GlobalGet(c.global_set[name]));
        self.emit(I::I32Eqz);
        self.open(I::If(BlockType::Empty));
        // Unset for want of an import: so is what this sets.
        if let (Some(missing), Some(&unset)) = (c.missing, c.unset.get(name)) {
            self.emit(I::GlobalGet(unset));
            self.emit(I::GlobalSet(missing));
        }
        self.text(c, message);
        self.emit(I::Call(rt::func::fail));
        self.close();
        self.emit(I::GlobalGet(global));
    }

    /// Set the top-level variable `name` to the value on the stack.
    fn set_global(&mut self, c: &mut Compiler, name: &str) {
        let (global, _) = c.globals[name].clone();
        self.emit(I::GlobalSet(global));
        self.emit(I::I32Const(1));
        self.emit(I::GlobalSet(c.global_set[name]));
    }

    /// Make the case `name` of the enum `ty`, holding the value of `holds`.
    fn case(&mut self, c: &mut Compiler, name: &str, ty: &Ty, holds: Option<&At<Expr>>) -> Gen {
        let Lowered::Enum { base, cases } = c.lower(ty) else {
            return Err(format!("{name} is not a case of {ty}"));
        };
        let tag = cases
            .iter()
            .position(|(n, _)| **n == *name)
            .ok_or_else(|| format!("{ty} has no case {name}"))?;
        match (&cases[tag].1, holds) {
            (Some(body), Some(value)) => {
                let start = self.code.len();
                self.emit(I::I32Const(tag as i32));
                self.take(c, value)?;
                // `Some(true)`, `Ok(nil)`, `Some(None)`.
                if let [_, i] = &self.code[start..]
                    && let Some(holds) = c.constant(i)
                {
                    self.code.truncate(start);
                    let value = c.constant_case(base, body.ty, tag as i32, holds);
                    self.emit(I::GlobalGet(value));
                } else {
                    self.emit(I::StructNew(body.ty));
                }
            }
            (None, None) => {
                let value = c.constant_case(base, base, tag as i32, Constant::Nothing);
                self.emit(I::GlobalGet(value));
            }
            _ => return Err(format!("{name} holds the wrong number of values")),
        }
        Ok(())
    }

    /// A new list, of the type `ty`, of all the cases of the enum it holds,
    /// none of which holds a value.
    fn cases(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        let (Ty::List(item), Lowered::List { list, array }) = (ty, c.lower(ty)) else {
            return Err(format!("{ty} is not a list"));
        };
        let Lowered::Enum { cases, .. } = c.lower(item) else {
            return Err(format!("{item} is not an enum"));
        };
        self.emit(I::I32Const(cases.len() as i32));
        for (name, _) in cases.iter() {
            self.case(c, name, item, None)?;
            self.stored(item);
        }
        self.emit(I::ArrayNewFixed {
            array_type_index: array,
            array_size: cases.len() as u32,
        });
        // No loop is walking it yet.
        self.emit(I::I32Const(0));
        self.emit(I::StructNew(list));
        Ok(())
    }

    /// The integer that `e` always is, if the compiler knows it: as the i64
    /// it is held as (a U64's bits).
    fn known_int(&self, c: &Compiler, e: &Expr) -> Option<i64> {
        match e {
            Expr::Int(n, _) => Some(*n as i64),
            Expr::Var(name) => match self.lookup(name) {
                Some(Binding::Constant(I::I64Const(n))) => Some(n),
                Some(_) => None,
                None => c.consts.get(name).copied(),
            },
            _ => super::case_number(c.checker, e),
        }
    }

    /// Whether `contract` is one that the function whose code this is asks of
    /// its caller, and the call was right.
    fn is_right(&self, contract: &Contract) -> bool {
        let mut asked = self.right.iter().flat_map(|def| crate::prove::asked(def));
        asked.any(|of| std::ptr::eq(of, contract))
    }

    /// A call `e` of the top-level function `name` (perhaps a method or a
    /// static function), with `receiver` as self if it is a method.
    fn call_global(
        &mut self,
        c: &mut Compiler,
        e: &At<Expr>,
        name: &Rc<str>,
        receiver: Option<&At<Expr>>,
        args: &[&At<Expr>],
    ) -> Gen {
        let callee_ty = self.concrete(
            e.callee_ty()
                .ok_or_else(|| format!("a call of {name} without a type"))?,
        );
        if !c.fns.contains_key(name) {
            return Err(format!("{name} is not a function the compiler knows"));
        }
        c.expected(name)?;
        if iter::inlined(&c.fns[name]) {
            return self.inline_call(c, e, name, receiver, args);
        }
        let mut all: Vec<&At<Expr>> = receiver.into_iter().collect();
        all.extend(args);
        let mut type_args = c.type_args(name, &callee_ty);
        c.lend_args(name, &all, &mut type_args);
        let effs = c.effect_args(name, &callee_ty);
        self.check_suspends(c, e, name, &type_args, &effs)?;
        let right = c.proofs.is_right(&e.node, &c.fns[name]);
        if !all.iter().any(|arg| changes_late(arg, &all))
            && let Some(small) = self.small(c, name, right, &type_args, &effs)
        {
            return self.call_small(c, name, &small, (type_args, effs), &all);
        }
        let func = c.copy(name, type_args, effs, right)?;
        let own = owns(&c.fns[name]);
        let passed = self.args(c, &all, &own)?;
        self.emit(I::Call(func));
        self.site(c, e, &passed)?;
        self.after(c, &passed)
    }

    /// The locals of the list (or Map) `list` that is to change at `index`,
    /// of the index, and of `new`, the value for there. They are worked out
    /// in this order; then the list is found once more if that may have
    /// moved it, and gets items of its own. If `checked`, a check that the
    /// index is in it follows.
    fn item_to_change(
        &mut self,
        c: &mut Compiler,
        (list, list_ty): (&At<Expr>, &Ty),
        (index, index_ty): (&At<Expr>, &Ty),
        new: Option<&At<Expr>>,
        checked: bool,
    ) -> Result<(u32, u32, Option<u32>), String> {
        let args: Vec<&At<Expr>> = std::iter::once(index).chain(new).collect();
        let late = |(_, indexes): &(_, Vec<_>)| shares_late(indexes, &args);
        let steps = match list.steps().filter(late) {
            Some(_) => self.steps_to(c, list)?,
            None => {
                self.expr(c, list)?;
                Vec::new()
            }
        };
        let l = self.local(c.val(list_ty));
        self.emit(I::LocalSet(l));
        // A Map keeps its key.
        self.take(c, index)?;
        let i = self.local(c.val(index_ty));
        self.emit(I::LocalSet(i));
        let new = match new {
            Some(new) => {
                self.take(c, new)?;
                let v = self.local(c.val(&self.ty(new)));
                self.emit(I::LocalSet(v));
                Some(v)
            }
            None => None,
        };
        if !steps.is_empty() {
            self.again(c, &steps)?;
            self.emit(I::LocalSet(l));
        }
        if *list_ty == Ty::Bytes {
            helpers::bytes_changeable(self, l);
            if checked {
                self.check_index(rt::ty::buf, l, i);
            }
        } else if let Lowered::List { list, .. } = c.lower(list_ty) {
            helpers::changeable(c, self, list_ty, l, 2);
            if checked {
                self.check_index(list, l, i);
            }
        }
        // A Map's own code does this.
        Ok((l, i, new))
    }

    /// `take(list[index])` or `replace(list[index], new)`, of type `ty`.
    fn change_item(
        &mut self,
        c: &mut Compiler,
        ty: &Ty,
        (list, index): (&At<Expr>, &At<Expr>),
        new: Option<&At<Expr>>,
        checked: bool,
    ) -> Gen {
        let list_ty = self.ty(list);
        let (l, i, new) = self.item_to_change(c, (list, &list_ty), (index, &Ty::Int), new, checked)?;
        self.item(c, &list_ty, l, i)?;
        let array = self.items_at(c, &list_ty, l, i);
        match new {
            Some(new) => self.emit(I::LocalGet(new)),
            None => self.nothing(c, ty)?,
        }
        self.array_set(array, ty);
        Ok(())
    }

    /// Push what `take` leaves in a place of type `ty`: an empty list, or
    /// None.
    fn nothing(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        match collection(ty) {
            Some(_) => helpers::empty(c, self, ty),
            None => self.case(c, "None", ty, None),
        }
    }

    /// `take(place)` or `replace(place, new)`: put the new value (None for
    /// take) in the place, leaving what it held on the stack.
    fn change_place(&mut self, c: &mut Compiler, e: &At<Expr>, name: &str, args: &[&At<Expr>]) -> Gen {
        let ty = self.ty(e);
        if let Expr::Index(list, index) = &args[0].node {
            note(|| format!("call {name} item"));
            let checked = !c.proofs.proved(Check::Index(&raw const args[0].node));
            return self.change_item(c, &ty, (list, index), args.get(1).copied(), checked);
        }
        let val = c.val(&ty);
        // The place's object first, then the new value, as for an
        // assignment: nothing is taken until both are known.
        let field = match &args[0].node {
            Expr::Var(_) => None,
            Expr::Field(object, field) => {
                let object_ty = self.ty(object);
                let Lowered::Record { ty: st, fields } = c.lower(&object_ty) else {
                    return Err(format!("a {object_ty} has no fields"));
                };
                let index = fields
                    .iter()
                    .position(|(f, _)| f == field)
                    .ok_or_else(|| format!("{object_ty} has no field {field}"))?
                    as u32;
                self.expr(c, object)?;
                let o = self.local(reference(st));
                self.emit(I::LocalSet(o));
                Some((o, st, index))
            }
            _ => return Err(format!("{name} changes a variable, a field or an item")),
        };
        match args.get(1) {
            Some(new) => self.take(c, new)?,
            None => self.nothing(c, &ty)?,
        }
        let new = self.local(val);
        self.emit(I::LocalSet(new));
        let old = self.local(val);
        match (&args[0].node, field) {
            (_, Some((o, st, index))) => {
                note(|| format!("call {name} field"));
                self.emit(I::LocalGet(o));
                self.emit(I::StructGet {
                    struct_type_index: st,
                    field_index: index,
                });
                self.emit(I::LocalSet(old));
                self.emit(I::LocalGet(o));
                self.emit(I::LocalGet(new));
                self.emit(I::StructSet {
                    struct_type_index: st,
                    field_index: index,
                });
            }
            (Expr::Var(var), None) => {
                note(|| format!("call {name} var"));
                match self.lookup(var) {
                    Some(binding) => {
                        self.get(&binding);
                        self.emit(I::LocalSet(old));
                        self.set(&binding, new);
                    }
                    None => {
                        self.get_global(c, var, &format!("{var} has no value yet"));
                        self.emit(I::LocalSet(old));
                        self.emit(I::LocalGet(new));
                        self.set_global(c, var);
                    }
                }
            }
            _ => return Err(format!("{name} changes a variable, a field or an item")),
        }
        self.emit(I::LocalGet(old));
        Ok(())
    }

    fn call(&mut self, c: &mut Compiler, e: &At<Expr>, callee: &At<Expr>, args: &[&At<Expr>]) -> Gen {
        if let Expr::Case(case) = &callee.node {
            let ty = self.ty(e);
            return self.case(c, &case.name, &ty, args.first().copied());
        }
        if let Expr::Var(name) = &callee.node
            && let Some(Binding::Closure(f)) = self.lookup(name)
        {
            note(|| "call fn literal in place".into());
            return self.inline_closure(c, e, &f, args);
        }
        if let Expr::Var(name) = &callee.node
            && let Some(Binding::Function(f, _)) = self.lookup(name)
        {
            return self.call_global(c, e, &f, None, args);
        }
        if let Expr::Var(name) = &callee.node {
            let is_local = self.lookup(name).is_some();
            let is_global_var = c.globals.contains_key(name);
            if !is_local && !is_global_var {
                if c.fns.contains_key(name) {
                    return self.call_global(c, e, name, None, args);
                }
                if crate::builtins::is_place_form(name, args.len()) {
                    return self.change_place(c, e, name, args);
                }
                // `drop(x)`: end it now.
                if &**name == "drop"
                    && let [arg] = args
                {
                    let ty = self.held(c, arg);
                    note(|| "call drop/1".into());
                    note(|| format!("call drop/1 0 {}", kind(c.checker, &self.shown_ty(arg))));
                    self.take(c, arg)?;
                    if c.checker.affine(&ty) {
                        let drop = helpers::drop(c, &ty)?;
                        self.emit(I::Call(drop));
                    } else {
                        self.emit(I::Drop);
                    }
                    self.emit(I::I32Const(0));
                    return Ok(());
                }
                if **name == *crate::module::HOST {
                    return self.host(c, e, args);
                }
                let args: Vec<&At<Expr>> = args.to_vec();
                return self.builtin(c, e, name, &args);
            }
        }
        // A function value. A name's type is noted at the call.
        let fty = match &callee.node {
            Expr::Var(_) => self.concrete(e.callee_ty().ok_or("a call without a type")?),
            _ => self.ty(callee),
        };
        let (closure, func) = c.fn_types(&fty);
        match &callee.node {
            Expr::Var(name) => self.var(c, name, &fty)?,
            _ => self.expr(c, callee)?,
        }
        let f = self.local(reference(closure));
        self.emit(I::LocalTee(f));
        // A function value lends what it is given.
        let all: Vec<&At<Expr>> = args.to_vec();
        let passed = self.args(c, &all, &[])?;
        self.emit(I::LocalGet(f));
        self.emit(I::StructGet {
            struct_type_index: closure,
            field_index: 0,
        });
        self.emit(I::CallRef(func));
        self.site(c, e, &passed)?;
        self.after(c, &passed)
    }

    /// `__host(i, args...)`, in the preamble of a world's file (the call
    /// `e`): call import `i` (see `wit`).
    fn host(&mut self, c: &mut Compiler, e: &At<Expr>, args: &[&At<Expr>]) -> Gen {
        let [
            At {
                node: Expr::Int(i, _),
                ..
            },
            At {
                node: Expr::Int(owns, _),
                ..
            },
            args @ ..,
        ] = args
        else {
            return Err("__host takes an import's index, then which arguments it owns".into());
        };
        let glue = usize::try_from(*i)
            .ok()
            .and_then(|i| c.host_imports.get(i).copied())
            .ok_or_else(|| format!("the world has no import {i}"))?;
        let owns: Vec<bool> = (0..args.len())
            .map(|i| *owns as u64 >> i.min(63) & 1 == 1)
            .collect();
        let args: Vec<&At<Expr>> = args.to_vec();
        let passed = self.args(c, &args, &owns)?;
        self.emit(I::Call(glue));
        self.site(c, e, &passed)?;
        self.after(c, &passed)
    }

    /// `x?`: the value in a Some or Ok, or return the None or Err.
    fn try_op(&mut self, c: &mut Compiler, inner: &At<Expr>) -> Gen {
        let ty = self.ty(inner);
        let Lowered::Enum { base, cases } = c.lower(&ty) else {
            return Err("? on something that is not an Option or Result".into());
        };
        let val = c.val(&ty);
        self.take(c, inner)?;
        let v = self.local(val);
        self.emit(I::LocalSet(v));
        let (good, bad) = ty
            .good_and_bad()
            .ok_or("? on something that is not an Option or Result")?;
        self.emit(I::LocalGet(v));
        self.emit(I::StructGet {
            struct_type_index: base,
            field_index: 0,
        });
        // Of the two tags, 0 and 1, whether it has the bad one.
        if bad == 0 {
            self.emit(I::I32Eqz);
        }
        self.open(I::If(BlockType::Empty));
        let ret = self.ret.clone();
        // Top-level code: an Err fails a module's start, or a test, with
        // its message (the checker allows only a Str), once what the code
        // holds is dropped.
        if self.top && !matches!(&ret, Ty::Named(name, _) if matches!(&**name, "Option" | "Result")) {
            let Some(CaseBody { ty: st, .. }) = &cases[bad].1 else {
                return Err("? on a Result whose Err holds nothing".into());
            };
            self.emit(I::LocalGet(v));
            self.emit(I::RefCastNullable(HeapType::Concrete(*st)));
            self.emit(I::StructGet {
                struct_type_index: *st,
                field_index: 1,
            });
            let message = self.local(reference(rt::ty::bytes));
            self.emit(I::LocalSet(message));
            self.unwind(c, 0)?;
            self.emit(I::LocalGet(message));
            self.emit(I::Call(rt::func::fail));
            self.emit(I::Unreachable);
        } else {
            self.try_return(c, &cases[bad], v)?;
        }
        self.close();
        let Some(CaseBody { ty: st, .. }) = &cases[good].1 else {
            return Err("? on a type whose good case holds nothing".into());
        };
        self.emit(I::LocalGet(v));
        self.emit(I::RefCastNullable(HeapType::Concrete(*st)));
        self.emit(I::StructGet {
            struct_type_index: *st,
            field_index: 1,
        });
        Ok(())
    }

    /// `?`'s early return of `v`'s None or Err, the case `bad`.
    fn try_return(&mut self, c: &mut Compiler, bad: &super::Case, v: u32) -> Gen {
        let ret = self.ret.clone();
        let Lowered::Enum {
            base: rbase,
            cases: rcases,
        } = c.lower(&ret)
        else {
            return Err("? in a function that returns no Option or Result".into());
        };
        let (_, tag) = ret
            .good_and_bad()
            .ok_or("? in a function that returns no Option or Result")?;
        match (&bad.1, &rcases[tag].1) {
            (Some(CaseBody { ty: st, .. }), Some(CaseBody { ty: rst, .. })) => {
                self.emit(I::I32Const(tag as i32));
                self.emit(I::LocalGet(v));
                self.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                self.emit(I::StructGet {
                    struct_type_index: *st,
                    field_index: 1,
                });
                self.emit(I::StructNew(*rst));
            }
            _ => {
                let none = c.constant_case(rbase, rbase, tag as i32, Constant::Nothing);
                self.emit(I::GlobalGet(none));
            }
        }
        self.leave(c)
    }

    /// Whether a match on `subject` (or a `let` taking it apart) only
    /// looks, lending what it names: a field, a global or a lent variable.
    /// Otherwise it takes the value.
    fn lends(&self, subject: &At<Expr>) -> bool {
        match &subject.node {
            Expr::Var(name) => !matches!(
                self.lookup(name),
                Some(Binding::Local(local)) if !self.lent.contains(&local)
            ),
            _ => stays(subject),
        }
    }

    /// Match the value of `of`, in the local `s` (of type `ty`), against `pattern`,
    /// branching to `fail` if it does not fit (a `let`'s always does), and
    /// binding its names, lent if `lends`. The parts holding resources it
    /// does not name, to drop, unless it lends.
    #[allow(clippy::too_many_arguments)]
    fn match_pattern(
        &mut self,
        c: &mut Compiler,
        of: &At<Expr>,
        pattern: &Pattern,
        s: u32,
        ty: &Ty,
        lends: bool,
        unpacking: bool,
        fail: Option<u32>,
    ) -> Result<Vec<Unbound>, String> {
        let lending = std::mem::replace(&mut self.lending, lends);
        let unpacking = std::mem::replace(&mut self.unpacking, unpacking);
        let naming_loan = std::mem::replace(&mut self.naming_loan, of.is_lent());
        let outer = std::mem::take(&mut self.unbound);
        // A `let`'s pattern never fails, so never branches to `fail`.
        let result = self.pattern(c, pattern, s, ty, fail.unwrap_or(u32::MAX));
        self.lending = lending;
        self.unpacking = unpacking;
        self.naming_loan = naming_loan;
        let unbound = std::mem::replace(&mut self.unbound, outer);
        result.map(|()| unbound)
    }

    /// Check that the value in local `s` (of type `ty`) fits `pattern`,
    /// branching to `fail` if not, and bind the names it binds.
    fn pattern(&mut self, c: &mut Compiler, pattern: &Pattern, s: u32, ty: &Ty, fail: u32) -> Gen {
        note(|| coverage::pattern(pattern).into());
        if let Pattern::Int(_) = pattern {
            note(|| format!("pattern integer {}", kind(c.checker, ty)));
        }
        match pattern {
            Pattern::Any => {
                if !self.lending && c.checker.affine(ty) {
                    self.leave_out(s, ty);
                }
            }
            Pattern::Bind(name) => match &mut self.named {
                Some(named) => named.push((name.clone(), s, ty.clone())),
                None => {
                    self.emit(I::LocalGet(s));
                    self.bind_value(c, name, key(pattern), ty);
                }
            },
            Pattern::Or(either) => self.either(c, pattern, either, s, ty, fail)?,
            Pattern::Tuple(parts) => {
                let Lowered::Record { ty: st, fields } = c.lower(ty) else {
                    return Err(format!("a {ty} is not a tuple"));
                };
                for (i, (part, (_, part_ty))) in parts.iter().zip(fields).enumerate() {
                    let local = self.local(c.val(&part_ty));
                    self.emit(I::LocalGet(s));
                    self.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: i as u32,
                    });
                    self.emit(I::LocalSet(local));
                    self.pattern(c, part, local, &part_ty, fail)?;
                }
            }
            Pattern::Int(n) => match ty.width() {
                // A number the type cannot hold never matches.
                Some(width) if !width.fits(*n) => self.br(fail),
                _ => {
                    self.emit(I::LocalGet(s));
                    self.emit(I::I64Const(ints::repr(*n)));
                    self.emit(I::I64Ne);
                    self.br_if(fail);
                }
            },
            Pattern::Char(ch) if ty.width().is_some() => {
                note(|| "pattern Char for a U8".into());
                self.emit(I::LocalGet(s));
                self.emit(I::I64Const(*ch as i64));
                self.emit(I::I64Ne);
                self.br_if(fail);
            }
            Pattern::Char(ch) => {
                self.emit(I::LocalGet(s));
                self.emit(I::I32Const(*ch as i32));
                self.emit(I::I32Ne);
                self.br_if(fail);
            }
            Pattern::Range(range) => {
                // Within the range if as far from its start as it is long,
                // or less: one test, unsigned.
                let number = ty.width();
                if number.is_some() && range.chars {
                    note(|| "pattern range of characters for a U8".into());
                }
                let (min, max) = number.map_or((0, i128::from(u32::from(char::MAX))), |w| (w.min(), w.max()));
                let start = range.start.unwrap_or(min);
                let length = range.last().unwrap_or(max) - start;
                // Nothing is below an unsigned type's 0.
                if length < 0 {
                    self.br(fail);
                    return Ok(());
                }
                self.emit(I::LocalGet(s));
                if number.is_some() {
                    self.emit(I::I64Const(ints::repr(start)));
                    self.emit(I::I64Sub);
                    self.emit(I::I64Const(ints::repr(length)));
                    self.emit(I::I64GtU);
                } else {
                    self.emit(I::I32Const(start as i32));
                    self.emit(I::I32Sub);
                    self.emit(I::I32Const(length as i32));
                    self.emit(I::I32GtU);
                }
                self.br_if(fail);
            }
            Pattern::Bool(b) => {
                self.emit(I::LocalGet(s));
                self.emit(I::I32Const(i32::from(*b)));
                self.emit(I::I32Ne);
                self.br_if(fail);
            }
            Pattern::Const(name) => unreachable!("checked code has the value of {name}"),
            Pattern::Str(text) => {
                // Most texts differ in length, or in their first byte: no
                // call for those.
                self.emit(I::LocalGet(s));
                self.emit(I::ArrayLen);
                self.emit(I::I32Const(text.len() as i32));
                self.emit(I::I32Ne);
                self.br_if(fail);
                let Some(&first) = text.as_bytes().first() else {
                    return Ok(());
                };
                self.emit(I::LocalGet(s));
                self.emit(I::I32Const(0));
                self.emit(I::ArrayGetU(rt::ty::bytes));
                self.emit(I::I32Const(first.into()));
                self.emit(I::I32Ne);
                self.br_if(fail);
                self.emit(I::LocalGet(s));
                self.text(c, text);
                self.emit(I::Call(rt::func::str_eq));
                self.emit(I::I32Eqz);
                self.br_if(fail);
            }
            Pattern::Case(name, inner) => {
                let Lowered::Enum { base, cases } = c.lower(ty) else {
                    return Err(format!("{name} is not a case of {ty}"));
                };
                let tag = cases
                    .iter()
                    .position(|(n, _)| *n == name.name)
                    .ok_or_else(|| format!("{ty} has no case {name}"))?;
                self.emit(I::LocalGet(s));
                self.emit(I::StructGet {
                    struct_type_index: base,
                    field_index: 0,
                });
                self.emit(I::I32Const(tag as i32));
                self.emit(I::I32Ne);
                self.br_if(fail);
                if let (Some(inner), Some(body)) = (inner, &cases[tag].1) {
                    let (st, held) = (&body.ty, body.one()?);
                    let val = c.val(held);
                    self.emit(I::LocalGet(s));
                    self.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                    self.emit(I::StructGet {
                        struct_type_index: *st,
                        field_index: 1,
                    });
                    let h = self.local(val);
                    self.emit(I::LocalSet(h));
                    self.pattern(c, inner, h, held, fail)?;
                }
            }
            Pattern::Fields(pattern) => match c.lower(ty) {
                Lowered::Record { ty: st, fields } => {
                    self.fields_pattern(c, pattern, s, st, 0, &fields, fail)?;
                }
                Lowered::Enum { base, cases } => {
                    note(|| "pattern case with fields".into());
                    let (tag, st, fields) = case_fields(ty, cases, pattern.name.own())?;
                    self.emit(I::LocalGet(s));
                    self.emit(I::StructGet {
                        struct_type_index: base,
                        field_index: 0,
                    });
                    self.emit(I::I32Const(tag));
                    self.emit(I::I32Ne);
                    self.br_if(fail);
                    let v = self.local(reference(st));
                    self.emit(I::LocalGet(s));
                    self.emit(I::RefCastNullable(HeapType::Concrete(st)));
                    self.emit(I::LocalSet(v));
                    self.fields_pattern(c, pattern, v, st, 1, &fields, fail)?;
                }
                _ => return Err(format!("a {ty} has no fields")),
            },
        }
        Ok(())
    }

    /// Match `either`, the patterns of the [`Pattern::Or`] `pattern`, as
    /// [`Self::pattern`]: the first that fits. What it names goes in the
    /// same locals, whichever that is.
    fn either(
        &mut self,
        c: &mut Compiler,
        pattern: &Pattern,
        either: &[Pattern],
        s: u32,
        ty: &Ty,
        fail: u32,
    ) -> Gen {
        let names = pattern.names();
        let outer = self.named.replace(Vec::new());
        let left_out = self.unbound.len();
        let mut bound: Vec<Named> = Vec::new();
        // Which one fits, if they may leave out different parts.
        let which =
            (!names.is_empty() && !self.lending && c.checker.affine(ty)).then(|| self.local(ValType::I32));
        let fits = self.open(I::Block(BlockType::Empty));
        for (i, pattern) in either.iter().enumerate() {
            let next = self.open(I::Block(BlockType::Empty));
            let from = self.unbound.len();
            self.pattern(c, pattern, s, ty, next)?;
            let named = std::mem::take(self.named.as_mut().expect("set above"));
            for (n, name) in names.iter().enumerate() {
                let (_, local, ty) = named
                    .iter()
                    .find(|(other, ..)| other == *name)
                    .ok_or_else(|| format!("a pattern between | does not name {name}"))?;
                if i == 0 {
                    let kept = self.local(c.val(ty));
                    bound.push(((*name).clone(), kept, ty.clone()));
                }
                self.emit(I::LocalGet(*local));
                self.emit(I::LocalSet(bound[n].1));
            }
            if let Some(which) = which {
                self.emit(I::I32Const(i as i32));
                self.emit(I::LocalSet(which));
                for part in &mut self.unbound[from..] {
                    part.when.push((which, i as i32));
                }
            }
            self.br(fits);
            self.close();
        }
        self.br(fail);
        self.close();
        self.named = outer;
        if names.is_empty() {
            // The whole value is left out, whichever fits.
            self.unbound.truncate(left_out);
            if !self.lending && c.checker.affine(ty) {
                self.leave_out(s, ty);
            }
        }
        let mut sites = Vec::new();
        bind_sites(pattern, &mut sites);
        for ((name, local, ty), site) in bound.into_iter().zip(sites) {
            match &mut self.named {
                Some(named) => named.push((name, local, ty)),
                None => {
                    self.emit(I::LocalGet(local));
                    self.bind_value(c, &name, site, &ty);
                }
            }
        }
        Ok(())
    }

    /// The part in the local `local`, holding a resource, has no name.
    fn leave_out(&mut self, local: u32, ty: &Ty) {
        self.unbound.push(Unbound {
            local,
            ty: ty.clone(),
            when: Vec::new(),
        });
    }

    /// Drop the parts a match left out, the last first.
    fn drop_unbound(&mut self, c: &mut Compiler, unbound: &[Unbound]) -> Gen {
        if unbound.is_empty() {
            return Ok(());
        }
        let first = self.local(reference(rt::ty::bytes));
        for Unbound { local, ty, when } in unbound.iter().rev() {
            for &(which, i) in when {
                self.emit(I::LocalGet(which));
                self.emit(I::I32Const(i));
                self.emit(I::I32Eq);
                self.open(I::If(BlockType::Empty));
            }
            self.drop_guarded(c, *local, ty, first)?;
            when.iter().for_each(|_| self.close());
        }
        self.throw_first(first);
        Ok(())
    }

    /// Match the `fields` of the struct in the local `s`, of the type `st`,
    /// whose first is its field `first`, against `pattern`'s: in the
    /// type's order, as the interpreter.
    #[allow(clippy::too_many_arguments)]
    fn fields_pattern(
        &mut self,
        c: &mut Compiler,
        pattern: &FieldsPattern,
        s: u32,
        st: u32,
        first: u32,
        fields: &[(Rc<str>, Ty)],
        fail: u32,
    ) -> Gen {
        for (i, (field, ty)) in fields.iter().enumerate() {
            let inner = pattern.field(field);
            // Nothing to look at, or to drop.
            if matches!(inner, Pattern::Any) && (self.lending || !c.checker.affine(ty)) {
                continue;
            }
            let local = self.local(c.val(ty));
            self.emit(I::LocalGet(s));
            self.emit(I::StructGet {
                struct_type_index: st,
                field_index: first + i as u32,
            });
            self.emit(I::LocalSet(local));
            self.pattern(c, inner, local, ty, fail)?;
        }
        Ok(())
    }

    /// The item at the array and index on the stack, of a list of `item`s.
    /// Small integers take only their own size there (see
    /// [`super::Lowered::List`]).
    pub(super) fn array_get(&mut self, array: u32, item: &Ty) {
        let width = match item.open() {
            Ty::Sized(width) => width.bits(),
            _ => 64,
        };
        let signed = item.open().width().is_some_and(Width::signed);
        self.emit(match (width, signed) {
            (8 | 16, true) => I::ArrayGetS(array),
            (8 | 16, false) => I::ArrayGetU(array),
            _ => I::ArrayGet(array),
        });
        match (width, signed) {
            (64, _) => {}
            (_, true) => self.emit(I::I64ExtendI32S),
            (_, false) => self.emit(I::I64ExtendI32U),
        }
    }

    /// Fail unless the i64 in local `i` is an index of the list or Bytes in
    /// local `l`, of struct type `list`.
    fn check_index(&mut self, list: u32, l: u32, i: u32) {
        let len = |f: &mut FnGen| {
            f.emit(I::LocalGet(l));
            f.emit(I::StructGet {
                struct_type_index: list,
                field_index: 0,
            });
            f.emit(I::I64ExtendI32U);
        };
        // A negative index is a huge one, unsigned.
        self.emit(I::LocalGet(i));
        len(self);
        self.emit(I::I64GeU);
        self.open(I::If(BlockType::Empty));
        self.emit(I::LocalGet(i));
        len(self);
        self.emit(I::Call(rt::func::fail_index));
        self.close();
    }

    /// Push the array and index of item `i` of the list or Bytes `l` (as in
    /// [`Self::check_index`], which comes first): gives the array's type.
    fn items_at(&mut self, c: &mut Compiler, ty: &Ty, l: u32, i: u32) -> u32 {
        let (list, array) = match ty {
            Ty::Bytes => (rt::ty::buf, rt::ty::bytes),
            ty => match c.lower(ty) {
                Lowered::List { list, array } => (list, array),
                _ => unreachable!("only lists and Bytes have items"),
            },
        };
        self.emit(I::LocalGet(l));
        self.emit(I::StructGet {
            struct_type_index: list,
            field_index: 1,
        });
        self.emit(I::LocalGet(i));
        self.emit(I::I32WrapI64);
        array
    }

    /// Push item `i` of the list, Bytes or Map `l`. For a list or Bytes,
    /// [`Self::check_index`] has checked `i`.
    fn item(&mut self, c: &mut Compiler, ty: &Ty, l: u32, i: u32) -> Gen {
        if map_types(ty).is_some() {
            self.emit(I::LocalGet(l));
            self.emit(I::LocalGet(i));
            let at = helpers::map_method(c, "Map.at", ty)?;
            self.emit(I::Call(at));
            return Ok(());
        }
        let array = self.items_at(c, ty, l, i);
        let byte = Ty::Sized(Width::U8);
        self.array_get(array, if let Ty::List(item) = ty { item } else { &byte });
        Ok(())
    }

    /// Set the item at the array and index on the stack to the value after
    /// them.
    pub(super) fn array_set(&mut self, array: u32, item: &Ty) {
        self.stored(item);
        self.emit(I::ArraySet(array));
    }

    /// The `item` on the stack as a list's array takes it.
    pub(super) fn stored(&mut self, item: &Ty) {
        if let Ty::Sized(width) = item.open()
            && width.bits() < 64
        {
            self.wrap();
        }
    }

    fn for_loop(
        &mut self,
        c: &mut Compiler,
        e: &At<Expr>,
        name: &Rc<str>,
        iter: &At<Expr>,
        body: &Rc<Block>,
    ) -> Gen {
        let ty = self.ty(iter);
        if let Ty::Iter(..) = ty {
            note(|| "for Iter".into());
            return self.for_iter(c, e, name, iter, body);
        }
        note(|| format!("for {}", kind(c.checker, &self.shown_ty(iter))));
        // A list to walk (a range is walked as numbers).
        let (list_ty, item_ty) = match &ty {
            Ty::List(item) => (ty.clone(), (**item).clone()),
            Ty::Str => (Ty::list(Ty::Char), Ty::Char),
            Ty::Bytes => (Ty::Bytes, Ty::Sized(Width::U8)),
            Ty::Range => (Ty::Range, Ty::Int),
            ty => return Err(format!("cannot loop over a {ty}")),
        };
        let ends = self.ends_after(c, crate::ast::loop_head(iter));
        let mut temp = None;
        let mut walked = None;
        // i: the index (or for a range, the number); end: where it stops.
        let i = self.local(ValType::I64);
        let end = self.local(ValType::I64);
        let mut items = None;
        let mut changing = None;
        // As it resumes, the loop is under way: what it walks is known.
        let sites = self.can_suspend() && self.has_sites(c, iter);
        let waits = self.can_suspend() && self.block_has_sites(c, body);
        self.resumable(c, sites, None, |f, c| {
            f.expr(c, iter)?;
            if ty == Ty::Str {
                f.emit(I::Call(rt::func::chars));
            }
            if list_ty == Ty::Range {
                f.range_ends();
                f.emit(I::LocalSet(end));
                f.emit(I::LocalSet(i));
            } else if list_ty == Ty::Bytes {
                // The bytes as they are now, in an array of their own: the
                // loop may change the Bytes.
                let a = f.local(reference(rt::ty::bytes));
                f.emit(I::Call(rt::func::bytes_items));
                f.emit(I::LocalTee(a));
                f.emit(I::ArrayLen);
                f.emit(I::I64ExtendI32U);
                f.emit(I::LocalSet(end));
                f.emit(I::I64Const(0));
                f.emit(I::LocalSet(i));
                items = Some((a, rt::ty::bytes));
            } else {
                // The list's items, walked by index.
                let Lowered::List { list, array } = c.lower(&list_ty) else {
                    return Err("not a list".into());
                };
                let l = f.local(reference(list));
                let a = f.local(reference(array));
                let n = f.local(ValType::I32);
                f.emit(I::LocalTee(l));
                // A list of resources made just to loop over ends after the
                // loop, however it ends; its items are lent to it.
                temp = ends.map(|ty| (l, ty));
                f.emit(I::StructGet {
                    struct_type_index: list,
                    field_index: 0,
                });
                f.emit(I::LocalTee(n));
                f.emit(I::I64ExtendI32U);
                f.emit(I::LocalSet(end));
                // From the start, each time the loop runs (in a loop).
                f.emit(I::I64Const(0));
                f.emit(I::LocalSet(i));
                // The list is walked where it is: it cannot change until
                // the loop ends (a string's characters are a new list, which
                // cannot change at all). Resuming, the walk is under way already.
                f.emit(I::LocalGet(l));
                f.emit(I::StructGet {
                    struct_type_index: list,
                    field_index: 1,
                });
                f.emit(I::LocalSet(a));
                if ty != Ty::Str {
                    f.walk(l, list, 1);
                    let on = f.local(ValType::I32);
                    f.emit(I::I32Const(1));
                    f.emit(I::LocalSet(on));
                    let noted = waits.then(|| {
                        let walk = f.local(reference(rt::ty::walk));
                        f.emit(I::LocalGet(l));
                        f.emit(I::Call(rt::func::walk_on));
                        f.emit(I::LocalSet(walk));
                        walk
                    });
                    let owns = c.checker.affine(&ty);
                    walked = Some(Walk {
                        l,
                        list,
                        on,
                        noted,
                        owns,
                    });
                }
                items = Some((a, array));
                // An item that is a list may change where it is, and the
                // array with it, if something else has that too.
                if helpers::list_like(c, &item_ty).is_some() {
                    changing = Some((l, list));
                }
            }
            Ok(())
        })?;
        self.frames.push(temp.into_iter().collect());
        // A failure passing through the loop ends its walk too (the
        // export or task it ends may not end the program).
        let caught = walked.map(|walk| {
            self.walking.push((self.frames.len() - 1, walk));
            let ok = self.open(I::Block(BlockType::Empty));
            self.open(I::Block(BlockType::Result(reference(rt::ty::bytes))));
            self.open(I::TryTable(
                BlockType::Empty,
                vec![wasm_encoder::Catch::One {
                    tag: rt::tag::fail,
                    label: 0,
                }]
                .into(),
            ));
            (walk, ok)
        });
        let done = self.open(I::Block(BlockType::Empty));
        let top = self.open(I::Loop(BlockType::Empty));
        self.scopes.push(Vec::new());
        // As it resumes, the round under way has its item.
        self.resumable(c, false, None, |f, c| {
            f.emit(I::LocalGet(i));
            f.emit(I::LocalGet(end));
            f.emit(I::I64GeS);
            f.br_if(done);
            match items {
                Some((a, array)) => {
                    match changing {
                        Some((l, list)) => f.items_walked(walked, l, list, array),
                        None => f.emit(I::LocalGet(a)),
                    }
                    if **name == *crate::rules::BACKWARDS {
                        f.emit(I::LocalGet(end));
                        f.emit(I::I64Const(1));
                        f.emit(I::I64Sub);
                        f.emit(I::LocalGet(i));
                        f.emit(I::I64Sub);
                    } else {
                        f.emit(I::LocalGet(i));
                    }
                    f.emit(I::I32WrapI64);
                    f.array_get(array, &item_ty);
                }
                None => f.emit(I::LocalGet(i)),
            }
            // The loop's variable is lent its item.
            let lending = std::mem::replace(&mut f.lending, true);
            f.bind_value(c, name, key(e), &item_ty);
            f.lending = lending;
            Ok(())
        })?;
        let next = self.open(I::Block(BlockType::Empty));
        self.enter_loop(done, next);
        let result = self.block(c, body);
        self.loops.pop();
        result?;
        let ty = self.block_ty(c, body);
        self.discard(c, &ty)?;
        self.close();
        self.scopes.pop();
        self.emit(I::LocalGet(i));
        self.emit(I::I64Const(1));
        self.emit(I::I64Add);
        self.emit(I::LocalSet(i));
        self.br(top);
        self.close();
        self.close();
        if let Some((walk, ok)) = caught {
            self.close();
            self.br(ok);
            self.close();
            let message = self.local(reference(rt::ty::bytes));
            self.emit(I::LocalSet(message));
            self.end_walk(walk);
            self.emit(I::LocalGet(message));
            self.emit(I::Call(rt::func::fail));
            self.close();
        }
        self.close_frame(c)?;
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// The array of the items of the list in local `l`, which a loop walks:
    /// where they are now, unless another task changed the list since.
    fn items_walked(&mut self, walk: Option<Walk>, l: u32, list: u32, array: u32) {
        let noted = walk.and_then(|walk| walk.noted);
        if let Some(noted) = noted {
            let was = |f: &mut FnGen| {
                f.emit(I::LocalGet(noted));
                f.emit(I::StructGet {
                    struct_type_index: rt::ty::walk,
                    field_index: WALK_WAS,
                });
            };
            was(self);
            self.emit(I::RefIsNull);
            self.emit(I::I32Eqz);
            self.open(I::If(BlockType::Result(reference(array))));
            was(self);
            self.emit(I::RefCastNullable(HeapType::Concrete(array)));
            self.emit(I::Else);
        }
        self.emit(I::LocalGet(l));
        self.emit(I::StructGet {
            struct_type_index: list,
            field_index: 1,
        });
        if noted.is_some() {
            self.close();
        }
    }

    /// Run `code` with each number from 0 up to what `end` pushes in the
    /// local `i`.
    pub(super) fn each(&mut self, i: u32, end: impl FnOnce(&mut FnGen), code: impl FnOnce(&mut FnGen)) {
        self.emit(I::I32Const(0));
        self.emit(I::LocalSet(i));
        let done = self.open(I::Block(BlockType::Empty));
        let top = self.open(I::Loop(BlockType::Empty));
        self.emit(I::LocalGet(i));
        end(self);
        self.emit(I::I32GeU);
        self.br_if(done);
        code(self);
        self.emit(I::LocalGet(i));
        self.emit(I::I32Const(1));
        self.emit(I::I32Add);
        self.emit(I::LocalSet(i));
        self.br(top);
        self.close();
        self.close();
    }

    /// `op` on the two values on the stack, of types `ty` and (the right,
    /// which differs only for a shift) `right`.
    pub(super) fn binary_op(&mut self, c: &mut Compiler, op: BinOp, ty: &Ty, right: &Ty) -> Gen {
        self.binary_known(c, op, ty, right, (None, true))
    }

    fn note_binary(&self, c: &Compiler, op: BinOp, ty: &Ty, right: &Ty) {
        note(|| format!("binary {op} {} {}", kind(c.checker, ty), kind(c.checker, right)));
    }

    /// [`Self::binary_op`] for `x op= value`.
    fn assign_op(&mut self, c: &mut Compiler, op: BinOp, ty: &Ty, value: &At<Expr>) -> Gen {
        let checked = !c.proofs.proved(Check::SetMath(&raw const value.node));
        let right = self.ty(value);
        self.binary_known(c, op, ty, &right, (None, checked))
    }

    /// [`Self::binary_op`], where the right operand is `known` to be that
    /// number if it is `Some`, and which is not `checked` if it is sure not
    /// to fail.
    fn binary_known(
        &mut self,
        c: &mut Compiler,
        op: BinOp,
        ty: &Ty,
        right: &Ty,
        (known, checked): (Option<i64>, bool),
    ) -> Gen {
        use BinOp::*;
        self.note_binary(c, op, ty, right);
        let (ty, right) = (ty.open(), right.open());
        if let (Some(width), Some(by)) = (ty.width(), right.width()) {
            // Dividing by a number that is known has a shorter way.
            if !checked && (matches!(op, Add | Sub | Mul) || known.is_none() && matches!(op, Div | Rem)) {
                ints::unchecked(self, op, width);
                return Ok(());
            }
            if width == Width::S64 && by == Width::S64 && ints::inline_int(self, op, known) {
                return Ok(());
            }
            if width != Width::S64 && matches!(op, Add | Sub | Mul | Div | Rem) {
                ints::inline_sized(c, self, op, width, known);
                return Ok(());
            }
            return ints::binary(c, self, op, width, by, checked);
        }
        match op {
            Same => self.emit(I::RefEq),
            NotSame => {
                self.emit(I::RefEq);
                self.emit(I::I32Eqz);
            }
            Eq | Ne => {
                self.equal(c, ty)?;
                if op == Ne {
                    self.emit(I::I32Eqz);
                }
            }
            Add => match ty {
                Ty::Float => self.emit(I::F64Add),
                Ty::Str => self.emit(I::Call(rt::func::concat)),
                Ty::Bytes => self.emit(I::Call(rt::func::bytes_concat)),
                Ty::List(_) => {
                    let concat = helpers::list_concat(c, ty);
                    self.emit(I::Call(concat));
                }
                ty => return Err(format!("cannot use {op} on {ty}")),
            },
            Sub | Mul | Div | Rem => match ty {
                Ty::Float => self.emit(match op {
                    Sub => I::F64Sub,
                    Mul => I::F64Mul,
                    Div => I::F64Div,
                    _ => I::Call(rt::func::fmod),
                }),
                ty => return Err(format!("cannot use {op} on {ty}")),
            },
            Lt | Le | Gt | Ge => match ty {
                Ty::Float => self.emit(match op {
                    Lt => I::F64Lt,
                    Le => I::F64Le,
                    Gt => I::F64Gt,
                    _ => I::F64Ge,
                }),
                // Characters order by their code points.
                Ty::Char => self.emit(match op {
                    Lt => I::I32LtU,
                    Le => I::I32LeU,
                    Gt => I::I32GtU,
                    _ => I::I32GeU,
                }),
                Ty::Str => {
                    self.emit(I::Call(rt::func::str_cmp));
                    self.emit(I::I32Const(0));
                    self.emit(match op {
                        Lt => I::I32LtS,
                        Le => I::I32LeS,
                        Gt => I::I32GtS,
                        _ => I::I32GeS,
                    });
                }
                ty => {
                    self.compare(c, ty, Floats::Numbers)?;
                    // -1, 0 or 1; or 2, for which all four are false.
                    let (than, test) = match op {
                        Lt => (-1, I::I32Eq),
                        Le => (0, I::I32LeS),
                        Gt => (1, I::I32Eq),
                        _ => (2, I::I32LtU),
                    };
                    self.emit(I::I32Const(than));
                    self.emit(test);
                }
            },
            BitAnd | BitOr | BitXor if *ty == Ty::Mask16 => self.emit(match op {
                BitAnd => I::V128And,
                BitOr => I::V128Or,
                _ => I::V128Xor,
            }),
            // Secret ones: on others, code writes `&&`, `||` and `!=`.
            BitAnd | BitOr | BitXor if *ty == Ty::Bool => self.emit(match op {
                BitAnd => I::I32And,
                BitOr => I::I32Or,
                _ => I::I32Xor,
            }),
            BitAnd | BitOr | BitXor | Shl | Shr => return Err(format!("{op} works on integers, not {ty}")),
        }
        Ok(())
    }

    /// Mix the value of `ty` on the stack into the hash under it.
    pub(super) fn hash(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        match ty {
            Ty::Int | Ty::Sized(_) => self.emit(I::Call(rt::func::hash_mix)),
            Ty::Nil | Ty::Bool | Ty::Char | Ty::Var(_) | Ty::Param(_) => {
                self.emit(I::I64ExtendI32U);
                self.emit(I::Call(rt::func::hash_mix));
            }
            Ty::Str => self.emit(I::Call(rt::func::hash_str)),
            Ty::Bytes => self.emit(I::Call(rt::func::hash_buf)),
            ty => {
                let hash = helpers::hash(c, ty)?;
                self.emit(I::Call(hash));
            }
        }
        Ok(())
    }

    /// Compare the two values of type `ty`, which has `Ord` or is a Map's
    /// key, on the stack,
    /// as `value::compare` does: -1, 0 or 1 as the first comes before, with
    /// or after the second, or 2 if a NaN has no place.
    pub(super) fn compare(&mut self, c: &mut Compiler, ty: &Ty, floats: Floats) -> Gen {
        note(|| format!("compare {}", kind(c.checker, ty)));
        let val = c.val(ty);
        let (val, less, more) = match ty {
            Ty::Str => {
                self.emit(I::Call(rt::func::str_cmp));
                return Ok(());
            }
            Ty::Bytes => {
                self.emit(I::Call(rt::func::buf_cmp));
                return Ok(());
            }
            Ty::Sized(Width::U64) => (val, I::I64LtU, I::I64GtU),
            Ty::Int | Ty::Sized(_) => (val, I::I64LtS, I::I64GtS),
            Ty::Nil | Ty::Bool | Ty::Char | Ty::Var(_) | Ty::Param(_) => (val, I::I32LtU, I::I32GtU),
            Ty::Float if floats == Floats::Numbers => (val, I::F64Lt, I::F64Gt),
            Ty::Float => (ValType::I64, I::I64LtS, I::I64GtS),
            ty => {
                let compare = helpers::compare(c, ty, floats)?;
                self.emit(I::Call(compare));
                return Ok(());
            }
        };
        let (a, b) = (self.local(val), self.local(val));
        for side in [b, a] {
            if *ty == Ty::Float && floats == Floats::Placed {
                self.emit(I::Call(rt::func::total_key));
            }
            self.emit(I::LocalSet(side));
        }
        for test in [more, less] {
            self.emit(I::LocalGet(a));
            self.emit(I::LocalGet(b));
            self.emit(test);
        }
        self.emit(I::I32Sub);
        if *ty == Ty::Float && floats == Floats::Numbers {
            for side in [a, b] {
                self.emit(I::LocalGet(side));
                self.emit(I::LocalGet(side));
                self.emit(I::F64Ne);
            }
            self.emit(I::I32Or);
            self.emit(I::I32Const(1));
            self.emit(I::I32Shl);
            self.emit(I::I32Add);
        }
        Ok(())
    }

    pub(super) fn equal(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        match ty {
            Ty::Int | Ty::Sized(_) => self.emit(I::I64Eq),
            Ty::Float => self.emit(I::F64Eq),
            Ty::U8x16 | Ty::Mask16 => {
                self.emit(I::I8x16Eq);
                self.emit(I::I8x16AllTrue);
            }
            Ty::Bytes => self.emit(I::Call(rt::func::bytes_eq)),
            Ty::Nil | Ty::Bool | Ty::Char | Ty::Var(_) | Ty::Param(_) => self.emit(I::I32Eq),
            Ty::Str => self.emit(I::Call(rt::func::str_eq)),
            Ty::Fn(..) => self.emit(I::RefEq),
            ty => {
                let eq = helpers::equal(c, ty)?;
                self.emit(I::Call(eq));
            }
        }
        Ok(())
    }

    /// The value of type `ty` on the stack as `print` and `str` show it.
    pub fn display(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        match ty {
            Ty::Str => return Ok(()),
            Ty::Char => {
                self.emit(I::Call(rt::func::char_str));
                return Ok(());
            }
            _ => {}
        }
        let show = helpers::show(c, ty)?;
        self.emit(I::Call(show));
        Ok(())
    }

    /// Note a call of the built-in `name`, for the tests.
    fn note_builtin(&self, c: &Compiler, name: &str, args: &[&At<Expr>]) {
        note(|| format!("call {name}/{}", args.len()));
        for (i, arg) in args.iter().enumerate() {
            note(|| {
                format!(
                    "call {name}/{} {i} {}",
                    args.len(),
                    kind(c.checker, &self.shown_ty(arg))
                )
            });
        }
    }

    /// A call of the built-in `name` (the method-call form passes the
    /// receiver first): its arguments, then its compiled form.
    fn builtin(&mut self, c: &mut Compiler, e: &At<Expr>, name: &str, args: &[&At<Expr>]) -> Gen {
        let builtin = crate::builtins::find(name).ok_or_else(|| format!("{name} is not defined"))?;
        // What shows its arguments must not show a secret.
        let tys: Vec<Ty> = match name {
            "print" | "str" => args.iter().map(|a| self.shown_ty(a)).collect(),
            _ => args.iter().map(|a| self.ty(a)).collect(),
        };
        let result = self.ty(e);
        if let ("push_str", [bytes, text]) = (name, args)
            && self.push_text(c, bytes, text)?
        {
            self.note_builtin(c, name, args);
            self.emit(I::I32Const(0));
            return self.site(c, e, &Passed::default());
        }
        self.note_builtin(c, name, args);
        // A message is made only for a check that fails.
        if let ("assert", [ok, why]) = (name, args)
            && self.can_wait(c, why)
        {
            self.expr(c, ok)?;
            self.emit(I::I32Eqz);
            self.open(I::If(BlockType::Empty));
            self.expr(c, why)?;
            self.emit(I::Call(rt::func::fail_assert));
            self.close();
            self.emit(I::I32Const(0));
            return self.site(c, e, &Passed::default());
        }
        // Built-ins are lent what they are given, but for the item push and insert take.
        let owns: Vec<bool> = (0..args.len()).map(|i| crate::builtins::owns(name, i)).collect();
        let passed = self.args(c, args, &owns)?;
        (builtin.compile)(self, c, &tys, &result)?;
        self.site(c, e, &passed)?;
        self.after(c, &passed)
    }

    /// Push the values of `args` for a call, as the interpreter's
    /// `args_for`: moved into the parameters `own` marks, lent to the
    /// rest. Returns what to give up once the call returns (with
    /// [`after`](Self::after)). What is taken or made for the call so far drops if a
    /// later argument leaves (with `?`, `return` or `break`).
    pub(super) fn args(
        &mut self,
        c: &mut Compiler,
        args: &[&At<Expr>],
        own: &[bool],
    ) -> Result<Passed, String> {
        let tys: Vec<Ty> = args.iter().map(|a| self.ty(a)).collect();
        let late: Vec<bool> = args.iter().map(|arg| changes_late(arg, args)).collect();
        if !tys.iter().any(|ty| c.checker.affine(ty)) && !late.contains(&true) {
            for arg in args {
                self.expr(c, arg)?;
            }
            return Ok(Passed::default());
        }
        // The items to change where they are.
        let mut changing = Vec::new();
        self.frames.push(Vec::new());
        let mut locals = Vec::new();
        let mut temps = Vec::new();
        let mut result = Ok(());
        for (i, (arg, ty)) in args.iter().zip(&tys).enumerate() {
            let own = own.get(i).copied().unwrap_or(false);
            result = match own {
                _ if late[i] => self.steps_to(c, arg).map(|steps| changing.push((i, steps))),
                true => self.take(c, arg),
                false => self.expr(c, arg),
            };
            if result.is_err() {
                break;
            }
            let local = self.local(c.val(ty));
            self.emit(I::LocalSet(local));
            locals.push(local);
            if c.checker.affine(ty) && (own || !stays(arg)) {
                let held = (local, self.held(c, arg));
                self.frames.last_mut().expect("pushed").push(held.clone());
                if !own {
                    temps.push(held);
                }
            } else if !late[i] {
                result = self.lend(c, arg, local, ty, |name| {
                    crate::ast::names(name, |mut visit| {
                        args[i + 1..]
                            .iter()
                            .for_each(|arg| walk_expr(arg, true, &mut visit));
                    })
                });
                if result.is_err() {
                    break;
                }
            }
        }
        self.frames.pop();
        let at = self.frames.len();
        let lent = self
            .lends
            .extract_if(.., |(frame, _)| *frame == at)
            .map(|(_, lent)| lent)
            .collect();
        result?;
        for (i, steps) in changing {
            self.again(c, &steps)?;
            self.emit(I::LocalSet(locals[i]));
        }
        for local in locals {
            self.emit(I::LocalGet(local));
        }
        Ok(Passed { lent, temps })
    }

    /// Push the item `e` of a list, which is to change where it is. Gives
    /// the lists on the way ([`At::steps`]), the outermost first.
    fn steps_to(&mut self, c: &mut Compiler, e: &At<Expr>) -> Result<Vec<Step>, String> {
        let Expr::Index(base, index) = &e.node else {
            return Err("not an item".into());
        };
        note(|| coverage::expr(e).into());
        let ty = self.ty(base);
        note(|| format!("index {}", kind(c.checker, &ty)));
        let index_ty = self.ty(index);
        let val = c.val(&self.ty(e));
        let sites = self.can_suspend() && self.has_sites(c, e);
        let mut steps = Vec::new();
        let step = Step {
            list: self.local(c.val(&ty)),
            index: self.local(c.val(&index_ty)),
            ty,
        };
        self.resumable(c, sites, Some(val), |f, c| {
            match base.steps() {
                Some(_) => {
                    steps = f.steps_to(c, base)?;
                    let own = helpers::own_items(c, &step.ty)?;
                    f.keep_calling(c, &step.ty, own);
                }
                None => f.expr(c, base)?,
            }
            f.emit(I::LocalSet(step.list));
            f.expr(c, index)?;
            f.emit(I::LocalSet(step.index));
            let checked = !c.proofs.proved(Check::Index(&raw const e.node));
            f.step(c, &step, checked)
        })?;
        steps.push(step);
        Ok(steps)
    }

    /// Push the item that `steps` lead to, now that all that the change
    /// needs is worked out: that may have given a list on the way a second
    /// name, which is to keep its items as they are.
    fn again(&mut self, c: &mut Compiler, steps: &[Step]) -> Gen {
        for (n, step) in steps.iter().enumerate() {
            if n > 0 {
                self.emit(I::LocalSet(step.list));
            }
            if let Some(own) = helpers::own_items(c, &step.ty)? {
                self.emit(I::LocalGet(step.list));
                self.emit(I::Call(own));
            }
            // The list may be shorter than when it was found.
            self.step(c, step, true)?;
        }
        Ok(())
    }

    /// Push the item at `step`, whose index is `checked` or known to be right.
    fn step(&mut self, c: &mut Compiler, step: &Step, checked: bool) -> Gen {
        if let Ty::List(_) = step.ty
            && checked
        {
            let Lowered::List { list, .. } = c.lower(&step.ty) else {
                return Err("not a list".into());
            };
            self.check_index(list, step.list, step.index);
        }
        self.item(c, &step.ty, step.list, step.index)
    }
}

/// Push the zero of `val`.
pub fn emit_zero(f: &mut FnGen, val: ValType) {
    f.emit(match val {
        ValType::I32 => I::I32Const(0),
        ValType::I64 => I::I64Const(0),
        ValType::F64 => I::F64Const(0.0.into()),
        ValType::V128 => I::V128Const(0),
        ValType::Ref(r) => I::RefNull(r.heap_type),
        _ => unreachable!(),
    });
}

/// How a unary operator is written.
pub fn unary_text(op: UnOp) -> &'static str {
    match op {
        UnOp::Neg => "-",
        UnOp::Not => "!",
    }
}

/// Which of `def`'s parameters take what they are given.
pub(super) fn owns(def: &FnDef) -> Vec<bool> {
    def.params.iter().map(|p| p.own).collect()
}

/// The case `name` of the enum `ty`, one with named fields: its tag, its
/// struct and its fields.
#[allow(clippy::type_complexity)]
fn case_fields(
    ty: &Ty,
    cases: Vec<super::Case>,
    name: &str,
) -> Result<(i32, u32, Vec<(Rc<str>, Ty)>), String> {
    for (tag, (case, body)) in cases.into_iter().enumerate() {
        if *case == *name
            && let Some(CaseBody {
                ty,
                holds: Holds::Fields(fields),
            }) = body
        {
            return Ok((tag as i32, ty, fields));
        }
    }
    Err(format!("{ty} has no case {name} with named fields"))
}

/// The sites of the names `pattern` binds (see [`key`]), in the order of
/// [`Pattern::names`].
fn bind_sites(pattern: &Pattern, out: &mut Vec<usize>) {
    match pattern {
        Pattern::Bind(_) => out.push(key(pattern)),
        Pattern::Case(_, Some(inner)) => bind_sites(inner, out),
        Pattern::Tuple(parts) => parts.iter().for_each(|p| bind_sites(p, out)),
        Pattern::Fields(FieldsPattern { fields, .. }) => fields.iter().for_each(|(_, p)| bind_sites(p, out)),
        Pattern::Or(either) => bind_sites(&either[0], out),
        _ => {}
    }
}

/// A name a `let`'s pattern binds, its site, and the type of what it names.
type Part<'p> = (&'p Rc<str>, usize, Ty);

/// The names the pattern of a `let` binds, in a value of type `ty`.
fn parts_of<'p>(c: &mut Compiler, pattern: &'p Pattern, ty: &Ty) -> Result<Vec<Part<'p>>, String> {
    match pattern {
        Pattern::Bind(name) => return Ok(vec![(name, key(pattern), ty.clone())]),
        Pattern::Or(either) => return parts_of(c, &either[0], ty),
        Pattern::Tuple(_) | Pattern::Fields(_) | Pattern::Case(_, Some(_)) => {}
        Pattern::Any
        | Pattern::Case(_, None)
        | Pattern::Int(_)
        | Pattern::Char(_)
        | Pattern::Range(_)
        | Pattern::Str(_)
        | Pattern::Bool(_)
        | Pattern::Const(_) => return Ok(Vec::new()),
    }
    let fields = match (c.lower(ty), pattern) {
        (Lowered::Record { fields, .. }, _) => fields,
        (Lowered::Enum { cases, .. }, Pattern::Fields(p)) => case_fields(ty, cases, p.name.own())?.2,
        (Lowered::Enum { cases, .. }, Pattern::Case(name, Some(inner))) => {
            let held = cases
                .iter()
                .find(|(n, _)| *n == name.name)
                .and_then(|(_, body)| body.as_ref());
            let held = held
                .ok_or_else(|| format!("{ty} has no case {name} holding a value"))?
                .one()?
                .clone();
            return parts_of(c, inner, &held);
        }
        _ => return Ok(Vec::new()),
    };
    let mut parts = Vec::new();
    for (p, (_, ty)) in inner_patterns(pattern, &fields).zip(&fields) {
        parts.extend(parts_of(c, p, ty)?);
    }
    Ok(parts)
}

/// The pattern within a `let`'s `pattern` for each of `fields`, those of the
/// tuple or record it takes apart.
fn inner_patterns<'p>(
    pattern: &'p Pattern,
    fields: &[(Rc<str>, Ty)],
) -> Box<dyn Iterator<Item = &'p Pattern> + 'p> {
    match pattern {
        Pattern::Tuple(parts) => Box::new(parts.iter()),
        Pattern::Fields(pattern) => {
            let fields: Vec<Rc<str>> = fields.iter().map(|(f, _)| f.clone()).collect();
            Box::new(fields.into_iter().map(|f| pattern.field(&f)))
        }
        _ => Box::new(std::iter::empty()),
    }
}
