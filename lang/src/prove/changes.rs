//! What a call can change, and which objects it can look at, for every
//! function of a program: what the prover knew of those is gone after it.
//!
//! [`crate::purity`] asks a finer question, of a few functions at a time.
//! Here one set for each function does, by the names of fields and the types
//! of lists: a call that sets a `Reader`'s `at` may have set any Reader's.

use super::generic;
use super::linear::{HashMap, HashSet};
use crate::ast::{
    Args, At, Block, Callee, Expr, FnDef, Maker, Node, Stmt, StmtKind, Target, walk, walk_expr, walk_stmt,
    yields,
};
use crate::builtins::{self, Does};
use crate::check::{COLLECTION_CHANGES, Checker, Kind, Recorded, collection, is_self};
use crate::types::{Eff, Ty};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// What some code can change, and what it can look at.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Changes {
    /// Anything: it waits, and other code runs meanwhile.
    pub all: bool,
    /// Fields, each by its class and name.
    pub fields: BTreeSet<(Rc<str>, Rc<str>)>,
    /// Global variables.
    pub globals: BTreeSet<Rc<str>>,
    /// Whether what it gives may come from outside the program, so that it
    /// is not the same each time.
    pub outside: bool,
    /// Whether it reads a global variable.
    pub reads: bool,
    /// The classes with `invariant`s whose objects it uses.
    pub uses: BTreeSet<Rc<str>>,
    /// Whether a resource may end in it, whose `drop` changes what it can.
    pub ends: bool,
}

impl Changes {
    pub fn add(&mut self, other: &Changes) {
        self.all |= other.all;
        self.outside |= other.outside;
        self.ends |= other.ends;
        self.reads |= other.reads;
        self.fields.extend(other.fields.iter().cloned());
        self.globals.extend(other.globals.iter().cloned());
        self.uses.extend(other.uses.iter().cloned());
    }

    /// Whether it changes nothing.
    pub fn none(&self) -> bool {
        !self.all && self.fields.is_empty() && self.globals.is_empty()
    }
}

/// What some code does itself, and what it calls.
#[derive(Debug, Clone, Default)]
pub struct Doing {
    pub own: Changes,
    /// The functions it calls, by global name.
    pub calls: BTreeSet<Rc<str>>,
    /// Whether it calls a function that is a value, or runs the code of an
    /// Iter: which one, nothing here says.
    pub values: bool,
    /// The variables it assigns, or whose list it changes: a function's own,
    /// or a global.
    pub assigned: BTreeSet<Rc<str>>,
    /// The `drop`s of the resources it has: whoever has one of them, some
    /// code that ran made it.
    drops: BTreeSet<Rc<str>>,
}

impl Doing {
    fn add(&mut self, other: &Doing) {
        self.own.add(&other.own);
        self.calls.extend(other.calls.iter().cloned());
        self.values |= other.values;
        self.drops.extend(other.drops.iter().cloned());
    }
}

/// The name that stands for every function that is a value.
const VALUES: &str = "(values)";

pub struct Program<'a> {
    pub checker: &'a Checker,
    pub rec: &'a Recorded,
    pub fns: &'a std::collections::HashMap<Rc<str>, Rc<FnDef>>,
    /// Those of the prelude, whose code comes first.
    prelude: &'a std::collections::HashSet<*const FnDef>,
    /// The names of parameters and variables anywhere in the prelude, and in
    /// the program: a call of one may be of the function in it.
    locals: [HashSet<Rc<str>>; 2],
    by_name: HashMap<Rc<str>, Changes>,
    /// What can change at any time: a resource's `drop` runs wherever it
    /// ends.
    pub any_time: Changes,
    pub nothing: Changes,
    /// What each top-level `let` is.
    pub lets: HashMap<Rc<str>, &'a At<Expr>>,
    /// Where each global gets its value: by the place of its statement.
    defined: HashMap<Rc<str>, usize>,
    /// The types whose rules read a global variable: they can stop being
    /// true with nothing to check them.
    pub unsteady: BTreeSet<Rc<str>>,
    /// Whether it is run by tests, which go on if a top-level `let` failed.
    pub testing: bool,
    /// The first statement at the top level that each function can run in,
    /// for those that run in any.
    runs: HashMap<Rc<str>, usize>,
    /// What code that is not known can change.
    anything: Changes,
}

impl<'a> Program<'a> {
    pub fn new(
        checker: &'a Checker,
        rec: &'a Recorded,
        fns: &'a std::collections::HashMap<Rc<str>, Rc<FnDef>>,
        prelude: &'a std::collections::HashSet<*const FnDef>,
        blocks: &[&'a Block],
        testing: bool,
    ) -> Program<'a> {
        let mut program = Program {
            checker,
            rec,
            fns,
            prelude,
            locals: Default::default(),
            by_name: HashMap::default(),
            any_time: Changes::default(),
            nothing: Changes::default(),
            lets: blocks
                .iter()
                .flat_map(|block| &block.stmts)
                .filter_map(|stmt| match &stmt.kind {
                    StmtKind::Let(name, _, value, crate::ast::Mutable(false)) => Some((name.clone(), value)),
                    _ => None,
                })
                .collect(),
            unsteady: BTreeSet::new(),
            testing,
            defined: HashMap::default(),
            runs: HashMap::default(),
            anything: Changes {
                all: true,
                ..Changes::default()
            },
        };
        program.work_out(blocks);
        program
    }

    pub fn is_prelude(&self, def: &Rc<FnDef>) -> bool {
        self.prelude.contains(&Rc::as_ptr(def))
    }

    /// The function that `name` is, if it is one: `inside` the prelude, one
    /// of its own.
    pub fn function(&self, name: &str, inside: bool) -> Option<&'a Rc<FnDef>> {
        self.fns.get(name).filter(|def| !inside || self.is_prelude(def))
    }

    /// What a call of the function `name` can change.
    pub fn of(&self, name: &str) -> &Changes {
        self.by_name.get(name).unwrap_or(&self.anything)
    }

    /// What a call of a function that is a value can.
    pub fn of_values(&self) -> &Changes {
        self.of(VALUES)
    }

    /// What code that is not known can.
    pub fn anything(&self) -> &Changes {
        &self.anything
    }

    /// What `does` can, with all it calls.
    pub fn of_code(&self, does: &Doing) -> Changes {
        let mut all = does.own.clone();
        does.calls.iter().for_each(|name| all.add(self.of(name)));
        if does.values {
            all.add(self.of_values());
        }
        all
    }

    /// Whether `name` may be a variable, `inside` the prelude or not.
    fn is_local(&self, name: &str, inside: bool) -> bool {
        self.locals[usize::from(!inside)].contains(name)
    }

    /// Note the names of the parameters and variables in `stmts`.
    fn note_locals(&mut self, stmts: &[Stmt], inside: bool) {
        let locals = &mut self.locals[usize::from(!inside)];
        let mut visit = |node: Node<'_>, _| match node {
            Node::Stmt(StmtKind::Fn(def)) | Node::Expr(Expr::Fn(def)) => {
                locals.extend(def.params.iter().map(|param| param.name.clone()));
                locals.extend(def.name.clone());
            }
            Node::Stmt(StmtKind::Let(name, ..)) | Node::Expr(Expr::For(name, ..)) => {
                locals.insert(name.clone());
            }
            Node::Stmt(StmtKind::Unpack(pattern, _)) => locals.extend(pattern.names().into_iter().cloned()),
            Node::Stmt(StmtKind::LetElse(pattern, ..)) => locals.extend(pattern.names().into_iter().cloned()),
            Node::Expr(Expr::WhileLet(pattern, ..)) => locals.extend(pattern.names().into_iter().cloned()),
            Node::Expr(Expr::Match(_, arms, _)) => {
                for arm in arms {
                    locals.extend(arm.pattern.names().into_iter().cloned());
                }
            }
            _ => {}
        };
        stmts.iter().for_each(|stmt| walk_stmt(stmt, true, &mut visit));
    }

    fn work_out(&mut self, blocks: &[&'a Block]) {
        for def in self.fns.values() {
            let inside = self.is_prelude(def);
            self.note_locals(&def.body.stmts, inside);
            let params = def.params.iter().map(|param| param.name.clone());
            self.locals[usize::from(!inside)].extend(params);
        }
        for block in blocks.iter().skip(1) {
            // A top-level function's name is no variable.
            let code = block
                .stmts
                .iter()
                .filter(|stmt| !matches!(stmt.kind, StmtKind::Fn(_)));
            code.for_each(|stmt| self.note_locals(std::slice::from_ref(stmt), false));
        }
        let mut each: BTreeMap<Rc<str>, Doing> = BTreeMap::new();
        let mut values = Doing::default();
        // What the functions made in each, or named, do.
        let mut made: BTreeMap<Rc<str>, Doing> = BTreeMap::new();
        for (name, def) in self.fns {
            let inside = self.is_prelude(def);
            let mut does = self.scan(&def.body, inside);
            if let Some(global) = self.checker.globals().get(name) {
                does.own.ends |= self.takes_resource(&global.scheme.ty);
            }
            let of = made.entry(name.clone()).or_default();
            self.values_in(&def.body.stmts, inside, of);
            values.add(of);
            if matches!(
                &self.checker.globals().get(name).map(|g| &g.scheme.ty),
                Some(Ty::Fn(_, _, Eff::Suspends))
            ) {
                does.own.all = true;
            }
            // One with nothing to prove assumes nothing of them.
            if !self.worth(&def.body) && !def.keeps.get() {
                does.own.uses.clear();
            }
            // Its code runs as its items are asked for.
            if yields(&def.body) {
                values.calls.insert(name.clone());
            }
            each.insert(name.clone(), does);
        }
        for (i, block) in blocks.iter().enumerate() {
            self.values_in(&block.stmts, i == 0, &mut values);
        }
        each.insert(VALUES.into(), values);
        let mut now: HashMap<Rc<str>, Changes> = each
            .iter()
            .map(|(name, does)| (name.clone(), does.own.clone()))
            .collect();
        // Whether what each can change was found to be more, last time.
        let mut grew: HashSet<&str> = each.keys().map(|name| &**name).collect();
        while !grew.is_empty() {
            let mut next: HashSet<&str> = HashSet::default();
            for (name, does) in &each {
                let mut all: Option<Changes> = None;
                let values = does.values.then_some(VALUES);
                for callee in does.calls.iter().map(|callee| &**callee).chain(values) {
                    let more = match now.get(callee) {
                        Some(_) if !grew.contains(callee) => continue,
                        Some(more) => more,
                        None => &self.anything,
                    };
                    all.get_or_insert_with(|| now[name].clone()).add(more);
                }
                if let Some(all) = all
                    && all != now[name]
                {
                    now.insert(name.clone(), all);
                    next.insert(name);
                }
            }
            grew = next;
        }
        for (name, changes) in &now {
            // A Stream's drop ends its writer, where it waits: what that
            // had drops, as these do.
            if name.ends_with(".drop") && &**name != "Stream.drop" {
                self.any_time.add(changes);
            }
        }
        for changes in now.values_mut() {
            if changes.ends {
                changes.add(&self.any_time);
            }
        }
        self.by_name = now;
        self.unsteady = (self.checker.types().iter())
            .filter(|(_, info)| {
                let rules = info.rules.as_ref();
                rules.is_some_and(|rules| self.of_code(&self.scan(&rules.body, false)).reads)
            })
            .map(|(name, _)| name.clone())
            .collect();
        self.order(blocks, &each, &made);
    }

    /// Find where each global gets its value, and which functions can run
    /// before that.
    fn order(
        &mut self,
        blocks: &[&'a Block],
        each: &BTreeMap<Rc<str>, Doing>,
        made: &BTreeMap<Rc<str>, Doing>,
    ) {
        for (i, stmt) in blocks.iter().flat_map(|block| &block.stmts).enumerate() {
            let mut does = Doing::default();
            match &stmt.kind {
                StmtKind::Type(_)
                | StmtKind::Trait(_)
                | StmtKind::Impl(_)
                | StmtKind::Fn(_)
                | StmtKind::Test(..) => {
                    continue;
                }
                StmtKind::Let(name, _, value, _) => {
                    self.scan_expr(value, false, &mut does);
                    self.defined.insert(name.clone(), i);
                }
                kind => {
                    if let StmtKind::Unpack(pattern, _) = kind {
                        let names = pattern.names().into_iter().cloned();
                        self.defined.extend(names.map(|name| (name, i)));
                    }
                    walk_stmt(stmt, false, &mut |node, _| {
                        self.scan_node(&node, false, &mut does)
                    });
                }
            }
            // A function that is a value runs only if something that ran
            // made it one.
            self.values_in(std::slice::from_ref(stmt), false, &mut does);
            if does.calls.is_empty() && does.drops.is_empty() && !does.own.all {
                continue;
            }
            let mut waits = does.own.all;
            let mut next: Vec<Rc<str>> = does.calls.into_iter().chain(does.drops).collect();
            while let Some(name) = next.pop() {
                if self.runs.contains_key(&name) {
                    continue;
                }
                self.runs.insert(name.clone(), i);
                for does in [each.get(&name), made.get(&name)].into_iter().flatten() {
                    waits |= does.own.all;
                    next.extend(does.calls.iter().chain(&does.drops).cloned());
                }
            }
            // Anything can run while it waits.
            if waits {
                for name in each.keys() {
                    self.runs.entry(name.clone()).or_insert(i);
                }
            }
        }
    }

    /// Whether the global `name` is sure to have its value while the
    /// statement at the place `during`, or a later one, runs.
    pub fn has_value(&self, name: &str, during: usize) -> bool {
        self.defined.get(name).is_some_and(|at| *at < during)
    }

    /// The first statement at the top level that the function `name` can run
    /// in: past them all, if it runs in none.
    pub fn first_run(&self, name: &str) -> usize {
        self.runs.get(name).copied().unwrap_or(usize::MAX)
    }

    /// Add what the functions made in `stmts` do, and those it uses as
    /// values: any call of a value may be of one of them. `inside` says
    /// whether this is the prelude's code.
    fn values_in<'s>(&self, stmts: &'s [Stmt], inside: bool, values: &mut Doing) {
        let mut inner: Vec<&'s FnDef> = Vec::new();
        let mut callees: HashSet<*const Expr> = HashSet::default();
        let mut named: Vec<(*const Expr, Rc<str>)> = Vec::new();
        let mut visit = |node: Node<'s>, _| match node {
            Node::Expr(Expr::Fn(def)) => inner.push(def),
            // The program's own functions are statements too.
            Node::Stmt(StmtKind::Fn(def)) if def.name.as_ref().is_none_or(|n| !self.is_global(n, def)) => {
                inner.push(def);
            }
            Node::Expr(Expr::Call(callee, ..)) => {
                callees.insert(&callee.node);
            }
            Node::Expr(e @ Expr::Var(name)) if self.function(name, inside).is_some() => {
                named.push((e, name.clone()));
            }
            _ => {}
        };
        stmts.iter().for_each(|stmt| walk_stmt(stmt, true, &mut visit));
        for def in inner {
            let does = self.scan(&def.body, inside);
            if let Some(ty) = self.rec.fns.get(&(def as *const FnDef)) {
                values.own.all |= matches!(ty, Ty::Fn(_, _, Eff::Suspends));
                values.own.ends |= self.takes_resource(ty);
            }
            values.own.add(&does.own);
            values.calls.extend(does.calls);
            values.drops.extend(does.drops);
        }
        values.calls.extend(
            named
                .into_iter()
                .filter(|(at, _)| !callees.contains(at))
                .map(|(_, name)| name),
        );
    }

    /// Whether a `ty` is dropped when its owner is done with it. A type
    /// parameter may be.
    fn is_ended(&self, ty: &Ty) -> bool {
        generic(ty) || self.checker.affine(ty)
    }

    /// Whether functions of the type `ty` take something that is.
    fn takes_resource(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Fn(params, ..) if params.iter().any(|ty| self.is_ended(ty)))
    }

    /// Whether a resource may end in the code of `def` or what that makes,
    /// not counting what it calls: `ty` is its type.
    pub fn ends_in(&self, def: &FnDef, ty: Option<&Ty>) -> bool {
        let mut ends = ty.is_some_and(|ty| self.takes_resource(ty));
        walk(&def.body, true, &mut |node, _| {
            if let Node::Expr(e) = node {
                ends |= self.ty(e).is_some_and(|ty| self.is_ended(ty));
            }
        });
        ends
    }

    fn is_global(&self, name: &str, def: &FnDef) -> bool {
        self.fns
            .get(name)
            .is_some_and(|known| std::ptr::eq(&raw const **known, def))
    }

    /// What `block` does, but for the functions made in it. `inside` says
    /// whether it is the prelude's.
    pub fn scan(&self, block: &Block, inside: bool) -> Doing {
        let mut does = Doing::default();
        walk(block, false, &mut |node, _| {
            self.scan_node(&node, inside, &mut does)
        });
        does
    }

    /// The variables that `block` assigns or changes, and the functions made
    /// in it.
    pub fn assigned(&self, block: &Block, inside: bool) -> BTreeSet<Rc<str>> {
        let mut does = Doing::default();
        walk(block, true, &mut |node, _| {
            self.scan_node(&node, inside, &mut does)
        });
        does.assigned
    }

    pub fn scan_expr(&self, expr: &At<Expr>, inside: bool, does: &mut Doing) {
        walk_expr(expr, false, &mut |node, _| self.scan_node(&node, inside, does));
    }

    fn ty(&self, expr: &Expr) -> Option<&Ty> {
        self.rec.exprs.get(&(expr as *const Expr))
    }

    fn scan_node(&self, node: &Node<'_>, inside: bool, does: &mut Doing) {
        match node {
            Node::Stmt(StmtKind::Assign(target, op, _)) => match target {
                Target::Var(name) => self.sets_var(name, does),
                Target::Field(base, field) => self.sets_field(base, field, does),
                Target::Index(list, _) => {
                    self.sets(list, does);
                    if self
                        .ty(list)
                        .is_none_or(|ty| collection(ty).is_some_and(|_| !is_list(ty)))
                    {
                        does.calls.insert("Map.insert".into());
                        if op.is_some() {
                            does.calls.insert("Map.at".into());
                        }
                    }
                }
            },
            Node::Expr(e) => {
                does.own.reads |= matches!(e, Expr::Var(name) if self.is_var(name));
                does.own.ends |= self.ty(e).is_some_and(|ty| self.is_ended(ty));
                if let Some(Ty::Named(name, _)) = self.ty(e) {
                    if self
                        .checker
                        .types()
                        .get(name)
                        .is_some_and(|info| info.class && info.rules.is_some())
                    {
                        does.own.uses.insert(name.clone());
                    }
                    let drop = format!("{name}.drop");
                    if self.fns.contains_key(&*drop) {
                        does.drops.insert(drop.into());
                    }
                }
                self.scan_call(e, inside, does);
            }
            Node::Stmt(_) => {}
        }
    }

    fn is_var(&self, name: &str) -> bool {
        self.checker
            .globals()
            .get(name)
            .is_some_and(|global| global.kind == Kind::Var)
    }

    fn sets_var(&self, name: &Rc<str>, does: &mut Doing) {
        does.assigned.insert(name.clone());
        if self.is_var(name) {
            does.own.globals.insert(name.clone());
        }
    }

    /// The list at `place` changes there. One that a call gives is in no
    /// place.
    fn sets(&self, place: &Expr, does: &mut Doing) {
        match place {
            Expr::Var(name) => self.sets_var(name, does),
            Expr::Field(base, field) => match self.ty(base) {
                Some(Ty::Named(name, _)) if !self.is_class(name) => self.sets(base, does),
                Some(Ty::Tuple(_)) => self.sets(base, does),
                _ => self.sets_field(base, field, does),
            },
            Expr::Index(base, _) => self.sets(base, does),
            _ => {}
        }
    }

    pub fn is_class(&self, name: &str) -> bool {
        self.checker.types().get(name).is_some_and(|info| info.class)
    }

    fn sets_field(&self, base: &Expr, field: &Rc<str>, does: &mut Doing) {
        match self.ty(base) {
            Some(Ty::Named(class, _)) => {
                does.own.fields.insert((class.clone(), field.clone()));
            }
            _ => does.own.all = true,
        }
    }

    fn scan_call(&self, e: &Expr, inside: bool, does: &mut Doing) {
        match e {
            // It runs the code that makes the items.
            Expr::For(_, iter, ..)
                if !self
                    .ty(iter)
                    .is_some_and(|ty| is_list(ty) || matches!(ty, Ty::Str | Ty::Range)) =>
            {
                does.values = true;
            }
            // Whether it waits is in the type of the function it is in. If
            // that depends on what it calls, that is a value.
            Expr::Await(_) => does.values = true,
            Expr::Call(callee, args, made) => {
                if let Some(name) = &*made.borrow() {
                    does.calls.insert(name.clone());
                    self.sets_lent(name, args, does);
                    return;
                }
                match &callee.node {
                    Expr::Case(_) => {}
                    Expr::Var(name) if self.is_local(name, inside) => {
                        does.values = true;
                        // Or it is not, where that has no such variable.
                        if self.function(name, inside).is_some() {
                            does.calls.insert(name.clone());
                        } else if let Some(builtin) = builtins::find(name) {
                            self.scan_builtin(builtin.effect, args.given.first().map(|a| &a.node), does);
                        }
                    }
                    Expr::Var(name) if self.function(name, inside).is_some() => {
                        does.calls.insert(name.clone());
                    }
                    Expr::Var(name) if builtins::is_place_form(name, args.given.len()) => {
                        self.sets(&args.given[0], does);
                    }
                    Expr::Var(name) if &**name == crate::module::HOST => does.own.outside = true,
                    Expr::Var(name) => match builtins::find(name) {
                        Some(builtin) => {
                            self.scan_builtin(builtin.effect, args.given.first().map(|a| &a.node), does)
                        }
                        None => does.values = true,
                    },
                    _ => does.values = true,
                }
            }
            Expr::Method(base, name, args, callee) => match &*callee.borrow() {
                Callee::Builtin => match builtins::find(name) {
                    Some(builtin) => self.scan_builtin(builtin.effect, Some(base), does),
                    None => does.values = true,
                },
                Callee::Method(f) | Callee::Static(f) => {
                    does.calls.insert(f.clone());
                    if COLLECTION_CHANGES.contains(&&**f) {
                        self.sets(base, does);
                    }
                    self.sets_lent(f, args, does);
                }
                Callee::Trait(f) => {
                    let method = f.rsplit_once('.').map_or(&**f, |(_, m)| m);
                    does.calls.extend(self.checker.trait_methods_named(method));
                }
            },
            _ => {}
        }
    }

    fn scan_builtin(&self, effect: Does, first: Option<&Expr>, does: &mut Doing) {
        match effect {
            Does::Nothing | Does::Prints => {}
            Does::Runs => does.values = true,
            Does::Waits => does.own.all = true,
            Does::Changes => {
                if let Some(list) = first {
                    self.sets(list, does);
                }
            }
        }
    }

    /// The function `name` changes the Bytes it is lent as `args`, if any: a
    /// layout's `write_to` does.
    fn sets_lent(&self, name: &str, args: &Args, does: &mut Doing) {
        let Some(def) = self.fns.get(name) else { return };
        let own = def.params.len().saturating_sub(args.all().len());
        for (param, arg) in def.params[own..].iter().zip(args.all()) {
            if param.changes {
                self.sets(arg, does);
            }
        }
    }

    /// Whether code has anything to prove: a contract, a call of a function
    /// that has one, or something made that has rules.
    pub fn worth(&self, block: &Block) -> bool {
        let mut worth = false;
        let mut asks = |name: &str| {
            worth |= self
                .fns
                .get(name)
                .is_some_and(|def| !super::before_code(def).is_empty());
        };
        let mut more = false;
        walk(block, true, &mut |node, _| match node {
            Node::Stmt(StmtKind::Contract(_)) => more = true,
            Node::Stmt(StmtKind::Assign(Target::Field(base, _), ..)) => {
                more |= matches!(self.ty(base).cloned().unwrap_or(Ty::Nil), Ty::Named(name, _) if self.has_rules(&name));
            }
            Node::Expr(Expr::Record(Maker::Record(name), ..)) => more |= self.has_rules(name),
            Node::Expr(Expr::Call(callee, _, made)) => match (&*made.borrow(), &callee.node) {
                (Some(name), _) | (None, Expr::Var(name)) => asks(name),
                _ => {}
            },
            Node::Expr(Expr::Method(base, _, _, callee)) => {
                // It may change an object it is in a method of.
                more |= matches!(self.ty(base).cloned().unwrap_or(Ty::Nil), Ty::Named(name, _)
                    if self.has_rules(&name) && self.checker.types()[&name].class);
                if let Callee::Method(name) | Callee::Static(name) = &*callee.borrow() {
                    asks(name);
                }
            }
            _ => {}
        });
        worth || more
    }

    /// Whether an `invariant` of the type `name` may say something of its
    /// field `field`.
    pub fn is_ruled(&self, name: &str, field: &str) -> bool {
        let Some(rules) = self
            .checker
            .types()
            .get(name)
            .and_then(|info| info.rules.as_ref())
        else {
            return false;
        };
        crate::rules::rules(rules).any(|rule| {
            // Each `self` that is not in a `self.field` may be all of it.
            let (mut whole, mut ruled) = (0, false);
            walk_expr(&rule.condition, true, &mut |node, _| match node {
                Node::Expr(Expr::Field(base, name)) if is_self(base) => {
                    whole -= 1;
                    ruled |= **name == *field;
                }
                Node::Expr(expr) if is_self(expr) => whole += 1,
                _ => {}
            });
            ruled || whole > 0
        })
    }

    fn has_rules(&self, name: &str) -> bool {
        self.checker
            .types()
            .get(name)
            .is_some_and(|info| info.rules.is_some())
    }
}

/// Whether it is a list, or Bytes.
pub fn is_list(ty: &Ty) -> bool {
    matches!(ty, Ty::List(_) | Ty::Bytes)
}

/// Whether it is one of the values that have a length: a list, Bytes, a Map
/// or a Set.
pub fn is_counted(ty: &Ty) -> bool {
    collection(ty).is_some()
}
