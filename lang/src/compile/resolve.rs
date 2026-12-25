//! Which local variables live in a box: a small GC struct that closures
//! share, instead of a WebAssembly local.
//!
//! A closure copies the values it captures when it is made, which is right
//! for a name that never changes. A variable (`var`) that a closure
//! captures goes in a box, so that the closure and its maker see the same
//! one. So does any name a named local function captures, and the
//! function's own name: named functions are made when their block starts
//! (so they can call each other and themselves), before the block's names
//! have their values.

use crate::ast::{Block, Expr, FnDef, LOOP_STREAM, Pattern, Piece, Stmt, StmtKind, Target};
use std::collections::HashSet;
use std::rc::Rc;

/// A place a name is defined, by the address of its syntax: a parameter,
/// a `let` or `var` statement, a named function, a `for` loop or a pattern.
pub fn key<T>(site: &T) -> usize {
    site as *const T as usize
}

struct Binding {
    name: Rc<str>,
    key: usize,
    /// The function nesting level it belongs to.
    level: usize,
    boxable: bool,
}

#[derive(Default)]
struct Resolver {
    scopes: Vec<Vec<Binding>>,
    /// For each function level, whether it is a named local function.
    named: Vec<bool>,
    boxed: HashSet<usize>,
}

/// The binding sites in `fns` (top-level functions) and `main` (the
/// program's top-level statements) that need boxes.
pub fn boxed<'a>(fns: impl IntoIterator<Item = &'a FnDef>, main: &[&Block]) -> HashSet<usize> {
    let mut r = Resolver::default();
    for def in fns {
        r.function(def, false);
    }
    for block in main {
        // The top level's names are globals: only its blocks' are local.
        r.named.push(false);
        for stmt in &block.stmts {
            r.stmt_top(stmt);
        }
        r.named.pop();
    }
    r.boxed
}

impl Resolver {
    fn level(&self) -> usize {
        self.named.len()
    }

    fn bind(&mut self, name: &Rc<str>, key: usize, boxable: bool) {
        let level = self.level();
        if let Some(scope) = self.scopes.last_mut() {
            scope.push(Binding {
                name: name.clone(),
                key,
                level,
                boxable,
            });
        }
    }

    /// A use of `name`: if it is a local of an enclosing function, it is
    /// captured.
    fn use_name(&mut self, name: &str) {
        let level = self.level();
        let Some(binding) = self
            .scopes
            .iter()
            .rev()
            .flat_map(|s| s.iter().rev())
            .find(|b| *b.name == *name)
        else {
            return;
        };
        if binding.level < level {
            let by_named = self.named[binding.level..level].iter().any(|n| *n);
            if binding.boxable || by_named {
                self.boxed.insert(binding.key);
            }
        }
    }

    fn function(&mut self, def: &FnDef, named: bool) {
        self.named.push(named);
        self.scopes.push(Vec::new());
        for param in &def.params {
            self.bind(&param.name, key(param), false);
        }
        self.block_in_scope(&def.body);
        self.scopes.pop();
        self.named.pop();
    }

    fn block(&mut self, block: &Block) {
        self.scopes.push(Vec::new());
        self.block_in_scope(block);
        self.scopes.pop();
    }

    fn block_in_scope(&mut self, block: &Block) {
        // Named functions are defined for the whole block.
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                let name = def.name.as_ref().expect("named");
                self.bind(name, key(&**def), true);
            }
        }
        for stmt in &block.stmts {
            self.stmt(stmt);
        }
    }

    /// A top-level statement: what it defines is global.
    fn stmt_top(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Fn(_) | StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) => {}
            StmtKind::Let(_, _, value, _) | StmtKind::Unpack(_, value) => self.expr(value),
            _ => self.stmt(stmt),
        }
    }

    fn stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let(name, _, value, mutable) => {
                self.expr(value);
                self.bind(name, key(&stmt.kind), mutable.0);
            }
            StmtKind::Unpack(pattern, value) => {
                self.expr(value);
                self.pattern(pattern);
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                self.expr(value);
                self.block(otherwise);
                self.pattern(pattern);
            }
            StmtKind::Fn(def) => self.function(def, true),
            StmtKind::Type(_)
            | StmtKind::Trait(_)
            | StmtKind::Impl(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::ToElse => {}
            StmtKind::Yield(value) => self.expr(value),
            StmtKind::Assign(target, _, value) => {
                match target {
                    Target::Var(name) => self.use_name(name),
                    Target::Index(list, index) => {
                        self.expr(list);
                        self.expr(index);
                    }
                    Target::Field(object, _) => self.expr(object),
                }
                self.expr(value);
            }
            StmtKind::Return(value) => {
                if let Some(value) = value {
                    self.expr(value);
                }
            }
            StmtKind::Expr(e) | StmtKind::Test(_, e) => self.expr(e),
            StmtKind::Contract(contract) => {
                self.expr(&contract.condition);
                contract.shown.iter().for_each(|(_, e)| self.expr(e));
            }
        }
    }

    fn pattern(&mut self, pattern: &Pattern) {
        match pattern {
            Pattern::Bind(name) => self.bind(name, key(pattern), false),
            Pattern::Case(_, Some(inner)) => self.pattern(inner),
            Pattern::Tuple(parts) => parts.iter().for_each(|p| self.pattern(p)),
            // Its first pattern stands for all: they name the same things.
            Pattern::Or(either) => self.pattern(&either[0]),
            Pattern::Fields(p) => p.fields.iter().for_each(|(_, p)| self.pattern(p)),
            _ => {}
        }
    }

    fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Nil
            | Expr::Bool(_)
            | Expr::Int(..)
            | Expr::Float(_)
            | Expr::Char(..)
            | Expr::Str(_)
            | Expr::Case(_) => {}
            Expr::Var(name) => self.use_name(name),
            Expr::List(items, _) | Expr::Tuple(items) => items.iter().for_each(|e| self.expr(e)),
            Expr::Unary(_, e) | Expr::Await(e) | Expr::Start(e) | Expr::Field(e, _) | Expr::Try(e) => {
                self.expr(e)
            }
            Expr::Binary(_, a, b)
            | Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Range(a, b)
            | Expr::Index(a, b)
            | Expr::IfAll(a, b) => {
                self.expr(a);
                self.expr(b);
            }
            Expr::Call(callee, args, _) => {
                self.expr(callee);
                args.given.iter().for_each(|e| self.expr(e));
            }
            Expr::Method(receiver, _, args, _) => {
                self.expr(receiver);
                args.given.iter().for_each(|e| self.expr(e));
            }
            Expr::Block(block) | Expr::Body(block) => self.block(block),
            Expr::If(cond, then, otherwise) => {
                self.expr(cond);
                self.block(then);
                if let Some(otherwise) = otherwise {
                    self.expr(otherwise);
                }
            }
            Expr::While(cond, body) => {
                self.expr(cond);
                self.block(body);
            }
            Expr::WhileLet(pattern, value, body) => {
                self.expr(value);
                self.scopes.push(Vec::new());
                self.pattern(pattern);
                self.block(body);
                self.scopes.pop();
            }
            Expr::For(name, iter, body, stream) => {
                self.expr(iter);
                self.scopes.push(Vec::new());
                if let Some(stream) = stream {
                    self.bind(&LOOP_STREAM.into(), key(expr), false);
                    self.expr(stream);
                    self.scopes.pop();
                    return;
                }
                self.bind(name, key(expr), false);
                self.block(body);
                self.scopes.pop();
            }
            Expr::Fn(def) => self.function(def, false),
            Expr::Interp(pieces) => {
                for piece in pieces {
                    if let Piece::Code(e) = piece {
                        self.expr(e);
                    }
                }
            }
            Expr::Record(_, fields, base, _) => {
                fields.iter().for_each(|(_, e)| self.expr(e));
                if let Some(base) = base {
                    self.expr(base);
                }
            }
            Expr::Match(subject, arms, _) => {
                self.expr(subject);
                for arm in arms {
                    self.scopes.push(Vec::new());
                    self.pattern(&arm.pattern);
                    if let Some(guard) = &arm.guard {
                        self.expr(guard);
                    }
                    self.expr(&arm.body);
                    self.scopes.pop();
                }
            }
        }
    }
}

/// The names `def`'s body uses that it does not define itself: what a
/// closure of it may capture (a superset; the compiler keeps those that
/// are locals where the closure is made).
pub fn free_names(def: &FnDef) -> Vec<Rc<str>> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |name: &Rc<str>| {
        if seen.insert(name.clone()) {
            names.push(name.clone());
        }
    };
    walk_block(&def.body, &mut add);
    let params: HashSet<&str> = def.params.iter().map(|p| &*p.name).collect();
    names.retain(|n| !params.contains(&**n));
    names
}

fn walk_block(block: &Block, add: &mut impl FnMut(&Rc<str>)) {
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Let(_, _, value, _) | StmtKind::Unpack(_, value) => walk(value, add),
            StmtKind::LetElse(_, value, otherwise) => {
                walk(value, add);
                walk_block(otherwise, add);
            }
            StmtKind::Fn(def) => walk_block(&def.body, add),
            StmtKind::Assign(target, _, value) => {
                match target {
                    Target::Var(name) => add(name),
                    Target::Index(list, index) => {
                        walk(list, add);
                        walk(index, add);
                    }
                    Target::Field(object, _) => walk(object, add),
                }
                walk(value, add);
            }
            StmtKind::Return(Some(value)) | StmtKind::Expr(value) => walk(value, add),
            StmtKind::Contract(contract) => walk(&contract.condition, add),
            _ => {}
        }
    }
}

fn walk(expr: &Expr, add: &mut impl FnMut(&Rc<str>)) {
    match expr {
        Expr::Var(name) => add(name),
        Expr::List(items, _) | Expr::Tuple(items) => items.iter().for_each(|e| walk(e, add)),
        Expr::Unary(_, e) | Expr::Await(e) | Expr::Start(e) | Expr::Field(e, _) | Expr::Try(e) => {
            walk(e, add)
        }
        Expr::Binary(_, a, b)
        | Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Range(a, b)
        | Expr::Index(a, b)
        | Expr::IfAll(a, b) => {
            walk(a, add);
            walk(b, add);
        }
        Expr::Call(callee, args, _) => {
            walk(callee, add);
            args.given.iter().for_each(|e| walk(e, add));
        }
        Expr::Method(receiver, _, args, _) => {
            walk(receiver, add);
            args.given.iter().for_each(|e| walk(e, add));
        }
        Expr::Block(block) | Expr::Body(block) => walk_block(block, add),
        Expr::If(cond, then, otherwise) => {
            walk(cond, add);
            walk_block(then, add);
            if let Some(otherwise) = otherwise {
                walk(otherwise, add);
            }
        }
        Expr::While(cond, body) | Expr::WhileLet(_, cond, body) => {
            walk(cond, add);
            walk_block(body, add);
        }
        Expr::For(_, iter, body, stream) => {
            walk(iter, add);
            match stream {
                Some(stream) => walk(stream, add),
                None => walk_block(body, add),
            }
        }
        Expr::Fn(def) => walk_block(&def.body, add),
        Expr::Interp(pieces) => {
            for piece in pieces {
                if let Piece::Code(e) = piece {
                    walk(e, add);
                }
            }
        }
        Expr::Record(_, fields, base, _) => {
            fields.iter().for_each(|(_, e)| walk(e, add));
            if let Some(base) = base {
                walk(base, add);
            }
        }
        Expr::Match(subject, arms, _) => {
            walk(subject, add);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    walk(guard, add);
                }
                walk(&arm.body, add);
            }
        }
        Expr::Nil
        | Expr::Bool(_)
        | Expr::Int(..)
        | Expr::Float(_)
        | Expr::Char(..)
        | Expr::Str(_)
        | Expr::Case(_) => {}
    }
}
