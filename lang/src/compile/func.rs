//! Generating one function's code: Squire's expressions and statements as
//! WebAssembly instructions.
//!
//! Every expression leaves exactly one value of its type's WebAssembly
//! type on the stack (Nil leaves an i32 0), so a block's value is its last
//! statement's, as in the interpreter. Control flow is structured: `if`,
//! loops and `match` are blocks, `break`, `continue` and `return` branch
//! out of them, and a branch leaves the code after it unreachable, which
//! WebAssembly accepts whatever it would have left on the stack.

use super::helpers;
use super::resolve::{self, key};
use super::{Compiler, Lowered, concrete, reference, rt};
use crate::ast::{BinOp, Block, Callee, Expr, FnDef, Pattern, Piece, StmtKind, Target, UnOp};
use crate::check::{built_in_case, type_key};
use crate::types::{Ty, Width};
use std::collections::BTreeMap;
use std::rc::Rc;
use wasm_encoder::{BlockType, Function, HeapType, Instruction as I, ValType};

type Gen = Result<(), String>;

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
}

/// Why a program with sized integers or byte buffers does not compile.
pub(super) const SIZED: &str =
    "sized integers (U8 to S32, U64) and Bytes are not compiled yet: the interpreter (the REPL) runs them";

/// Why a program with resources does not compile.
pub(super) const RESOURCES: &str = "resources are not compiled yet (their drop must run when their owner is done): the interpreter (the REPL) runs them";

/// The most locals a function may have: what engines accept
/// (wasmparser's limit, which Wasmtime uses).
const MAX_LOCALS: usize = 50_000;

pub struct FnGen {
    /// What each type parameter stands for in this copy of the function.
    subst: Rc<[Ty]>,
    params: u32,
    param_types: Vec<ValType>,
    locals: Vec<ValType>,
    code: Vec<I<'static>>,
    scopes: Vec<Vec<(Rc<str>, Binding)>>,
    /// The function's result type.
    ret: Ty,
    /// How many blocks are open: labels are numbered by this.
    depth: u32,
    /// The innermost loops: the labels `break` and `continue` branch to.
    loops: Vec<(u32, u32)>,
    /// Whether this is `main`, where names outside any block are globals.
    top: bool,
    /// The function's name, for the name section and its closures' names.
    pub name: String,
    /// Its parameters' and locals' names, for the name section.
    local_names: BTreeMap<u32, String>,
}

impl FnGen {
    pub fn new(subst: Rc<[Ty]>, params: Vec<ValType>, ret: Ty, top: bool) -> FnGen {
        FnGen {
            subst,
            params: params.len() as u32,
            param_types: params,
            locals: Vec::new(),
            code: Vec::new(),
            scopes: Vec::new(),
            ret,
            depth: 0,
            loops: Vec::new(),
            top,
            name: String::new(),
            local_names: BTreeMap::new(),
        }
    }

    /// Finish the function (see [`finish`](Self::finish)) as function
    /// `index` of the module, with its names.
    pub fn define(mut self, c: &mut Compiler, index: u32) -> Result<(), String> {
        c.m.name_func(index, std::mem::take(&mut self.name));
        c.m.name_locals(index, std::mem::take(&mut self.local_names));
        let body = self.finish()?;
        c.m.define_func(index, body);
        Ok(())
    }

    /// The function's code, or an error if it needs more locals than
    /// WebAssembly engines accept.
    pub fn finish(mut self) -> Result<Function, String> {
        if self.locals.len() > MAX_LOCALS {
            return Err(format!(
                "a function needs {} WebAssembly locals, more than the {MAX_LOCALS} engines accept: split it into smaller functions",
                self.locals.len()
            ));
        }
        let mut f = Function::new_with_locals_types(self.locals.drain(..));
        for i in &self.code {
            f.instruction(i);
        }
        f.instruction(&I::End);
        Ok(f)
    }

    /// How many locals the function has.
    pub fn locals(&self) -> usize {
        self.locals.len()
    }

    pub(super) fn emit(&mut self, i: I<'static>) {
        self.code.push(i);
    }

    pub(super) fn local(&mut self, val: ValType) -> u32 {
        self.locals.push(val);
        self.params + self.locals.len() as u32 - 1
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

    pub(super) fn br_if(&mut self, label: u32) {
        self.emit(I::BrIf(self.depth - label));
    }

    fn ty(&self, c: &Compiler, e: &Expr) -> Ty {
        concrete(c.rec.expr(e), &self.subst)
    }

    fn concrete(&self, ty: &Ty) -> Ty {
        concrete(ty, &self.subst)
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
        // Internal names (" box f") start with a space.
        if let Binding::Local(local) | Binding::Boxed(local, _) = binding
            && !name.starts_with(' ')
        {
            self.local_names.entry(local).or_insert_with(|| name.to_string());
        }
        self.scopes
            .last_mut()
            .expect("in a scope")
            .push((name.clone(), binding));
    }

    /// Bind `name` to the value on the stack: in a new local, or a new box
    /// if `site` needs one.
    fn bind_value(&mut self, c: &mut Compiler, name: &Rc<str>, site: usize, ty: &Ty) {
        let val = c.val(ty);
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
        }
    }

    /// Push the value of `binding`.
    fn get(&mut self, binding: &Binding) {
        match *binding {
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

    /// Store the value in local `value` to `binding`.
    fn set(&mut self, binding: &Binding, value: u32) {
        match *binding {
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
        }
    }

    // Functions.

    /// Top-level statements, as the body of `main` (or of one part of it).
    pub fn top_level(&mut self, c: &mut Compiler, stmts: &[crate::ast::Stmt]) -> Gen {
        for stmt in stmts {
            match &stmt.kind {
                StmtKind::Fn(_) | StmtKind::Type(_) => {}
                StmtKind::Let(name, _, value, _) => {
                    self.expr(c, value)?;
                    self.set_global(c, name);
                }
                kind => {
                    self.stmt(c, kind, stmt)?;
                    self.emit(I::Drop);
                }
            }
        }
        Ok(())
    }

    /// A function's body: its parameters bound (`params` are their types,
    /// numbered from `first`), and its value left as its result.
    pub fn function_body(
        &mut self,
        c: &mut Compiler,
        def: &FnDef,
        params: &[Ty],
        env: Option<Vec<(Rc<str>, Binding)>>,
    ) -> Gen {
        self.scopes.push(Vec::new());
        let first = u32::from(env.is_some());
        if let Some(captures) = env {
            for (name, binding) in captures {
                self.bind(&name, binding);
            }
        }
        for (i, (param, ty)) in def.params.iter().zip(params).enumerate() {
            let index = first + i as u32;
            if c.boxed.contains(&key(param)) {
                self.emit(I::LocalGet(index));
                self.bind_value(c, &param.name, key(param), ty);
            } else {
                self.bind(&param.name, Binding::Local(index));
            }
        }
        self.block_in_scope(c, &def.body)?;
        self.scopes.pop();
        Ok(())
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
        let Ty::Fn(params, ret) = ty else {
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
            if let Some(binding) = binding {
                captured.push((name, binding));
            }
        }
        let mut vals = Vec::new();
        for (_, binding) in &captured {
            vals.push(match binding {
                Binding::Local(local) => self.local_type(*local),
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
        let env_local = inner.local(reference(env));
        inner.local_names.insert(env_local, "env".into());
        inner.emit(I::LocalGet(0));
        inner.emit(I::RefCastNullable(HeapType::Concrete(env)));
        inner.emit(I::LocalSet(env_local));
        let mut bindings = Vec::new();
        for (i, (name, binding)) in captured.iter().enumerate() {
            let field = i as u32 + 1;
            bindings.push((
                name.clone(),
                match binding {
                    Binding::Local(_) | Binding::Captured { .. } => Binding::Captured {
                        local: env_local,
                        env,
                        field,
                    },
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
        inner.define(c, func)?;

        // The closure itself.
        self.emit(I::RefFunc(func));
        for (_, binding) in &captured {
            match *binding {
                Binding::Local(local) => self.emit(I::LocalGet(local)),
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

    fn local_type(&self, local: u32) -> ValType {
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
        let result = self.block_in_scope(c, block);
        self.scopes.pop();
        result
    }

    /// A block's statements, leaving its value.
    fn block_in_scope(&mut self, c: &mut Compiler, block: &Block) -> Gen {
        // Boxes for the block's boxed names first, so the named functions
        // made next can capture them; then the named functions.
        let mut fns = Vec::new();
        for stmt in &block.stmts {
            match &stmt.kind {
                StmtKind::Fn(def) if c.boxed.contains(&key(&**def)) => {
                    let ty = self.concrete(&c.rec.fns[&(&**def as *const FnDef)]);
                    self.new_box(c, def.name.as_ref().expect("named"), &ty, None);
                    fns.push(def.clone());
                }
                StmtKind::Fn(def) => fns.push(def.clone()),
                StmtKind::Let(name, _, value, _) if c.boxed.contains(&key(&stmt.kind)) => {
                    let ty = self.ty(c, value);
                    self.new_box(c, name, &ty, Some(key(&stmt.kind)));
                }
                _ => {}
            }
        }
        for def in &fns {
            let name = def.name.as_ref().expect("named");
            let ty = self.concrete(&c.rec.fns[&(&**def as *const FnDef)]);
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
        let n = block.stmts.len();
        if n == 0 {
            self.emit(I::I32Const(0));
        }
        for (i, stmt) in block.stmts.iter().enumerate() {
            self.stmt(c, &stmt.kind, stmt)?;
            if i + 1 < n {
                self.emit(I::Drop);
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
        match kind {
            StmtKind::Expr(e) => self.expr(c, e)?,
            StmtKind::Let(name, _, value, _) => {
                self.expr(c, value)?;
                let site = key(kind);
                let boxed = c.boxed.contains(&site);
                if let (true, Some(binding @ Binding::Boxed(..))) =
                    (boxed, self.lookup(&format!(" box {name}")))
                {
                    let ty = self.ty(c, value);
                    let val = c.val(&ty);
                    let tmp = self.local(val);
                    self.emit(I::LocalSet(tmp));
                    self.set(&binding, tmp);
                    self.bind(name, binding);
                } else {
                    let ty = self.ty(c, value);
                    self.bind_value(c, name, site, &ty);
                }
                self.emit(I::I32Const(0));
            }
            StmtKind::Fn(_) | StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) => {
                self.emit(I::I32Const(0))
            }
            StmtKind::Assign(Target::Field(object, field), op, value) => {
                let ty = self.ty(c, object);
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
                self.expr(c, value)?;
                let v = self.local(val);
                self.emit(I::LocalSet(v));
                if let Some(op) = op {
                    self.emit(I::LocalGet(o));
                    self.emit(I::StructGet {
                        struct_type_index: st,
                        field_index: index,
                    });
                    self.emit(I::LocalGet(v));
                    self.binary_op(c, *op, &field_ty)?;
                    self.emit(I::LocalSet(v));
                }
                self.emit(I::LocalGet(o));
                self.emit(I::LocalGet(v));
                self.emit(I::StructSet {
                    struct_type_index: st,
                    field_index: index,
                });
                self.emit(I::I32Const(0));
            }
            StmtKind::Assign(Target::Var(name), op, value) => {
                let ty = self.ty(c, value);
                let val = c.val(&ty);
                self.expr(c, value)?;
                let tmp = self.local(val);
                self.emit(I::LocalSet(tmp));
                if let Some(op) = op {
                    match self.lookup(name) {
                        Some(binding) => self.get(&binding),
                        None => self.get_global(c, name, &format!("{name} has no value yet")),
                    }
                    self.emit(I::LocalGet(tmp));
                    self.binary_op(c, *op, &ty)?;
                    self.emit(I::LocalSet(tmp));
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
            StmtKind::Assign(Target::Index(list, index), op, value) => {
                let list_ty = self.ty(c, list);
                let item_ty = self.ty(c, value);
                let list_val = c.val(&list_ty);
                let item_val = c.val(&item_ty);
                self.expr(c, list)?;
                let l = self.local(list_val);
                self.emit(I::LocalSet(l));
                self.expr(c, index)?;
                let i = self.local(ValType::I64);
                self.emit(I::LocalSet(i));
                self.expr(c, value)?;
                let v = self.local(item_val);
                self.emit(I::LocalSet(v));
                if let Some(op) = op {
                    let get = helpers::list_get(c, &list_ty);
                    self.emit(I::LocalGet(l));
                    self.emit(I::LocalGet(i));
                    self.emit(I::Call(get));
                    self.emit(I::LocalGet(v));
                    self.binary_op(c, *op, &item_ty)?;
                    self.emit(I::LocalSet(v));
                }
                let set = helpers::list_set(c, &list_ty);
                self.emit(I::LocalGet(l));
                self.emit(I::LocalGet(i));
                self.emit(I::LocalGet(v));
                self.emit(I::Call(set));
                self.emit(I::I32Const(0));
            }
            StmtKind::Return(value) => {
                match value {
                    Some(value) => self.expr(c, value)?,
                    None => self.emit(I::I32Const(0)),
                }
                self.emit(I::Return);
            }
            StmtKind::Break => {
                let (label, _) = *self.loops.last().ok_or("break outside a loop")?;
                self.br(label);
            }
            StmtKind::Continue => {
                let (_, label) = *self.loops.last().ok_or("continue outside a loop")?;
                self.br(label);
            }
        }
        Ok(())
    }

    // Expressions.

    pub fn expr(&mut self, c: &mut Compiler, e: &Expr) -> Gen {
        match e {
            Expr::Nil => self.emit(I::I32Const(0)),
            Expr::Bool(b) => self.emit(I::I32Const(i32::from(*b))),
            Expr::Int(n, width) => {
                if width.get() != Width::S64 {
                    return Err(SIZED.into());
                }
                self.emit(I::I64Const(*n as i64));
            }
            Expr::Float(x) => self.emit(I::F64Const((*x).into())),
            Expr::Str(s) => self.text(c, s),
            Expr::List(items) => {
                let ty = self.ty(c, e);
                let Lowered::List { list, array } = c.lower(&ty) else {
                    return Err("a list of a type that is not a list".into());
                };
                self.emit(I::I32Const(items.len() as i32));
                if items.is_empty() {
                    self.emit(I::I32Const(4));
                    self.emit(I::ArrayNewDefault(array));
                } else {
                    for item in items {
                        self.expr(c, item)?;
                    }
                    self.emit(I::ArrayNewFixed {
                        array_type_index: array,
                        array_size: items.len() as u32,
                    });
                }
                self.emit(I::StructNew(list));
            }
            Expr::Var(name) => {
                let ty = self.ty(c, e);
                self.var(c, name, &ty)?;
            }
            Expr::Unary(op, operand) => {
                let ty = self.ty(c, operand);
                self.expr(c, operand)?;
                match (op, ty) {
                    (UnOp::Neg, Ty::Int) => self.emit(I::Call(rt::func::neg)),
                    (UnOp::Neg, Ty::Float) => self.emit(I::F64Neg),
                    (UnOp::Not, _) => self.emit(I::I32Eqz),
                    (_, ty) => return Err(format!("cannot negate a {ty}")),
                }
            }
            Expr::Binary(op, left, right) => {
                let ty = self.ty(c, left);
                self.expr(c, left)?;
                self.expr(c, right)?;
                self.binary_op(c, *op, &ty)?;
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
            Expr::Call(callee, args, new) => match &*new.borrow() {
                // `Counter(args)`: `Counter.new(args)`.
                Some(f) => self.call_global(c, e, f, None, args)?,
                None => self.call(c, e, callee, args)?,
            },
            Expr::Method(receiver, name, args, chosen) => {
                let chosen = chosen.borrow().clone();
                match chosen {
                    Callee::Method(method) => self.call_global(c, e, &method, Some(receiver), args)?,
                    Callee::Static(f) => self.call_global(c, e, &f, None, args)?,
                    // With the program's types known, a trait's method is
                    // the method of the receiver's type.
                    Callee::Trait(_) => {
                        let ty = self.ty(c, receiver);
                        let key = type_key(&ty).ok_or_else(|| format!("a {ty} has no methods"))?;
                        let method: Rc<str> = format!("{key}.{name}").into();
                        self.call_global(c, e, &method, Some(receiver), args)?;
                    }
                    Callee::Builtin => {
                        let mut all: Vec<&Expr> = vec![receiver];
                        all.extend(args.iter());
                        self.builtin(c, e, name, &all)?;
                    }
                }
            }
            Expr::Index(base, index) => {
                let ty = self.ty(c, base);
                self.expr(c, base)?;
                self.expr(c, index)?;
                match ty {
                    Ty::List(_) => {
                        let get = helpers::list_get(c, &ty);
                        self.emit(I::Call(get));
                    }
                    Ty::Str => self.emit(I::Call(rt::func::char_at)),
                    Ty::Range => self.emit(I::Call(rt::func::range_index)),
                    ty => return Err(format!("cannot index a {ty}")),
                }
            }
            Expr::Block(block) => {
                let ty = self.ty(c, e);
                let val = c.val(&ty);
                self.open(I::Block(BlockType::Result(val)));
                self.block(c, block)?;
                self.close();
            }
            Expr::If(cond, then, otherwise) => {
                self.expr(c, cond)?;
                match otherwise {
                    Some(otherwise) => {
                        let ty = self.ty(c, e);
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
                        self.emit(I::Drop);
                        self.close();
                        self.emit(I::I32Const(0));
                    }
                }
            }
            Expr::While(cond, body) => {
                let done = self.open(I::Block(BlockType::Empty));
                let top = self.open(I::Loop(BlockType::Empty));
                self.expr(c, cond)?;
                self.emit(I::I32Eqz);
                self.br_if(done);
                self.loops.push((done, top));
                let result = self.block(c, body);
                self.loops.pop();
                result?;
                self.emit(I::Drop);
                self.br(top);
                self.close();
                self.close();
                self.emit(I::I32Const(0));
            }
            Expr::For(name, iter, body) => self.for_loop(c, e, name, iter, body)?,
            Expr::Fn(def) => {
                let ty = self.ty(c, e);
                self.closure(c, def, &ty)?;
            }
            Expr::Interp(pieces) => {
                self.text(c, "");
                for piece in pieces {
                    match piece {
                        Piece::Text(s) => self.text(c, s),
                        Piece::Code(e) => {
                            let ty = self.ty(c, e);
                            self.expr(c, e)?;
                            self.display(c, &ty)?;
                        }
                    }
                    self.emit(I::Call(rt::func::concat));
                }
            }
            Expr::Record(name, fields, base) => {
                let ty = self.ty(c, e);
                let Lowered::Record {
                    ty: st,
                    fields: order,
                } = c.lower(&ty)
                else {
                    return Err(format!("{name} is not a record"));
                };
                // The fields as written, in order, then the base.
                let mut values = Vec::new();
                for (field, value) in fields {
                    let fty = self.ty(c, value);
                    let val = c.val(&fty);
                    self.expr(c, value)?;
                    let local = self.local(val);
                    self.emit(I::LocalSet(local));
                    values.push((field.clone(), local));
                }
                let base_local = match base {
                    Some(base) => {
                        self.expr(c, base)?;
                        let local = self.local(reference(st));
                        self.emit(I::LocalSet(local));
                        Some(local)
                    }
                    None => None,
                };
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
                        }
                    }
                }
                self.emit(I::StructNew(st));
            }
            Expr::Field(base, field) => {
                let ty = self.ty(c, base);
                let Lowered::Record { ty: st, fields } = c.lower(&ty) else {
                    return Err(format!("a {ty} has no fields"));
                };
                let index = fields
                    .iter()
                    .position(|(f, _)| f == field)
                    .ok_or_else(|| format!("{ty} has no field {field}"))?;
                self.expr(c, base)?;
                self.emit(I::StructGet {
                    struct_type_index: st,
                    field_index: index as u32,
                });
            }
            Expr::Match(subject, arms) => {
                let subject_ty = self.ty(c, subject);
                let sval = c.val(&subject_ty);
                let ty = self.ty(c, e);
                let val = c.val(&ty);
                self.expr(c, subject)?;
                let s = self.local(sval);
                self.emit(I::LocalSet(s));
                let done = self.open(I::Block(BlockType::Result(val)));
                for arm in arms {
                    let next = self.open(I::Block(BlockType::Empty));
                    self.scopes.push(Vec::new());
                    self.pattern(c, &arm.pattern, s, &subject_ty, next)?;
                    let body = self.expr(c, &arm.body);
                    self.scopes.pop();
                    body?;
                    self.br(done);
                    self.close();
                }
                // The checker made sure some arm fits.
                self.emit(I::Unreachable);
                self.close();
            }
            Expr::Try(inner) => self.try_op(c, inner)?,
        }
        Ok(())
    }

    /// A string constant.
    pub(super) fn text(&mut self, c: &mut Compiler, s: &str) {
        let data = c.m.data(s.as_bytes());
        self.emit(I::I32Const(0));
        self.emit(I::I32Const(s.len() as i32));
        self.emit(I::ArrayNewData {
            array_type_index: rt::ty::bytes,
            array_data_index: data,
        });
    }

    /// The value of the name `name`, of type `ty`.
    fn var(&mut self, c: &mut Compiler, name: &Rc<str>, ty: &Ty) -> Gen {
        if let Some(binding) = self.lookup(name) {
            self.get(&binding);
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
        if c.checker.case_type(name).is_some() {
            return self.case(c, name, ty, None);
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
    fn case(&mut self, c: &mut Compiler, name: &str, ty: &Ty, holds: Option<&Expr>) -> Gen {
        let Lowered::Enum { base, cases } = c.lower(ty) else {
            return Err(format!("{name} is not a case of {ty}"));
        };
        let tag = cases
            .iter()
            .position(|(n, _)| **n == *name)
            .ok_or_else(|| format!("{ty} has no case {name}"))?;
        self.emit(I::I32Const(tag as i32));
        match (&cases[tag].1, holds) {
            (Some((st, _)), Some(value)) => {
                self.expr(c, value)?;
                self.emit(I::StructNew(*st));
            }
            (None, None) => self.emit(I::StructNew(base)),
            _ => return Err(format!("{name} holds the wrong number of values")),
        }
        Ok(())
    }

    /// A call `e` of the top-level function `name` (a method or a static
    /// function), with `receiver` as self if it is a method.
    fn call_global(
        &mut self,
        c: &mut Compiler,
        e: &Expr,
        name: &Rc<str>,
        receiver: Option<&Expr>,
        args: &[Expr],
    ) -> Gen {
        let callee_ty = self.concrete(
            c.rec
                .callees
                .get(&(e as *const Expr))
                .ok_or_else(|| format!("a call of {name} without a type"))?,
        );
        if !c.fns.contains_key(name) {
            return Err(format!("{name} is not a function the compiler knows"));
        }
        let type_args = c.type_args(name, &callee_ty);
        let func = c.instance(name, type_args)?;
        if let Some(receiver) = receiver {
            self.expr(c, receiver)?;
        }
        for arg in args {
            self.expr(c, arg)?;
        }
        self.emit(I::Call(func));
        Ok(())
    }

    fn call(&mut self, c: &mut Compiler, e: &Expr, callee: &Expr, args: &[Expr]) -> Gen {
        if let Expr::Var(name) = callee {
            let is_local = self.lookup(name).is_some();
            let is_global_var = c.globals.contains_key(name);
            if !is_local && !is_global_var {
                if c.fns.contains_key(name) {
                    let callee_ty = self.concrete(
                        c.rec
                            .callees
                            .get(&(e as *const Expr))
                            .ok_or("a call without a type")?,
                    );
                    let type_args = c.type_args(name, &callee_ty);
                    let func = c.instance(name, type_args)?;
                    for arg in args {
                        self.expr(c, arg)?;
                    }
                    self.emit(I::Call(func));
                    return Ok(());
                }
                if c.checker.case_type(name).is_some() || built_in_case(name).is_some() {
                    let ty = self.ty(c, e);
                    return self.case(c, name, &ty, args.first());
                }
                let args: Vec<&Expr> = args.iter().collect();
                return self.builtin(c, e, name, &args);
            }
        }
        // A function value. A name's type is noted at the call.
        let fty = match callee {
            Expr::Var(_) => self.concrete(
                c.rec
                    .callees
                    .get(&(e as *const Expr))
                    .ok_or("a call without a type")?,
            ),
            callee => self.ty(c, callee),
        };
        let (closure, func) = c.fn_types(&fty);
        match callee {
            Expr::Var(name) => self.var(c, name, &fty)?,
            callee => self.expr(c, callee)?,
        }
        let f = self.local(reference(closure));
        self.emit(I::LocalTee(f));
        for arg in args {
            self.expr(c, arg)?;
        }
        self.emit(I::LocalGet(f));
        self.emit(I::StructGet {
            struct_type_index: closure,
            field_index: 0,
        });
        self.emit(I::CallRef(func));
        Ok(())
    }

    /// `x?`: the value in a Some or Ok, or return the None or Err.
    fn try_op(&mut self, c: &mut Compiler, inner: &Expr) -> Gen {
        let ty = self.ty(c, inner);
        let Lowered::Enum { base, cases } = c.lower(&ty) else {
            return Err("? on something that is not an Option or Result".into());
        };
        let val = c.val(&ty);
        self.expr(c, inner)?;
        let v = self.local(val);
        self.emit(I::LocalSet(v));
        // Some and Ok are case 0; None and Err case 1.
        self.emit(I::LocalGet(v));
        self.emit(I::StructGet {
            struct_type_index: base,
            field_index: 0,
        });
        self.open(I::If(BlockType::Empty));
        let ret = self.ret.clone();
        let Lowered::Enum {
            base: rbase,
            cases: rcases,
        } = c.lower(&ret)
        else {
            return Err("? in a function that returns no Option or Result".into());
        };
        self.emit(I::I32Const(1));
        match (&cases[1].1, &rcases[1].1) {
            (Some((st, _)), Some((rst, _))) => {
                self.emit(I::LocalGet(v));
                self.emit(I::RefCastNullable(HeapType::Concrete(*st)));
                self.emit(I::StructGet {
                    struct_type_index: *st,
                    field_index: 1,
                });
                self.emit(I::StructNew(*rst));
            }
            _ => self.emit(I::StructNew(rbase)),
        }
        self.emit(I::Return);
        self.close();
        let Some((st, _)) = &cases[0].1 else {
            return Err("? on a type whose first case holds nothing".into());
        };
        self.emit(I::LocalGet(v));
        self.emit(I::RefCastNullable(HeapType::Concrete(*st)));
        self.emit(I::StructGet {
            struct_type_index: *st,
            field_index: 1,
        });
        Ok(())
    }

    /// Check that the value in local `s` (of type `ty`) fits `pattern`,
    /// branching to `fail` if not, and bind the names it binds.
    fn pattern(&mut self, c: &mut Compiler, pattern: &Pattern, s: u32, ty: &Ty, fail: u32) -> Gen {
        match pattern {
            Pattern::Any => {}
            Pattern::Bind(name) => {
                self.emit(I::LocalGet(s));
                self.bind_value(c, name, key(pattern), ty);
            }
            Pattern::Int(n) => {
                self.emit(I::LocalGet(s));
                self.emit(I::I64Const(*n as i64));
                self.emit(I::I64Ne);
                self.br_if(fail);
            }
            Pattern::Bool(b) => {
                self.emit(I::LocalGet(s));
                self.emit(I::I32Const(i32::from(*b)));
                self.emit(I::I32Ne);
                self.br_if(fail);
            }
            Pattern::Str(text) => {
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
                    .position(|(n, _)| n == name)
                    .ok_or_else(|| format!("{ty} has no case {name}"))?;
                self.emit(I::LocalGet(s));
                self.emit(I::StructGet {
                    struct_type_index: base,
                    field_index: 0,
                });
                self.emit(I::I32Const(tag as i32));
                self.emit(I::I32Ne);
                self.br_if(fail);
                if let (Some(inner), Some((st, held))) = (inner, &cases[tag].1) {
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
        }
        Ok(())
    }

    fn for_loop(&mut self, c: &mut Compiler, e: &Expr, name: &Rc<str>, iter: &Expr, body: &Block) -> Gen {
        let ty = self.ty(c, iter);
        // A list to walk (a range is walked as numbers).
        let (list_ty, item_ty) = match &ty {
            Ty::List(item) => (ty.clone(), (**item).clone()),
            Ty::Str => (Ty::list(Ty::Str), Ty::Str),
            Ty::Range => (Ty::Range, Ty::Int),
            ty => return Err(format!("cannot loop over a {ty}")),
        };
        self.expr(c, iter)?;
        if ty == Ty::Str {
            self.emit(I::Call(rt::func::chars));
        }
        let item_val = c.val(&item_ty);
        // i: the index (or for a range, the number); end: where it stops.
        let i = self.local(ValType::I64);
        let end = self.local(ValType::I64);
        let mut items = None;
        if list_ty == Ty::Range {
            let r = self.local(reference(rt::ty::range));
            self.emit(I::LocalTee(r));
            self.emit(I::StructGet {
                struct_type_index: rt::ty::range,
                field_index: 0,
            });
            self.emit(I::LocalSet(i));
            self.emit(I::LocalGet(r));
            self.emit(I::StructGet {
                struct_type_index: rt::ty::range,
                field_index: 1,
            });
            self.emit(I::LocalSet(end));
        } else {
            // A copy of the items as the loop starts, as the interpreter
            // walks a copy: what the body does to the list does not
            // change what it walks. (A string's characters are a new
            // list already.)
            let Lowered::List { list, array } = c.lower(&list_ty) else {
                return Err("not a list".into());
            };
            let l = self.local(reference(list));
            let a = self.local(reference(array));
            let n = self.local(ValType::I32);
            self.emit(I::LocalTee(l));
            self.emit(I::StructGet {
                struct_type_index: list,
                field_index: 0,
            });
            self.emit(I::LocalTee(n));
            self.emit(I::I64ExtendI32U);
            self.emit(I::LocalSet(end));
            if ty == Ty::Str {
                self.emit(I::LocalGet(l));
                self.emit(I::StructGet {
                    struct_type_index: list,
                    field_index: 1,
                });
                self.emit(I::LocalSet(a));
            } else {
                self.emit(I::LocalGet(n));
                self.emit(I::ArrayNewDefault(array));
                self.emit(I::LocalTee(a));
                self.emit(I::I32Const(0));
                self.emit(I::LocalGet(l));
                self.emit(I::StructGet {
                    struct_type_index: list,
                    field_index: 1,
                });
                self.emit(I::I32Const(0));
                self.emit(I::LocalGet(n));
                self.emit(I::ArrayCopy {
                    array_type_index_dst: array,
                    array_type_index_src: array,
                });
            }
            items = Some((a, array));
        }
        let done = self.open(I::Block(BlockType::Empty));
        let top = self.open(I::Loop(BlockType::Empty));
        self.emit(I::LocalGet(i));
        self.emit(I::LocalGet(end));
        self.emit(I::I64GeS);
        self.br_if(done);
        self.scopes.push(Vec::new());
        match items {
            Some((a, array)) => {
                self.emit(I::LocalGet(a));
                self.emit(I::LocalGet(i));
                self.emit(I::I32WrapI64);
                self.emit(I::ArrayGet(array));
            }
            None => self.emit(I::LocalGet(i)),
        }
        let _ = item_val;
        self.bind_value(c, name, key(e), &item_ty);
        let next = self.open(I::Block(BlockType::Empty));
        self.loops.push((done, next));
        let result = self.block(c, body);
        self.loops.pop();
        result?;
        self.emit(I::Drop);
        self.close();
        self.scopes.pop();
        self.emit(I::LocalGet(i));
        self.emit(I::I64Const(1));
        self.emit(I::I64Add);
        self.emit(I::LocalSet(i));
        self.br(top);
        self.close();
        self.close();
        self.emit(I::I32Const(0));
        Ok(())
    }

    /// `op` on the two values of type `ty` on the stack.
    fn binary_op(&mut self, c: &mut Compiler, op: BinOp, ty: &Ty) -> Gen {
        use BinOp::*;
        match (op, ty) {
            (Eq | Ne, ty) => {
                self.equal(c, ty)?;
                if op == Ne {
                    self.emit(I::I32Eqz);
                }
            }
            (Add, Ty::Int) => self.emit(I::Call(rt::func::add)),
            (Sub, Ty::Int) => self.emit(I::Call(rt::func::sub)),
            (Mul, Ty::Int) => self.emit(I::Call(rt::func::mul)),
            (Div, Ty::Int) => self.emit(I::Call(rt::func::div)),
            (Rem, Ty::Int) => self.emit(I::Call(rt::func::rem)),
            (BitAnd, Ty::Int) => self.emit(I::I64And),
            (BitOr, Ty::Int) => self.emit(I::I64Or),
            (BitXor, Ty::Int) => self.emit(I::I64Xor),
            (Shl | Shr, Ty::Int) => {
                // A shift by less than 0 or more than 63 bits fails.
                let b = self.local(ValType::I64);
                self.emit(I::LocalSet(b));
                self.emit(I::LocalGet(b));
                self.emit(I::I64Const(64));
                self.emit(I::I64GeU);
                self.open(I::If(BlockType::Empty));
                self.text(c, "cannot shift an Int by ");
                self.emit(I::LocalGet(b));
                self.emit(I::Call(rt::func::int_to_str));
                self.emit(I::Call(rt::func::concat));
                self.text(c, ": it has 64 bits");
                self.emit(I::Call(rt::func::concat));
                self.emit(I::Call(rt::func::fail));
                self.close();
                self.emit(I::LocalGet(b));
                self.emit(if op == Shl { I::I64Shl } else { I::I64ShrS });
            }
            (Add, Ty::Float) => self.emit(I::F64Add),
            (Sub, Ty::Float) => self.emit(I::F64Sub),
            (Mul, Ty::Float) => self.emit(I::F64Mul),
            (Div, Ty::Float) => self.emit(I::F64Div),
            (Rem, Ty::Float) => self.emit(I::Call(rt::func::fmod)),
            (Add, Ty::Str) => self.emit(I::Call(rt::func::concat)),
            (Add, Ty::List(_)) => {
                let concat = helpers::list_concat(c, ty);
                self.emit(I::Call(concat));
            }
            (Lt, Ty::Int) => self.emit(I::I64LtS),
            (Le, Ty::Int) => self.emit(I::I64LeS),
            (Gt, Ty::Int) => self.emit(I::I64GtS),
            (Ge, Ty::Int) => self.emit(I::I64GeS),
            (Lt, Ty::Float) => self.emit(I::F64Lt),
            (Le, Ty::Float) => self.emit(I::F64Le),
            (Gt, Ty::Float) => self.emit(I::F64Gt),
            (Ge, Ty::Float) => self.emit(I::F64Ge),
            (Lt | Le | Gt | Ge, Ty::Str) => {
                self.emit(I::Call(rt::func::str_cmp));
                self.emit(I::I32Const(0));
                self.emit(match op {
                    Lt => I::I32LtS,
                    Le => I::I32LeS,
                    Gt => I::I32GtS,
                    _ => I::I32GeS,
                });
            }
            (op, ty) => return Err(format!("cannot use {op} on {ty}")),
        }
        Ok(())
    }

    /// Whether the two values of type `ty` on the stack are equal, as an i32.
    pub(super) fn equal(&mut self, c: &mut Compiler, ty: &Ty) -> Gen {
        match ty {
            Ty::Int => self.emit(I::I64Eq),
            Ty::Float => self.emit(I::F64Eq),
            Ty::Nil | Ty::Bool | Ty::Var(_) | Ty::Param(_) => self.emit(I::I32Eq),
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
        if *ty == Ty::Str {
            return Ok(());
        }
        let show = helpers::show(c, ty)?;
        self.emit(I::Call(show));
        Ok(())
    }

    /// A call of the built-in `name` (the method-call form passes the
    /// receiver first).
    fn builtin(&mut self, c: &mut Compiler, e: &Expr, name: &str, args: &[&Expr]) -> Gen {
        let tys: Vec<Ty> = args.iter().map(|a| self.ty(c, a)).collect();
        let result = self.ty(c, e);
        match name {
            "print" | "str" => {
                // Every argument first, then how each shows: a list an
                // argument changes shows as it is after.
                let mut values = Vec::new();
                for (arg, ty) in args.iter().zip(&tys) {
                    self.expr(c, arg)?;
                    let val = c.val(ty);
                    let local = self.local(val);
                    self.emit(I::LocalSet(local));
                    values.push(local);
                }
                if args.is_empty() {
                    self.text(c, "");
                }
                for (i, (local, ty)) in values.into_iter().zip(&tys).enumerate() {
                    if i > 0 {
                        self.text(c, " ");
                        self.emit(I::Call(rt::func::concat));
                    }
                    self.emit(I::LocalGet(local));
                    self.display(c, ty)?;
                    if i > 0 {
                        self.emit(I::Call(rt::func::concat));
                    }
                }
                if name == "print" {
                    self.emit(I::Call(rt::func::print));
                    self.emit(I::I32Const(0));
                }
                return Ok(());
            }
            "assert" => {
                self.eval_all(c, args)?;
                let why = self.local(reference(rt::ty::bytes));
                self.emit(I::LocalSet(why));
                self.emit(I::I32Eqz);
                self.open(I::If(BlockType::Empty));
                self.emit(I::LocalGet(why));
                self.emit(I::Call(rt::func::fail_assert));
                self.close();
                self.emit(I::I32Const(0));
                return Ok(());
            }
            _ => {}
        }
        self.eval_all(c, args)?;
        match (name, &tys[..]) {
            ("len", [Ty::List(_)]) => {
                let Lowered::List { list, .. } = c.lower(&tys[0]) else {
                    unreachable!()
                };
                self.emit(I::StructGet {
                    struct_type_index: list,
                    field_index: 0,
                });
                self.emit(I::I64ExtendI32U);
            }
            ("len", [Ty::Str]) => self.emit(I::Call(rt::func::str_len)),
            ("len", [Ty::Range]) => {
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
                self.emit(I::Call(rt::func::range_len));
            }
            ("push", [list @ Ty::List(_), _]) => {
                let push = helpers::list_push(c, list);
                self.emit(I::Call(push));
                self.emit(I::I32Const(0));
            }
            ("pop", [list @ Ty::List(_)]) => {
                let pop = helpers::list_pop(c, list);
                self.emit(I::Call(pop));
            }
            ("list", [Ty::Range]) => {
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
                self.emit(I::Call(rt::func::range_list));
            }
            ("list", [Ty::Str]) => self.emit(I::Call(rt::func::chars)),
            ("list", [list @ Ty::List(_)]) => {
                let len = self.local(ValType::I64);
                let l = c.val(list);
                let tmp = self.local(l);
                self.emit(I::LocalTee(tmp));
                let Lowered::List { list: st, .. } = c.lower(list) else {
                    unreachable!()
                };
                self.emit(I::StructGet {
                    struct_type_index: st,
                    field_index: 0,
                });
                self.emit(I::I64ExtendI32U);
                self.emit(I::LocalSet(len));
                self.emit(I::LocalGet(tmp));
                self.emit(I::I64Const(0));
                self.emit(I::LocalGet(len));
                let slice = helpers::list_slice(c, list);
                self.emit(I::Call(slice));
            }
            ("int", [Ty::Int]) | ("float", [Ty::Float]) => {}
            ("int", [Ty::Float]) => self.emit(I::Call(rt::func::float_to_int)),
            ("int", [Ty::Str]) => self.emit(I::Call(rt::func::parse_int)),
            ("float", [Ty::Int]) => self.emit(I::F64ConvertI64S),
            ("float", [Ty::Str]) => self.emit(I::Call(rt::func::parse_float)),
            ("join", _) => self.emit(I::Call(rt::func::join)),
            ("split", _) => self.emit(I::Call(rt::func::split)),
            ("abs", [Ty::Int]) => self.emit(I::Call(rt::func::abs)),
            ("abs", [Ty::Float]) => self.emit(I::F64Abs),
            ("sqrt", _) => self.emit(I::F64Sqrt),
            ("min" | "max", [ty, _]) => {
                let val = c.val(ty);
                let b = self.local(val);
                let a = self.local(val);
                self.emit(I::LocalSet(b));
                self.emit(I::LocalSet(a));
                // `a <= b` picks a for min and b for max.
                if name == "min" {
                    self.emit(I::LocalGet(a));
                    self.emit(I::LocalGet(b));
                } else {
                    self.emit(I::LocalGet(b));
                    self.emit(I::LocalGet(a));
                }
                self.emit(I::LocalGet(a));
                self.emit(I::LocalGet(b));
                self.binary_op(c, BinOp::Le, ty)?;
                self.emit(I::TypedSelect(val));
            }
            ("sort", [Ty::List(item)]) => self.emit(I::Call(match **item {
                Ty::Int => rt::func::sort_int,
                Ty::Float => rt::func::sort_float,
                _ => rt::func::sort_str,
            })),
            ("slice", [Ty::Str, ..]) => self.emit(I::Call(rt::func::str_slice)),
            ("slice", [list @ Ty::List(_), ..]) => {
                let slice = helpers::list_slice(c, list);
                self.emit(I::Call(slice));
            }
            _ => {
                let tys: Vec<String> = tys.iter().map(Ty::to_string).collect();
                return Err(format!("{name}({}) is not compiled yet", tys.join(", ")));
            }
        }
        let _ = result;
        Ok(())
    }

    fn eval_all(&mut self, c: &mut Compiler, args: &[&Expr]) -> Gen {
        for arg in args {
            self.expr(c, arg)?;
        }
        Ok(())
    }
}

/// Push the zero of `val`.
pub fn emit_zero(f: &mut FnGen, val: ValType) {
    f.emit(match val {
        ValType::I32 => I::I32Const(0),
        ValType::I64 => I::I64Const(0),
        ValType::F64 => I::F64Const(0.0.into()),
        ValType::Ref(r) => I::RefNull(r.heap_type),
        _ => unreachable!(),
    });
}
