//! The type checker: every input is checked before any of it runs.
//!
//! Parameters of named functions and the results of generic ones are
//! written out; everything else is inferred, by unification (each unknown
//! type is a variable, solved as the code uses it). Only top-level
//! functions can be generic. The checker keeps the types of globals from
//! one input to the next, and lets a global change its type only while no
//! other global uses it: redefining a function in place is how Squire is
//! changed live, and its callers stay checked.

use crate::ast::{BinOp, Block, Expr, FnDef, StmtKind, Target, TypeExpr, UnOp};
use crate::builtins;
use crate::types::{Scheme, Ty};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::rc::Rc;

/// Why a program does not type-check.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeError {
    pub line: u32,
    pub message: String,
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

type Checked<T> = Result<T, String>;

/// How a name was defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// By `let`: a variable, which can be assigned.
    Let,
    /// By `fn`: redefined only by another `fn`.
    Fn,
}

/// A global: its type, and the globals its definition uses.
#[derive(Debug, Clone)]
pub struct Global {
    pub scheme: Scheme,
    pub kind: Kind,
    pub uses: BTreeSet<Rc<str>>,
}

/// What a top-level statement gave, for the REPL to show.
#[derive(Debug, Clone, PartialEq)]
pub enum Shown {
    /// Nothing to show.
    Nothing,
    /// An expression's value has this type.
    Value(String),
    /// A global was defined with this type.
    Defined(Rc<str>, String),
}

struct Local {
    ty: Ty,
    kind: Kind,
}

/// The function being checked.
struct FnCtx {
    ret: Ty,
    loops: u32,
}

#[derive(Default)]
pub struct Checker {
    /// What each type variable was solved as.
    subst: Vec<Option<Ty>>,
    /// Local scopes, innermost last; none at the top level.
    scopes: Vec<HashMap<Rc<str>, Local>>,
    globals: BTreeMap<Rc<str>, Global>,
    fns: Vec<FnCtx>,
    /// Loops at the top level, outside any function.
    top_loops: u32,
    /// The type parameters of the generic function being checked.
    generics: Rc<[Rc<str>]>,
    /// Globals that code stored by a top-level expression or assignment
    /// uses (`fs.push(fn() { y })`): nothing says where that code went, so
    /// their types are pinned.
    pinned: BTreeSet<Rc<str>>,
    /// The globals the code of the current top-level statement uses inside
    /// functions: code that reads them again later.
    uses: BTreeSet<Rc<str>>,
    line: u32,
}

/// The largest type the checker builds, in nodes: generic calls can double
/// a type's size each time.
pub const MAX_TYPE_SIZE: usize = 200;

/// The checker's lasting state, to put back when an input is undone.
#[derive(Clone)]
pub struct Saved {
    globals: BTreeMap<Rc<str>, Global>,
    pinned: BTreeSet<Rc<str>>,
}

impl Checker {
    pub fn globals(&self) -> &BTreeMap<Rc<str>, Global> {
        &self.globals
    }

    /// The lasting state, to [`restore`](Self::restore) if the program
    /// that was checked then fails to run.
    pub fn save(&self) -> Saved {
        Saved {
            globals: self.globals.clone(),
            pinned: self.pinned.clone(),
        }
    }

    pub fn restore(&mut self, saved: Saved) {
        self.globals = saved.globals;
        self.pinned = saved.pinned;
    }

    /// Check a top-level `program`. On success its globals are defined;
    /// on failure nothing changes.
    pub fn check_program(&mut self, program: &Block) -> Result<Vec<Shown>, TypeError> {
        let saved = self.save();
        self.subst.clear();
        self.scopes.clear();
        self.fns.clear();
        self.top_loops = 0;
        self.generics = Rc::new([]);
        self.line = program.stmts.first().map_or(1, |s| s.line);
        let result = match self.top(program) {
            Ok((shown, used_at)) => self.commit(program, &saved, &used_at).map(|()| shown),
            Err(e) => Err(e),
        };
        match result {
            Ok(shown) => Ok(shown.iter().map(|s| self.shown(s)).collect()),
            Err(message) => {
                self.restore(saved);
                Err(TypeError {
                    line: self.line,
                    message,
                })
            }
        }
    }

    /// Check the top-level statements, for what each shows (with types
    /// that may still have unknowns in them), and where each global is
    /// first used by code that keeps it: the statement and its name.
    #[allow(clippy::type_complexity)]
    fn top(
        &mut self,
        program: &Block,
    ) -> Checked<(Vec<(Shown, Option<Ty>)>, BTreeMap<Rc<str>, (usize, String)>)> {
        self.hoist(program)?;
        let mut shown = Vec::new();
        let mut used_at = BTreeMap::new();
        for (i, stmt) in program.stmts.iter().enumerate() {
            self.line = stmt.line;
            self.uses.clear();
            let show = match &stmt.kind {
                StmtKind::Expr(expr) => {
                    let ty = self.expr(expr)?;
                    (Shown::Nothing, Some(ty))
                }
                StmtKind::Let(name, _, _) => {
                    self.stmt(&stmt.kind)?;
                    let uses = std::mem::take(&mut self.uses);
                    let global = self.globals.get_mut(name).expect("defined");
                    global.uses = uses;
                    (Shown::Defined(name.clone(), String::new()), None)
                }
                StmtKind::Fn(def) => {
                    let name = def.name.as_ref().expect("named");
                    self.stmt(&stmt.kind)?;
                    let uses = std::mem::take(&mut self.uses);
                    let global = self.globals.get_mut(name).expect("defined");
                    global.uses = uses;
                    (Shown::Defined(name.clone(), String::new()), None)
                }
                kind => {
                    self.stmt(kind)?;
                    (Shown::Nothing, None)
                }
            };
            // Expression and assignment statements can store functions
            // anywhere: what those use is pinned.
            let user = match &show {
                (Shown::Defined(name, _), _) => name.to_string(),
                _ => {
                    let uses = std::mem::take(&mut self.uses);
                    self.pinned.extend(uses.iter().cloned());
                    for name in uses {
                        used_at
                            .entry(name)
                            .or_insert((i, format!("code stored on line {}", stmt.line)));
                    }
                    String::new()
                }
            };
            if !user.is_empty() {
                for name in &self.globals[&*user].uses {
                    used_at.entry(name.clone()).or_insert((i, user.clone()));
                }
            }
            shown.push(show);
        }
        Ok((shown, used_at))
    }

    /// Solve what is left, check that every new global has a known type and
    /// that no global changed its type under a user. `saved` are the globals
    /// from before.
    fn commit(
        &mut self,
        program: &Block,
        saved: &Saved,
        used_at: &BTreeMap<Rc<str>, (usize, String)>,
    ) -> Checked<()> {
        let defined: BTreeSet<Rc<str>> = program
            .stmts
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Let(name, ..) => Some(name.clone()),
                StmtKind::Fn(def) => def.name.clone(),
                _ => None,
            })
            .collect();
        for name in &defined {
            let global = &self.globals[name];
            let ty = self.zonk(&global.scheme.ty);
            if ty.has_vars() {
                let line = program
                    .stmts
                    .iter()
                    .find(|s| defines(&s.kind, name))
                    .map_or(1, |s| s.line);
                self.line = line;
                return Err(format!(
                    "cannot tell the type of {name} ({}): add a type, like let xs: List<Int> = []",
                    ty.show(&global.scheme.params)
                ));
            }
            let scheme = Scheme {
                params: global.scheme.params.clone(),
                ty,
            };
            if let Some(old) = saved.globals.get(name)
                && old.scheme != scheme
            {
                let def = program
                    .stmts
                    .iter()
                    .position(|s| defines(&s.kind, name))
                    .unwrap_or(0);
                // Earlier inputs' globals that use it, unless redefined now.
                let mut users: Vec<String> = saved
                    .globals
                    .iter()
                    .filter(|(user, g)| g.uses.contains(name) && !defined.contains(*user) && *user != name)
                    .map(|(user, _)| user.to_string())
                    .collect();
                // This input's code that used it before a `let` changed it
                // (a `fn`'s new type holds from the input's start).
                let by_let = matches!(program.stmts[def].kind, StmtKind::Let(..));
                if let Some((at, user)) = used_at.get(name)
                    && by_let
                    && *at < def
                    && **user != **name
                {
                    users.push(user.clone());
                }
                if saved.pinned.contains(name) {
                    users.push("code stored by an earlier input".into());
                }
                if !users.is_empty() {
                    self.line = program.stmts[def].line;
                    return Err(format!(
                        "{name} would change type from {} to {scheme}, but {} uses it: redefine {} too, in the same input{}",
                        old.scheme,
                        users.join(", "),
                        if users.len() == 1 { "it" } else { "them" },
                        if by_let { ", after it" } else { "" },
                    ));
                }
            }
            self.globals.get_mut(name).expect("defined").scheme = scheme;
        }
        Ok(())
    }

    /// What a statement shows, once checked.
    fn shown(&self, shown: &(Shown, Option<Ty>)) -> Shown {
        match shown {
            (Shown::Defined(name, _), _) => {
                Shown::Defined(name.clone(), self.globals[name].scheme.to_string())
            }
            (_, Some(ty)) => {
                let ty = self.zonk(ty);
                match ty {
                    Ty::Nil => Shown::Nothing,
                    ty => Shown::Value(ty.show(&self.generics).to_string()),
                }
            }
            (shown, None) => shown.clone(),
        }
    }

    /// The type of an expression, without running it (`:type`).
    pub fn type_of(&mut self, expr: &Expr) -> Result<String, TypeError> {
        let saved = self.save();
        self.subst.clear();
        self.scopes.clear();
        self.fns.clear();
        let result = self.expr(expr).map(|ty| self.zonk(&ty).to_string());
        self.restore(saved);
        result.map_err(|message| TypeError {
            line: self.line,
            message,
        })
    }

    // Unification.

    pub fn fresh(&mut self) -> Ty {
        self.subst.push(None);
        Ty::Var(self.subst.len() as u32 - 1)
    }

    /// `ty` with its outermost variable solved, if it is.
    pub fn resolve(&self, ty: &Ty) -> Ty {
        let mut ty = ty.clone();
        while let Ty::Var(v) = ty {
            match &self.subst[v as usize] {
                Some(solved) => ty = solved.clone(),
                None => break,
            }
        }
        ty
    }

    /// `ty` with every solved variable replaced.
    pub fn zonk(&self, ty: &Ty) -> Ty {
        match self.resolve(ty) {
            Ty::List(item) => Ty::list(self.zonk(&item)),
            Ty::Fn(params, ret) => Ty::func(params.iter().map(|p| self.zonk(p)).collect(), self.zonk(&ret)),
            ty => ty,
        }
    }

    fn occurs(&self, v: u32, ty: &Ty) -> bool {
        match self.resolve(ty) {
            Ty::Var(w) => v == w,
            Ty::List(item) => self.occurs(v, &item),
            Ty::Fn(params, ret) => self.occurs(v, &ret) || params.iter().any(|p| self.occurs(v, p)),
            _ => false,
        }
    }

    /// Make `a` and `b` the same type, if they can be.
    pub fn unify(&mut self, a: &Ty, b: &Ty) -> bool {
        let (a, b) = (self.resolve(a), self.resolve(b));
        match (&a, &b) {
            (Ty::Var(v), Ty::Var(w)) if v == w => true,
            (Ty::Var(v), ty) | (ty, Ty::Var(v)) => {
                if self.occurs(*v, ty) {
                    return false;
                }
                self.subst[*v as usize] = Some(ty.clone());
                true
            }
            (Ty::List(a), Ty::List(b)) => self.unify(a, b),
            (Ty::Fn(ap, ar), Ty::Fn(bp, br)) => {
                ap.len() == bp.len()
                    && ap.iter().zip(bp.iter()).all(|(a, b)| self.unify(a, b))
                    && self.unify(ar, br)
            }
            (a, b) => a == b,
        }
    }

    /// Unify, or say what was expected.
    pub fn want(&mut self, found: &Ty, expected: &Ty, what: &str) -> Checked<()> {
        if self.unify(found, expected) {
            return Ok(());
        }
        Err(format!(
            "{what} should be {}, not {}",
            self.zonk(expected).show(&self.generics),
            self.zonk(found).show(&self.generics)
        ))
    }

    /// Show a type, for messages.
    pub fn display(&self, ty: &Ty) -> String {
        self.zonk(ty).show(&self.generics).to_string()
    }

    // Names.

    fn scheme_of(&mut self, name: &str) -> Option<Scheme> {
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.get(name) {
                return Some(Scheme::mono(local.ty.clone()));
            }
        }
        let global = self.globals.get(name)?;
        let scheme = global.scheme.clone();
        // Code outside functions runs once, now: only functions read the
        // global again later.
        if !self.fns.is_empty() {
            self.uses.insert(name.into());
        }
        Some(scheme)
    }

    /// A fresh copy of `scheme`'s type for one use.
    fn instantiate(&mut self, scheme: &Scheme) -> Ty {
        if scheme.params.is_empty() {
            return scheme.ty.clone();
        }
        let vars: Vec<Ty> = scheme.params.iter().map(|_| self.fresh()).collect();
        replace_params(&scheme.ty, &vars)
    }

    fn var(&mut self, name: &str) -> Checked<Ty> {
        match self.scheme_of(name) {
            Some(scheme) => Ok(self.instantiate(&scheme)),
            None if builtins::find(name).is_some() => Err(format!(
                "{name} is built in: call it, or pass fn(x) {{ {name}(x) }} instead"
            )),
            None => Err(format!("{name} is not defined")),
        }
    }

    fn define(&mut self, name: &Rc<str>, ty: Ty, kind: Kind) -> Checked<()> {
        if builtins::find(name).is_some() {
            return Err(format!("{name} is built in: pick another name"));
        }
        match self.scopes.last_mut() {
            Some(scope) => {
                if scope.contains_key(name) {
                    return Err(format!(
                        "{name} is already defined here: assign it with {name} = ..., or pick another name"
                    ));
                }
                scope.insert(name.clone(), Local { ty, kind });
            }
            None => {
                let params = if self.generics.is_empty() {
                    Rc::new([])
                } else {
                    self.generics.clone()
                };
                self.globals.insert(
                    name.clone(),
                    Global {
                        scheme: Scheme { params, ty },
                        kind,
                        uses: BTreeSet::new(),
                    },
                );
            }
        }
        Ok(())
    }

    fn kind_of(&self, name: &str) -> Option<Kind> {
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.get(name) {
                return Some(local.kind);
            }
        }
        self.globals.get(name).map(|g| g.kind)
    }

    // Types as written.

    fn type_expr(&self, te: &TypeExpr) -> Checked<Ty> {
        Ok(match te {
            TypeExpr::Fn(params, ret) => Ty::func(
                params.iter().map(|p| self.type_expr(p)).collect::<Checked<_>>()?,
                match ret {
                    Some(ret) => self.type_expr(ret)?,
                    None => Ty::Nil,
                },
            ),
            TypeExpr::Named(name, args) => {
                let arity = |n: usize| -> Checked<()> {
                    if args.len() == n {
                        Ok(())
                    } else {
                        Err(format!(
                            "{name} takes {n} type argument{}",
                            if n == 1 { "" } else { "s" }
                        ))
                    }
                };
                if let Some(i) = self.generics.iter().position(|g| g == name) {
                    arity(0)?;
                    return Ok(Ty::Param(i as u32));
                }
                let ty = match &**name {
                    "Nil" => Ty::Nil,
                    "Bool" => Ty::Bool,
                    "Int" => Ty::Int,
                    "Float" => Ty::Float,
                    "Str" => Ty::Str,
                    "Range" => Ty::Range,
                    "List" => {
                        arity(1)?;
                        return Ok(Ty::list(self.type_expr(&args[0])?));
                    }
                    _ => {
                        return Err(format!(
                            "unknown type {name} (the types: Nil, Bool, Int, Float, Str, Range, List<T>, fn(T) -> U)"
                        ));
                    }
                };
                arity(0)?;
                ty
            }
        })
    }

    // Statements and blocks.

    /// Define the block's named functions before its statements run, so
    /// they can call each other in any order.
    fn hoist(&mut self, block: &Block) -> Checked<()> {
        let mut names = BTreeSet::new();
        for stmt in &block.stmts {
            let name = match &stmt.kind {
                StmtKind::Let(name, ..) => name,
                StmtKind::Fn(def) => def.name.as_ref().expect("named"),
                _ => continue,
            };
            if !names.insert(name.clone()) {
                self.line = stmt.line;
                return Err(format!(
                    "{name} is defined twice here: assign it with {name} = ..., or pick another name"
                ));
            }
        }
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                self.line = stmt.line;
                let top = self.scopes.is_empty();
                if !def.generics.is_empty() && !top {
                    return Err("only top-level functions can be generic".into());
                }
                let name = def.name.as_ref().expect("named");
                if top {
                    self.generics = def.generics.clone().into();
                }
                let ty = self.signature(def);
                let ty = ty.and_then(|ty| self.define(name, ty, Kind::Fn));
                if top {
                    self.generics = Rc::new([]);
                }
                ty?;
            }
        }
        Ok(())
    }

    /// A function's type from its signature: unknowns where it leaves
    /// types out.
    fn signature(&mut self, def: &FnDef) -> Checked<Ty> {
        let mut params = Vec::new();
        for param in &def.params {
            params.push(match &param.ty {
                Some(te) => self.type_expr(te)?,
                None if def.name.is_some() => {
                    return Err(format!(
                        "{}: give the parameter {} a type, like {}: Int",
                        def.name.as_deref().unwrap_or("fn"),
                        param.name,
                        param.name
                    ));
                }
                None => self.fresh(),
            });
        }
        let ret = match &def.ret {
            Some(te) => self.type_expr(te)?,
            None if !def.generics.is_empty() => {
                return Err("generic functions need a result type: fn f<T>(x: T) -> T".into());
            }
            None => self.fresh(),
        };
        Ok(Ty::func(params, ret))
    }

    fn block(&mut self, block: &Block) -> Checked<Ty> {
        self.scopes.push(HashMap::new());
        let ty = self.block_in_scope(block);
        self.scopes.pop();
        ty
    }

    fn block_in_scope(&mut self, block: &Block) -> Checked<Ty> {
        self.hoist(block)?;
        let mut ty = Ty::Nil;
        for stmt in &block.stmts {
            self.line = stmt.line;
            ty = self.stmt(&stmt.kind)?;
        }
        Ok(ty)
    }

    /// Check a statement, for its type as the last one in a block.
    fn stmt(&mut self, stmt: &StmtKind) -> Checked<Ty> {
        match stmt {
            StmtKind::Expr(expr) => self.expr(expr),
            StmtKind::Let(name, te, value) => {
                let ty = match te {
                    Some(te) => {
                        let ty = self.type_expr(te)?;
                        self.expect(value, &ty, &format!("{name}"))?;
                        ty
                    }
                    None => self.expr(value)?,
                };
                self.define(name, ty, Kind::Let)?;
                Ok(Ty::Nil)
            }
            StmtKind::Fn(def) => {
                let name = def.name.as_ref().expect("named");
                let top = self.scopes.is_empty();
                if top {
                    self.generics = def.generics.clone().into();
                }
                let ty = match self.scopes.iter().rev().find_map(|s| s.get(name)) {
                    Some(local) => local.ty.clone(),
                    None => self.globals[name].scheme.ty.clone(),
                };
                let result = self.function(def, &ty);
                if top {
                    self.generics = Rc::new([]);
                }
                result?;
                Ok(Ty::Nil)
            }
            StmtKind::Assign(target, op, value) => {
                match target {
                    Target::Var(name) => {
                        match self.kind_of(name) {
                            Some(Kind::Let) => {}
                            Some(Kind::Fn) => {
                                return Err(format!("{name} is a function: redefine it with fn"));
                            }
                            None => {
                                return Err(format!("{name} is not defined: let {name} = ... defines it"));
                            }
                        }
                        let ty = self.var(name)?;
                        self.assign(&ty, *op, value, name)?;
                    }
                    Target::Index(list, index) => {
                        let list_ty = self.expr(list)?;
                        let item = match self.resolve(&list_ty) {
                            Ty::List(item) => (*item).clone(),
                            Ty::Str => return Err("strings cannot change: build a new one".into()),
                            Ty::Var(_) => return Err("cannot tell what this is a list of: add a type".into()),
                            ty => return Err(format!("cannot assign into a {}", self.display(&ty))),
                        };
                        self.expect(index, &Ty::Int, "the index")?;
                        self.assign(&item, *op, value, "the element")?;
                    }
                }
                Ok(Ty::Nil)
            }
            StmtKind::Return(value) => {
                let Some(ret) = self.fns.last().map(|f| f.ret.clone()) else {
                    return Err("return outside a function".into());
                };
                match value {
                    Some(value) => self.expect(value, &ret, "the returned value")?,
                    None => self.want(&Ty::Nil, &ret, "the returned value")?,
                }
                // Nothing after it runs: it fits any type.
                Ok(self.fresh())
            }
            StmtKind::Break | StmtKind::Continue => {
                let loops = self.fns.last().map_or(self.top_loops, |f| f.loops);
                if loops == 0 {
                    return Err(format!(
                        "{} outside a loop",
                        if matches!(stmt, StmtKind::Break) {
                            "break"
                        } else {
                            "continue"
                        }
                    ));
                }
                Ok(self.fresh())
            }
        }
    }

    fn assign(&mut self, ty: &Ty, op: Option<BinOp>, value: &Expr, what: &str) -> Checked<()> {
        match op {
            None => self.expect(value, ty, what),
            Some(op) => {
                let value_ty = self.expr(value)?;
                let result = self.arithmetic(op, ty, &value_ty)?;
                self.want(&result, ty, what)
            }
        }
    }

    /// Check a function's body against its type `ty`.
    fn function(&mut self, def: &FnDef, ty: &Ty) -> Checked<()> {
        let Ty::Fn(params, ret) = self.resolve(ty) else {
            return Err(format!(
                "{} is not a function here",
                def.name.as_deref().unwrap_or("this")
            ));
        };
        let line = self.line;
        self.fns.push(FnCtx {
            ret: (*ret).clone(),
            loops: 0,
        });
        let mut scope = HashMap::new();
        for (param, ty) in def.params.iter().zip(params.iter()) {
            scope.insert(
                param.name.clone(),
                Local {
                    ty: ty.clone(),
                    kind: Kind::Let,
                },
            );
        }
        self.scopes.push(scope);
        let body = self.block_in_scope(&def.body);
        self.scopes.pop();
        self.fns.pop();
        let body = body?;
        if !self.unify(&body, &ret) {
            self.line = def.body.stmts.last().map_or(line, |s| s.line);
            let name = def.name.as_deref().unwrap_or("this function");
            return Err(format!(
                "{name} should return {}, but its last line is {}",
                self.display(&ret),
                self.display(&body)
            ));
        }
        Ok(())
    }

    // Expressions.

    /// Check `expr` against the type it should have. A function literal
    /// gets its parameter types from it: `xs.map(fn(x) { x * 2 })`.
    fn expect(&mut self, expr: &Expr, expected: &Ty, what: &str) -> Checked<()> {
        if let Expr::Fn(def) = expr {
            let ty = self.signature(def)?;
            self.want(&ty, expected, what)?;
            return self.function(def, &ty);
        }
        let ty = self.expr(expr)?;
        self.want(&ty, expected, what)
    }

    pub fn expr(&mut self, expr: &Expr) -> Checked<Ty> {
        let ty = self.expr_type(expr)?;
        if self.too_big(&ty) {
            return Err(format!(
                "this expression's type is too big (more than {MAX_TYPE_SIZE} parts)"
            ));
        }
        Ok(ty)
    }

    /// Whether `ty` has more than [`MAX_TYPE_SIZE`] nodes, counting no
    /// further than that.
    fn too_big(&self, ty: &Ty) -> bool {
        fn count(c: &Checker, ty: &Ty, budget: &mut usize) -> bool {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            match c.resolve(ty) {
                Ty::List(item) => count(c, &item, budget),
                Ty::Fn(params, ret) => params.iter().all(|p| count(c, p, budget)) && count(c, &ret, budget),
                _ => true,
            }
        }
        let mut budget = MAX_TYPE_SIZE;
        !count(self, ty, &mut budget)
    }

    fn expr_type(&mut self, expr: &Expr) -> Checked<Ty> {
        Ok(match expr {
            Expr::Nil => Ty::Nil,
            Expr::Bool(_) => Ty::Bool,
            Expr::Int(_) => Ty::Int,
            Expr::Float(_) => Ty::Float,
            Expr::Str(_) => Ty::Str,
            Expr::List(items) => {
                let item = self.fresh();
                for (i, expr) in items.iter().enumerate() {
                    self.expect(expr, &item, &format!("item {i} of the list"))?;
                }
                Ty::list(item)
            }
            Expr::Var(name) => self.var(name)?,
            Expr::Unary(op, operand) => {
                let ty = self.expr(operand)?;
                match (op, self.resolve(&ty)) {
                    (UnOp::Neg, ty @ (Ty::Int | Ty::Float)) => ty,
                    (UnOp::Not, Ty::Bool) => Ty::Bool,
                    (_, Ty::Var(_)) => return Err("cannot tell the type of this operand: add a type".into()),
                    (UnOp::Neg, ty) => return Err(format!("cannot negate a {}", self.display(&ty))),
                    (UnOp::Not, ty) => return Err(format!("! takes a Bool, not a {}", self.display(&ty))),
                }
            }
            Expr::Binary(op, left, right) => {
                let l = self.expr(left)?;
                let r = self.expr(right)?;
                match op {
                    BinOp::Eq | BinOp::Ne => {
                        self.same(*op, &l, &r)?;
                        if let Ty::Fn(..) = self.resolve(&l) {
                            return Err("functions cannot be compared".into());
                        }
                        Ty::Bool
                    }
                    BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        self.same(*op, &l, &r)?;
                        match self.resolve(&l) {
                            Ty::Int | Ty::Float | Ty::Str => Ty::Bool,
                            Ty::Var(_) => {
                                return Err("cannot tell the type of the operands: add a type".into());
                            }
                            ty => return Err(format!("cannot order {}s with {op}", self.display(&ty))),
                        }
                    }
                    _ => self.arithmetic(*op, &l, &r)?,
                }
            }
            Expr::And(left, right) | Expr::Or(left, right) => {
                let op = if matches!(expr, Expr::And(..)) { "&&" } else { "||" };
                self.expect(left, &Ty::Bool, &format!("the left of {op}"))?;
                self.expect(right, &Ty::Bool, &format!("the right of {op}"))?;
                Ty::Bool
            }
            Expr::Range(start, end) => {
                self.expect(start, &Ty::Int, "the start of the range")?;
                self.expect(end, &Ty::Int, "the end of the range")?;
                Ty::Range
            }
            Expr::Call(callee, args) => {
                let args: Vec<&Expr> = args.iter().collect();
                match &**callee {
                    Expr::Var(name) => self.call_named(name, &args)?,
                    callee => {
                        let ty = self.expr(callee)?;
                        self.call(None, &ty, &args)?
                    }
                }
            }
            Expr::Method(receiver, name, args) => {
                let args: Vec<&Expr> = std::iter::once(&**receiver).chain(args.iter()).collect();
                self.call_named(name, &args)?
            }
            Expr::Index(base, index) => {
                let base_ty = self.expr(base)?;
                self.expect(index, &Ty::Int, "the index")?;
                match self.resolve(&base_ty) {
                    Ty::List(item) => (*item).clone(),
                    Ty::Str => Ty::Str,
                    Ty::Range => Ty::Int,
                    Ty::Var(_) => return Err("cannot tell what is being indexed: add a type".into()),
                    ty => return Err(format!("cannot index a {}", self.display(&ty))),
                }
            }
            Expr::Block(block) => self.block(block)?,
            Expr::If(cond, then, otherwise) => {
                self.expect(cond, &Ty::Bool, "the condition")?;
                let then_ty = self.block(then)?;
                match otherwise {
                    None => Ty::Nil,
                    Some(otherwise) => {
                        let else_ty = self.expr(otherwise)?;
                        if !self.unify(&then_ty, &else_ty) {
                            return Err(format!(
                                "the branches of this if give different types, {} and {}: end both with the same type",
                                self.display(&then_ty),
                                self.display(&else_ty)
                            ));
                        }
                        then_ty
                    }
                }
            }
            Expr::While(cond, body) => {
                self.expect(cond, &Ty::Bool, "the condition")?;
                self.in_loop(|c| c.block(body))?;
                Ty::Nil
            }
            Expr::For(name, iter, body) => {
                let iter_ty = self.expr(iter)?;
                let item = match self.resolve(&iter_ty) {
                    Ty::List(item) => (*item).clone(),
                    Ty::Range => Ty::Int,
                    Ty::Str => Ty::Str,
                    Ty::Var(_) => return Err("cannot tell what this loops over: add a type".into()),
                    ty => return Err(format!("cannot loop over a {}", self.display(&ty))),
                };
                let mut scope = HashMap::new();
                scope.insert(
                    name.clone(),
                    Local {
                        ty: item,
                        kind: Kind::Let,
                    },
                );
                self.scopes.push(scope);
                let body = self.in_loop(|c| c.block(body));
                self.scopes.pop();
                body?;
                Ty::Nil
            }
            Expr::Fn(def) => {
                let ty = self.signature(def)?;
                self.function(def, &ty)?;
                ty
            }
        })
    }

    fn in_loop(&mut self, f: impl FnOnce(&mut Self) -> Checked<Ty>) -> Checked<Ty> {
        *self.loops() += 1;
        let result = f(self);
        *self.loops() -= 1;
        result
    }

    /// How many loops the code being checked is in, in its function.
    fn loops(&mut self) -> &mut u32 {
        match self.fns.last_mut() {
            Some(f) => &mut f.loops,
            None => &mut self.top_loops,
        }
    }

    /// Both operands of `op` must have one type.
    fn same(&mut self, op: BinOp, l: &Ty, r: &Ty) -> Checked<()> {
        if self.unify(l, r) {
            return Ok(());
        }
        let (l, r) = (self.zonk(l), self.zonk(r));
        let hint = match (&l, &r) {
            (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => ": float(x) and int(x) convert",
            (Ty::Str, _) | (_, Ty::Str) if op == BinOp::Add => ": str(x) makes a string",
            _ => "",
        };
        Err(format!(
            "cannot use {op} on {} and {}{hint}",
            l.show(&self.generics),
            r.show(&self.generics)
        ))
    }

    fn arithmetic(&mut self, op: BinOp, l: &Ty, r: &Ty) -> Checked<Ty> {
        self.same(op, l, r)?;
        match (op, self.resolve(l)) {
            (_, ty @ (Ty::Int | Ty::Float)) => Ok(ty),
            (BinOp::Add, ty @ (Ty::Str | Ty::List(_))) => Ok(ty),
            (_, Ty::Var(_)) => Err("cannot tell the type of the operands: add a type".into()),
            (_, ty) => Err(format!("cannot use {op} on {}", self.display(&ty))),
        }
    }

    /// A call of the function named `name`: a variable, a global or a
    /// built-in.
    fn call_named(&mut self, name: &Rc<str>, args: &[&Expr]) -> Checked<Ty> {
        if self.scheme_of(name).is_none()
            && let Some(builtin) = builtins::find(name)
        {
            let mut tys = Vec::new();
            for arg in args {
                tys.push(self.expr(arg)?);
            }
            return (builtin.check)(self, &tys).map_err(|e| format!("{name}: {e}"));
        }
        let ty = self.var(name).map_err(|e| {
            if self.kind_of(name).is_none() && builtins::find(name).is_none() {
                format!("no function named {name}")
            } else {
                e
            }
        })?;
        self.call(Some(name), &ty, args)
    }

    fn call(&mut self, name: Option<&str>, ty: &Ty, args: &[&Expr]) -> Checked<Ty> {
        let ty = match self.resolve(ty) {
            Ty::Var(v) => {
                let params: Vec<Ty> = args.iter().map(|_| self.fresh()).collect();
                let ret = self.fresh();
                let ty = Ty::func(params, ret);
                self.unify(&Ty::Var(v), &ty);
                ty
            }
            ty => ty,
        };
        let name = name.unwrap_or("this function");
        let Ty::Fn(params, ret) = ty else {
            return Err(format!("{name} is a {}, not a function", self.display(&ty)));
        };
        if params.len() != args.len() {
            return Err(format!(
                "{name} takes {} argument{}, not {}",
                params.len(),
                if params.len() == 1 { "" } else { "s" },
                args.len()
            ));
        }
        for (i, (arg, param)) in args.iter().zip(params.iter()).enumerate() {
            self.expect(arg, param, &format!("argument {} of {name}", i + 1))?;
        }
        Ok((*ret).clone())
    }
}

/// `ty` with each type parameter replaced by its type in `with`.
fn replace_params(ty: &Ty, with: &[Ty]) -> Ty {
    match ty {
        Ty::Param(i) => with[*i as usize].clone(),
        Ty::List(item) => Ty::list(replace_params(item, with)),
        Ty::Fn(params, ret) => Ty::func(
            params.iter().map(|p| replace_params(p, with)).collect(),
            replace_params(ret, with),
        ),
        ty => ty.clone(),
    }
}

fn defines(stmt: &StmtKind, name: &str) -> bool {
    match stmt {
        StmtKind::Let(n, ..) => **n == *name,
        StmtKind::Fn(def) => def.name.as_deref() == Some(name),
        _ => false,
    }
}
