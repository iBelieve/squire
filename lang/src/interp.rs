//! The interpreter: walks the checked syntax tree.
//!
//! The checker has ruled out type errors, so what can still go wrong here
//! is what types cannot see: an index out of range, an Int overflowing,
//! dividing by zero. Those stop the program with an error. So do running
//! too long and nesting too deep, which keep the REPL responsive and its
//! stack bounded.

use crate::ast::{BinOp, Block, Callee, Expr, FnDef, Pattern, Piece, Stmt, StmtKind, Target, TypeBody, UnOp};
use crate::builtins;
use crate::check::built_in_case;
use crate::types::Width;
use crate::value::{Closure, Held, Object, Record, Value, equal};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// How many steps one input may take before it is stopped.
pub const MAX_STEPS: u64 = 10_000_000;

/// How deeply evaluation may nest (expressions within expressions, calls
/// within calls), so the interpreter stays within its stack: a Squire call
/// takes 3 to 5 levels. The tightest stack is not the component's own
/// (`STACK_SIZE`) but Wasmtime's limit on the native stack that WebAssembly
/// frames take (512 KiB by default), with Winch's big frames: under QEMU,
/// 1,500 levels fit and 2,000 did not.
pub const MAX_DEPTH: u32 = 1_000;

/// The most output one input may print, in bytes.
pub const MAX_OUTPUT: usize = 64 * 1024;

/// The longest list or string a program may build.
pub const MAX_LEN: usize = 1 << 20;

/// How many items copied or bytes scanned count as one step.
const WORK_PER_STEP: usize = 16;

/// Local variables: a scope and the scopes around it.
pub type Env = Rc<Scope>;

pub struct Scope {
    vars: RefCell<Vec<(Rc<str>, Value)>>,
    parent: Option<Env>,
}

impl Scope {
    fn new(parent: Option<Env>) -> Env {
        Rc::new(Scope {
            vars: RefCell::new(Vec::new()),
            parent,
        })
    }

    fn define(&self, name: &Rc<str>, value: Value) {
        let mut vars = self.vars.borrow_mut();
        match vars.iter_mut().find(|(n, _)| n == name) {
            Some((_, slot)) => *slot = value,
            None => vars.push((name.clone(), value)),
        }
    }
}

/// Why a program stopped.
#[derive(Debug)]
pub struct Error {
    pub message: String,
    /// The line it stopped on, in the source of the function it was in.
    pub line: u32,
    /// Where it was: the functions it was in, innermost first, with lines.
    pub frames: Vec<String>,
}

impl Error {
    /// The error as the REPL shows it.
    pub fn report(&self, multiline: bool) -> String {
        let mut text = format!("error: {}", self.message);
        if !self.frames.is_empty() {
            text.push_str(&format!(" (in {}", self.frames.join(", called from ")));
            if multiline {
                text.push_str(&format!(", called from line {}", self.line));
            }
            text.push(')');
        } else if multiline {
            text.push_str(&format!(" (line {})", self.line));
        }
        text
    }
}

/// How evaluation leaves an expression early.
pub enum Flow {
    Error(Box<Error>),
    Return(Value),
    Break,
    Continue,
}

type Eval = Result<Value, Flow>;

/// What the interpreter needs of records, enums and traits: the order of
/// each record's fields, the enum each case belongs to, and the traits'
/// default methods.
#[derive(Clone, Default)]
pub struct Types {
    records: HashMap<Rc<str>, Rc<[Rc<str>]>>,
    /// The records above that are classes.
    classes: HashSet<Rc<str>>,
    cases: HashMap<Rc<str>, Rc<str>>,
    traits: HashMap<Rc<str>, TraitDefaults>,
}

/// A trait's default methods, and the types that use them.
#[derive(Clone, Default)]
struct TraitDefaults {
    /// Each default method, by its name.
    methods: HashMap<Rc<str>, Rc<FnDef>>,
    /// For each type with the trait, the defaults it uses.
    users: HashMap<Rc<str>, Vec<Rc<str>>>,
    /// For each type with the trait, every method its impl gave it.
    impls: HashMap<Rc<str>, Vec<Rc<str>>>,
}

pub struct Interp {
    pub globals: HashMap<Rc<str>, Value>,
    pub types: Types,
    /// What the program printed, a line each.
    pub output: Vec<String>,
    output_bytes: usize,
    steps: u64,
    pub max_steps: u64,
    depth: u32,
    line: u32,
    /// Where a module's imports go (see [`crate::module`]): the import's
    /// index and its arguments, to its result.
    pub host: Option<Rc<HostFn>>,
    /// Where printed lines go, if not to [`output`](Self::output): a
    /// module's console. Then there is no limit on output.
    pub print_to: Option<Rc<PrintFn>>,
}

/// A module's way out: see [`Interp::host`].
pub type HostFn = dyn Fn(u32, Vec<Value>) -> Result<Value, String>;

/// Where a module's printed lines go: see [`Interp::print_to`].
pub type PrintFn = dyn Fn(&str);

impl Default for Interp {
    fn default() -> Interp {
        Interp {
            globals: HashMap::new(),
            types: Types::default(),
            output: Vec::new(),
            output_bytes: 0,
            steps: 0,
            max_steps: MAX_STEPS,
            depth: 0,
            line: 1,
            host: None,
            print_to: None,
        }
    }
}

impl Interp {
    /// Start an input: a fresh step count and output.
    pub fn start(&mut self) {
        self.steps = 0;
        self.depth = 0;
        self.output.clear();
        self.output_bytes = 0;
    }

    /// Define a top-level program's functions, before any of it runs.
    pub fn hoist_globals(&mut self, program: &Block) {
        for stmt in &program.stmts {
            let StmtKind::Type(def) = &stmt.kind else {
                continue;
            };
            match &def.body {
                TypeBody::Record(fields) => {
                    let names = fields.iter().map(|(f, _)| f.clone()).collect();
                    self.types.records.insert(def.name.clone(), names);
                    self.types.classes.remove(&def.name);
                }
                TypeBody::Class(fields) => {
                    let names = fields.iter().map(|(f, ..)| f.clone()).collect();
                    self.types.records.insert(def.name.clone(), names);
                    self.types.classes.insert(def.name.clone());
                }
                TypeBody::Enum(cases) => {
                    for (case, _) in cases {
                        self.types.cases.insert(case.clone(), def.name.clone());
                    }
                }
            }
        }
        // Traits before impls, which take their defaults. A trait defined
        // again gives its new defaults to the types that use them.
        for stmt in &program.stmts {
            if let StmtKind::Trait(def) = &stmt.kind {
                let entry = self.types.traits.entry(def.name.clone()).or_default();
                entry.methods = def
                    .methods
                    .iter()
                    .filter(|m| m.default)
                    .map(|m| (Rc::from(m.def.method_name()), m.def.clone()))
                    .collect();
                for (key, methods) in &entry.users {
                    for method in methods {
                        if let Some(def) = entry.methods.get(method) {
                            self.globals
                                .insert(format!("{key}.{method}").into(), closure(def, None));
                        }
                    }
                }
            }
        }
        // An impl defined again first loses the methods it gave its type:
        // its trait may have dropped some.
        for stmt in &program.stmts {
            if let StmtKind::Impl(def) = &stmt.kind {
                let entry = self.types.traits.entry(def.trait_name.clone()).or_default();
                for method in entry.impls.remove(&def.target).unwrap_or_default() {
                    self.globals.remove(&*format!("{}.{method}", def.target));
                }
                entry.impls.insert(
                    def.target.clone(),
                    def.methods.iter().map(|m| m.method_name().into()).collect(),
                );
                for method in &def.methods {
                    let name = method.name.clone().expect("named");
                    self.globals.insert(name, closure(method, None));
                }
                let entry = self.types.traits.entry(def.trait_name.clone()).or_default();
                let inherited: Vec<Rc<str>> = entry
                    .methods
                    .keys()
                    .filter(|m| !def.methods.iter().any(|d| d.method_name() == &***m))
                    .cloned()
                    .collect();
                for method in &inherited {
                    let name: Rc<str> = format!("{}.{method}", def.target).into();
                    self.globals.insert(name, closure(&entry.methods[method], None));
                }
                entry
                    .impls
                    .get_mut(&def.target)
                    .expect("inserted")
                    .extend(inherited.iter().cloned());
                entry.users.insert(def.target.clone(), inherited);
            }
        }
        for stmt in &program.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                let name = def.name.clone().expect("named");
                self.globals.insert(name, closure(def, None));
            }
        }
    }

    /// The name a value's type's methods go under, as the checker's
    /// [`type_key`](crate::check::type_key): `Point`, `List`, `Option`.
    fn type_key(&self, value: &Value) -> Option<Rc<str>> {
        Some(match value {
            Value::Nil => "Nil".into(),
            Value::Bool(_) => "Bool".into(),
            Value::Int(_) => "Int".into(),
            Value::Sized(width, _) => width.name().into(),
            Value::Float(_) => "Float".into(),
            Value::Str(_) => "Str".into(),
            Value::Bytes(_) => "Bytes".into(),
            Value::List(_) => "List".into(),
            Value::Range(..) => "Range".into(),
            Value::Record(record) => record.name.clone(),
            Value::Object(object) => object.name.clone(),
            Value::Case(case, _) => match built_in_case(case) {
                Some(owner) => owner.into(),
                None => self.types.cases.get(case)?.clone(),
            },
            Value::Fn(_) => return None,
        })
    }

    fn is_case(&self, name: &str) -> bool {
        built_in_case(name).is_some() || self.types.cases.contains_key(name)
    }

    /// Run one top-level statement, for its value.
    pub fn run_top(&mut self, stmt: &Stmt) -> Result<Value, Box<Error>> {
        match self.stmt(stmt, None) {
            Ok(value) => Ok(value),
            Err(Flow::Error(e)) => Err(e),
            Err(Flow::Return(_) | Flow::Break | Flow::Continue) => {
                Err(self.error("return, break or continue outside where it belongs".into()))
            }
        }
    }

    /// Print a line (or several, if `text` has newlines).
    pub fn print(&mut self, text: &str) -> Result<(), String> {
        if let Some(print_to) = &self.print_to {
            text.split('\n').for_each(|line| print_to(line));
            return Ok(());
        }
        self.output_bytes += text.len() + 1;
        if self.output_bytes > MAX_OUTPUT {
            return Err(format!("printed more than {} KiB", MAX_OUTPUT / 1024));
        }
        self.output.extend(text.split('\n').map(String::from));
        Ok(())
    }

    fn error(&self, message: String) -> Box<Error> {
        Box::new(Error {
            message,
            line: self.line,
            frames: Vec::new(),
        })
    }

    fn fail<T>(&self, message: String) -> Result<T, Flow> {
        Err(Flow::Error(self.error(message)))
    }

    fn lookup(&self, name: &str, env: &Option<Env>) -> Option<Value> {
        let mut scope = env.as_deref();
        while let Some(s) = scope {
            if let Some((_, value)) = s.vars.borrow().iter().find(|(n, _)| **n == *name) {
                return Some(value.clone());
            }
            scope = s.parent.as_deref();
        }
        self.globals.get(name).cloned()
    }

    fn set(&mut self, name: &Rc<str>, value: Value, env: &Option<Env>) {
        let mut scope = env.as_deref();
        while let Some(s) = scope {
            if let Some((_, slot)) = s.vars.borrow_mut().iter_mut().find(|(n, _)| n == name) {
                *slot = value;
                return;
            }
            scope = s.parent.as_deref();
        }
        self.globals.insert(name.clone(), value);
    }

    fn define(&mut self, name: &Rc<str>, value: Value, env: &Option<Env>) {
        match env {
            Some(scope) => scope.define(name, value),
            None => {
                self.globals.insert(name.clone(), value);
            }
        }
    }

    // Statements.

    fn block(&mut self, block: &Block, env: &Option<Env>) -> Eval {
        let scope = Some(Scope::new(env.clone()));
        self.block_in(block, &scope)
    }

    /// Run `block` in `env`, which is its own scope.
    fn block_in(&mut self, block: &Block, env: &Option<Env>) -> Eval {
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                self.define(def.name.as_ref().expect("named"), closure(def, env.clone()), env);
            }
        }
        let mut result = Ok(Value::Nil);
        for stmt in &block.stmts {
            result = self.stmt(stmt, env.clone());
            if result.is_err() {
                break;
            }
        }
        if let Some(scope) = env {
            release(scope);
        }
        result
    }

    fn stmt(&mut self, stmt: &Stmt, env: Option<Env>) -> Eval {
        self.line = stmt.line;
        let env = &env;
        match &stmt.kind {
            StmtKind::Expr(expr) => self.expr(expr, env),
            StmtKind::Let(name, _, value, _) => {
                let value = self.expr(value, env)?;
                self.define(name, value, env);
                Ok(Value::Nil)
            }
            // Defined when the block started.
            StmtKind::Fn(_) | StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) => Ok(Value::Nil),
            StmtKind::Assign(Target::Var(name), op, value) => {
                let mut value = self.expr(value, env)?;
                if let Some(op) = op {
                    let Some(old) = self.lookup(name, env) else {
                        return self.fail(format!("{name} has no value yet"));
                    };
                    value = self.binary(*op, old, value)?;
                }
                self.set(name, value, env);
                Ok(Value::Nil)
            }
            StmtKind::Assign(Target::Index(list, index), op, value) => {
                let list = self.expr(list, env)?;
                let index = self.expr(index, env)?;
                let mut value = self.expr(value, env)?;
                if let Value::Bytes(bytes) = list {
                    let i = self.index(&index, bytes.borrow().len())?;
                    if let Some(op) = op {
                        let old = Value::of_bits(Width::U8, bytes.borrow()[i].into());
                        value = self.binary(*op, old, value)?;
                    }
                    let Value::Sized(Width::U8, byte) = value else {
                        return self.fail("only U8s go in Bytes".into());
                    };
                    bytes.borrow_mut()[i] = byte as u8;
                    return Ok(Value::Nil);
                }
                let Value::List(items) = list else {
                    return self.fail("only lists can be assigned into".into());
                };
                let i = self.index(&index, items.borrow().len())?;
                if let Some(op) = op {
                    let old = items.borrow()[i].clone();
                    value = self.binary(*op, old, value)?;
                }
                items.borrow_mut()[i] = value;
                Ok(Value::Nil)
            }
            StmtKind::Assign(Target::Field(base, field), op, value) => {
                let base = self.expr(base, env)?;
                let mut value = self.expr(value, env)?;
                let Value::Object(object) = base else {
                    return self.fail(format!("only an object's fields can change, not .{field}"));
                };
                if let Some(op) = op {
                    let Some(old) = object.get(field) else {
                        return self.fail(format!("{} has no field {field}", object.name));
                    };
                    value = self.binary(*op, old, value)?;
                }
                match object.set(field, value) {
                    Some(old) => drop(old),
                    None => return self.fail(format!("{} has no field {field}", object.name)),
                }
                Ok(Value::Nil)
            }
            StmtKind::Return(value) => {
                let value = match value {
                    Some(value) => self.expr(value, env)?,
                    None => Value::Nil,
                };
                Err(Flow::Return(value))
            }
            StmtKind::Break => Err(Flow::Break),
            StmtKind::Continue => Err(Flow::Continue),
        }
    }

    // Expressions.

    fn expr(&mut self, expr: &Expr, env: &Option<Env>) -> Eval {
        self.steps += 1;
        if self.steps > self.max_steps {
            return self.fail(format!(
                "stopped after {} steps: is there an endless loop?",
                self.max_steps
            ));
        }
        self.depth += 1;
        let value = if self.depth > MAX_DEPTH {
            self.fail("nested too deeply: is there endless recursion?".into())
        } else {
            self.eval(expr, env)
        };
        self.depth -= 1;
        value
    }

    fn eval(&mut self, expr: &Expr, env: &Option<Env>) -> Eval {
        Ok(match expr {
            Expr::Nil => Value::Nil,
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Int(n, width) => match Value::of_int(width.get(), *n) {
                Some(value) => value,
                None => return self.fail(format!("{n} does not fit in {}", width.get().name())),
            },
            Expr::Float(x) => Value::Float(*x),
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.expr(item, env)?);
                }
                Value::list(values)
            }
            Expr::Var(name) => match self.lookup(name, env) {
                Some(value) => value,
                None if self.is_case(name) => Value::Case(name.clone(), None),
                None => return self.fail(format!("{name} has no value yet (its definition has not run)")),
            },
            Expr::Unary(op, operand) => match (op, self.expr(operand, env)?) {
                (UnOp::Neg, Value::Int(n)) => match n.checked_neg() {
                    Some(n) => Value::Int(n),
                    None => return self.fail("Int overflow".into()),
                },
                (UnOp::Neg, Value::Sized(width, bits)) => match Value::of_int(width, -width.value(bits)) {
                    Some(value) => value,
                    None => return self.fail(format!("{} overflow in -", width.name())),
                },
                (UnOp::Not, value @ (Value::Int(_) | Value::Sized(..))) => {
                    let (width, bits) = value.bits().expect("an integer");
                    Value::of_bits(width, !bits)
                }
                (UnOp::Neg, Value::Float(x)) => Value::Float(-x),
                (UnOp::Not, Value::Bool(b)) => Value::Bool(!b),
                _ => return self.fail("bad operand".into()),
            },
            Expr::Binary(op, left, right) => {
                let l = self.expr(left, env)?;
                let r = self.expr(right, env)?;
                self.binary(*op, l, r)?
            }
            Expr::And(left, right) => Value::Bool(self.truth(left, env)? && self.truth(right, env)?),
            Expr::Or(left, right) => Value::Bool(self.truth(left, env)? || self.truth(right, env)?),
            Expr::Range(start, end) => match (self.expr(start, env)?, self.expr(end, env)?) {
                (Value::Int(start), Value::Int(end)) => Value::Range(start, end),
                _ => return self.fail("ranges are of Ints".into()),
            },
            Expr::Call(callee, args, new) => {
                let args: Vec<&Expr> = args.iter().collect();
                if let Some(f) = &*new.borrow() {
                    let values = self.args(&args, env)?;
                    return match self.globals.get(f).cloned() {
                        Some(f) => self.call(&f, values),
                        None => self.fail(format!("no function {f}")),
                    };
                }
                match &**callee {
                    Expr::Var(name) => self.call_named(name, &args, env)?,
                    callee => {
                        let f = self.expr(callee, env)?;
                        let args = self.args(&args, env)?;
                        self.call(&f, args)?
                    }
                }
            }
            Expr::Method(receiver, name, args, chosen) => {
                if let Callee::Static(f) = &*chosen.borrow() {
                    let args: Vec<&Expr> = args.iter().collect();
                    let values = self.args(&args, env)?;
                    return match self.globals.get(f).cloned() {
                        Some(f) => self.call(&f, values),
                        None => self.fail(format!("no function {f}")),
                    };
                }
                let receiver = self.expr(receiver, env)?;
                let args: Vec<&Expr> = args.iter().collect();
                let mut values = vec![receiver];
                values.append(&mut self.args(&args, env)?);
                // What the checker chose: a later method of the same name
                // does not change what this code calls.
                let chosen = chosen.borrow().clone();
                let method = match chosen {
                    Callee::Builtin => return self.call_builtin(name, values),
                    Callee::Method(method) => method,
                    Callee::Static(_) => unreachable!("handled above"),
                    // A trait's method: the one of the type the receiver
                    // has, now.
                    Callee::Trait(name) => match self.type_key(&values[0]) {
                        Some(key) => format!("{key}.{name}").into(),
                        None => return self.fail(format!("a function has no method {name}")),
                    },
                };
                match self.globals.get(&method).cloned() {
                    Some(f) => self.call(&f, values)?,
                    None => return self.fail(format!("no method {method}")),
                }
            }
            Expr::Index(base, index) => {
                let base = self.expr(base, env)?;
                let index = self.expr(index, env)?;
                match base {
                    Value::List(items) => {
                        let items = items.borrow();
                        let i = self.index(&index, items.len())?;
                        items[i].clone()
                    }
                    Value::Bytes(bytes) => {
                        let bytes = bytes.borrow();
                        let i = self.index(&index, bytes.len())?;
                        Value::of_bits(Width::U8, bytes[i].into())
                    }
                    Value::Str(s) => {
                        self.charge(s.len())?;
                        let i = self.index(&index, s.chars().count())?;
                        Value::str(&s.chars().nth(i).expect("in range").to_string())
                    }
                    Value::Range(start, end) => match index {
                        Value::Int(i) if (0..range_len(start, end)).contains(&i) => Value::Int(start + i),
                        Value::Int(i) => {
                            return self.fail(format!(
                                "index {i} is out of range (the length is {})",
                                range_len(start, end)
                            ));
                        }
                        _ => return self.fail("indexes are Ints".into()),
                    },
                    _ => return self.fail("cannot index that".into()),
                }
            }
            Expr::Block(block) => self.block(block, env)?,
            Expr::If(cond, then, otherwise) => {
                if self.truth(cond, env)? {
                    self.block(then, env)?
                } else if let Some(otherwise) = otherwise {
                    self.expr(otherwise, env)?
                } else {
                    Value::Nil
                }
            }
            Expr::While(cond, body) => {
                while self.truth(cond, env)? {
                    match self.block(body, env) {
                        Ok(_) | Err(Flow::Continue) => {}
                        Err(Flow::Break) => break,
                        Err(flow) => return Err(flow),
                    }
                }
                Value::Nil
            }
            Expr::For(name, iter, body) => {
                let items: Box<dyn Iterator<Item = Value>> = match self.expr(iter, env)? {
                    Value::List(items) => {
                        self.charge(items.borrow().len())?;
                        Box::new(items.borrow().clone().into_iter())
                    }
                    Value::Bytes(bytes) => {
                        self.charge(bytes.borrow().len())?;
                        let bytes = bytes.borrow().clone();
                        Box::new(bytes.into_iter().map(|b| Value::of_bits(Width::U8, b.into())))
                    }
                    Value::Range(start, end) => Box::new((start..end).map(Value::Int)),
                    Value::Str(s) => Box::new(
                        s.chars()
                            .map(|c| Value::str(&c.to_string()))
                            .collect::<Vec<_>>()
                            .into_iter(),
                    ),
                    _ => return self.fail("cannot loop over that".into()),
                };
                for item in items {
                    // A scope for each round, so closures keep their round's item.
                    let scope = Scope::new(env.clone());
                    scope.define(name, item);
                    self.steps += 1;
                    match self.block(body, &Some(scope)) {
                        Ok(_) | Err(Flow::Continue) => {}
                        Err(Flow::Break) => break,
                        Err(flow) => return Err(flow),
                    }
                }
                Value::Nil
            }
            Expr::Fn(def) => closure(def, env.clone()),
            Expr::Interp(pieces) => {
                let mut text = String::new();
                for piece in pieces {
                    match piece {
                        Piece::Text(s) => text.push_str(s),
                        Piece::Code(expr) => {
                            let value = self.expr(expr, env)?.display();
                            self.charge(value.len())?;
                            text.push_str(&value);
                        }
                    }
                    if text.len() > MAX_LEN {
                        return self.fail(format!("strings can be at most {} MiB", MAX_LEN >> 20));
                    }
                }
                Value::str(&text)
            }
            Expr::Record(name, fields, base) => {
                let order = self
                    .types
                    .records
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| Rc::new([]));
                let mut values: Vec<Option<Value>> = vec![None; order.len()];
                for (field, expr) in fields {
                    let value = self.expr(expr, env)?;
                    if let Some(i) = order.iter().position(|f| f == field) {
                        values[i] = Some(value);
                    }
                }
                let base: Option<Vec<Value>> = match base {
                    Some(base) => match self.expr(base, env)? {
                        Value::Record(base) => Some(base.fields.iter().map(|(_, v)| v.clone()).collect()),
                        Value::Object(base) => {
                            Some(base.fields.borrow().iter().map(|(_, v)| v.clone()).collect())
                        }
                        _ => return self.fail("only a record or an object can follow ..".into()),
                    },
                    None => None,
                };
                self.charge(order.len())?;
                let mut out = Vec::with_capacity(order.len());
                for (i, (field, value)) in order.iter().zip(values).enumerate() {
                    let value = match (value, &base) {
                        (Some(value), _) => value,
                        (None, Some(base)) if base.len() == order.len() => base[i].clone(),
                        _ => return self.fail(format!("{name} has no value for {field}")),
                    };
                    out.push((field.clone(), value));
                }
                if self.types.classes.contains(name) {
                    Value::Object(Rc::new(Object {
                        name: name.clone(),
                        fields: RefCell::new(out.into()),
                    }))
                } else {
                    Value::Record(Rc::new(Record {
                        name: name.clone(),
                        fields: out.into(),
                    }))
                }
            }
            Expr::Field(base, field) => match self.expr(base, env)? {
                Value::Record(record) => match record.fields.iter().find(|(f, _)| f == field) {
                    Some((_, value)) => value.clone(),
                    None => return self.fail(format!("{} has no field {field}", record.name)),
                },
                Value::Object(object) => match object.get(field) {
                    Some(value) => value,
                    None => return self.fail(format!("{} has no field {field}", object.name)),
                },
                _ => return self.fail(format!("only records and objects have fields, like .{field}")),
            },
            Expr::Match(subject, arms) => {
                let subject = self.expr(subject, env)?;
                let line = self.line;
                for arm in arms {
                    let scope = Scope::new(env.clone());
                    if self.matches(&arm.pattern, &subject, &scope) {
                        self.line = arm.line;
                        let value = self.expr(&arm.body, &Some(scope));
                        self.line = line;
                        return value;
                    }
                }
                return self.fail(format!("no arm of this match fits {}", subject.repr()));
            }
            Expr::Try(inner) => match self.expr(inner, env)? {
                Value::Case(name, Some(value)) if matches!(&*name, "Some" | "Ok") => value.0.clone(),
                done @ Value::Case(..) => return Err(Flow::Return(done)),
                _ => return self.fail("? works on an Option or a Result".into()),
            },
        })
    }

    /// Whether `value` fits `pattern`; if it does, its names are defined
    /// in `scope`.
    fn matches(&self, pattern: &Pattern, value: &Value, scope: &Env) -> bool {
        match (pattern, value) {
            (Pattern::Any, _) => true,
            (Pattern::Bind(name), value) => {
                scope.define(name, value.clone());
                true
            }
            (Pattern::Int(n), value @ (Value::Int(_) | Value::Sized(..))) => {
                value.int().is_some_and(|(_, m)| *n == m)
            }
            (Pattern::Str(s), Value::Str(t)) => s == t,
            (Pattern::Bool(b), Value::Bool(c)) => b == c,
            (Pattern::Case(name, inner), Value::Case(case, holds)) => {
                name == case
                    && match (inner, holds) {
                        (Some(inner), Some(holds)) => self.matches(inner, &holds.0, scope),
                        (None, _) => true,
                        (Some(_), None) => false,
                    }
            }
            _ => false,
        }
    }

    fn truth(&mut self, expr: &Expr, env: &Option<Env>) -> Result<bool, Flow> {
        match self.expr(expr, env)? {
            Value::Bool(b) => Ok(b),
            _ => self.fail("conditions are Bools".into()),
        }
    }

    /// An index into something `len` long.
    fn index(&self, index: &Value, len: usize) -> Result<usize, Flow> {
        match index {
            Value::Int(i) if *i >= 0 && (*i as u64) < len as u64 => Ok(*i as usize),
            Value::Int(i) => self.fail(format!("index {i} is out of range (the length is {len})")),
            _ => self.fail("indexes are Ints".into()),
        }
    }

    fn args(&mut self, args: &[&Expr], env: &Option<Env>) -> Result<Vec<Value>, Flow> {
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.expr(arg, env)?);
        }
        Ok(values)
    }

    fn call_named(&mut self, name: &str, args: &[&Expr], env: &Option<Env>) -> Eval {
        match self.lookup(name, env) {
            Some(f) => {
                let args = self.args(args, env)?;
                self.call(&f, args)
            }
            None if self.is_case(name) => {
                let mut args = self.args(args, env)?;
                let value = args.pop().map(Held::new);
                Ok(Value::Case(name.into(), value))
            }
            None => {
                let args = self.args(args, env)?;
                self.call_builtin(name, args)
            }
        }
    }

    fn call_builtin(&mut self, name: &str, mut args: Vec<Value>) -> Eval {
        if name == crate::module::HOST
            && let Some(host) = self.host.clone()
            && let Some(Value::Int(import)) = args.first()
        {
            let import = *import as u32;
            args.remove(0);
            self.charge(args.iter().map(size).sum())?;
            return match host(import, args) {
                Ok(value) => Ok(value),
                Err(message) => self.fail(message),
            };
        }
        let Some(builtin) = builtins::find(name) else {
            return self.fail(format!("{name} has no value yet (its definition has not run)"));
        };
        if builtin.walks {
            self.charge(args.iter().map(size).sum())?;
        }
        match (builtin.run)(self, args) {
            Ok(value) => Ok(value),
            Err(message) => self.fail(format!("{name}: {message}")),
        }
    }

    /// Call the function `f`.
    pub fn call(&mut self, f: &Value, args: Vec<Value>) -> Eval {
        let Value::Fn(f) = f else {
            return self.fail("only functions can be called".into());
        };
        let def = &f.def;
        if args.len() != def.params.len() {
            return self.fail(format!(
                "expected {} arguments, got {}",
                def.params.len(),
                args.len()
            ));
        }
        let scope = Scope::new(f.env.clone());
        for (param, arg) in def.params.iter().zip(args) {
            scope.define(&param.name, arg);
        }
        let caller_line = self.line;
        self.depth += 1;
        let result = if self.depth > MAX_DEPTH {
            self.fail("nested too deeply: is there endless recursion?".into())
        } else {
            self.block_in(&def.body, &Some(scope))
        };
        self.depth -= 1;
        self.line = caller_line;
        match result {
            Ok(value) | Err(Flow::Return(value)) => Ok(value),
            Err(Flow::Error(mut e)) => {
                if e.frames.len() < 8 {
                    let name = def.name.as_deref().unwrap_or("fn");
                    e.frames
                        .push(format!("{name} line {}", e.line.saturating_sub(def.line) + 1));
                }
                e.line = caller_line;
                Err(Flow::Error(e))
            }
            Err(flow) => Err(flow),
        }
    }

    pub fn binary(&mut self, op: BinOp, l: Value, r: Value) -> Result<Value, Flow> {
        use Value::{Float, Str};
        if let (Some((width, a)), Some((_, b))) = (l.int(), r.int())
            && !matches!(op, BinOp::Eq | BinOp::Ne)
        {
            return self.integers(op, width, a, b).or_else(|e| self.fail(e));
        }
        Ok(match (op, l, r) {
            (BinOp::Eq | BinOp::Ne, l, r) => {
                let mut work = 0;
                let eq = equal(&l, &r, &mut work);
                self.charge(size(&l) + work)?;
                Value::Bool(eq.or_else(|e| self.fail(e))? == (op == BinOp::Eq))
            }
            (BinOp::Add, Float(a), Float(b)) => Float(a + b),
            (BinOp::Sub, Float(a), Float(b)) => Float(a - b),
            (BinOp::Mul, Float(a), Float(b)) => Float(a * b),
            (BinOp::Div, Float(a), Float(b)) => Float(a / b),
            (BinOp::Rem, Float(a), Float(b)) => Float(a % b),
            (BinOp::Add, Str(a), Str(b)) => {
                self.charge(a.len() + b.len())?;
                if a.len() + b.len() > MAX_LEN {
                    return self.fail(format!("strings can be at most {} MiB", MAX_LEN >> 20));
                }
                Value::str(&format!("{a}{b}"))
            }
            (BinOp::Add, Value::Bytes(a), Value::Bytes(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                self.charge(a.len() + b.len())?;
                if a.len() + b.len() > MAX_LEN {
                    return self.fail(format!("Bytes can hold at most {} MiB", MAX_LEN >> 20));
                }
                Value::bytes([&a[..], &b[..]].concat())
            }
            (BinOp::Add, Value::List(a), Value::List(b)) => {
                self.charge(a.borrow().len() + b.borrow().len())?;
                let mut items = a.borrow().clone();
                items.extend(b.borrow().iter().cloned());
                if items.len() > MAX_LEN {
                    return self.fail(format!("lists can hold at most {MAX_LEN} items"));
                }
                Value::list(items)
            }
            (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, l, r) => {
                let ordering = match (&l, &r) {
                    (Float(a), Float(b)) => a.partial_cmp(b),
                    (Str(a), Str(b)) => {
                        self.charge(a.len().min(b.len()))?;
                        a.partial_cmp(b)
                    }
                    _ => return self.fail(format!("cannot order these with {op}")),
                };
                Value::Bool(match ordering {
                    None => false,
                    Some(o) => match op {
                        BinOp::Lt => o.is_lt(),
                        BinOp::Le => o.is_le(),
                        BinOp::Gt => o.is_gt(),
                        _ => o.is_ge(),
                    },
                })
            }
            (op, _, _) => return self.fail(format!("bad operands for {op}")),
        })
    }

    /// `a op b`, on integers: `a` is of the type `width`, and so is `b`,
    /// except for how far a shift goes. Overflow is an error; shifts drop
    /// the bits shifted out.
    fn integers(&mut self, op: BinOp, width: Width, a: i128, b: i128) -> Result<Value, String> {
        let overflow = || format!("{} overflow in {op}", width.name());
        let checked = |n: Option<i128>| n.and_then(|n| Value::of_int(width, n)).ok_or_else(overflow);
        let (x, y) = (width.bits_of(a), width.bits_of(b));
        Ok(match op {
            BinOp::Add => checked(a.checked_add(b))?,
            BinOp::Sub => checked(a.checked_sub(b))?,
            BinOp::Mul => checked(a.checked_mul(b))?,
            BinOp::Div | BinOp::Rem if b == 0 => return Err("division by zero".into()),
            BinOp::Div => checked(a.checked_div(b))?,
            BinOp::Rem => checked(a.checked_rem(b))?,
            BinOp::BitAnd => Value::of_bits(width, x & y),
            BinOp::BitOr => Value::of_bits(width, x | y),
            BinOp::BitXor => Value::of_bits(width, x ^ y),
            BinOp::Shl | BinOp::Shr => {
                if !(0..width.bits() as i128).contains(&b) {
                    return Err(format!(
                        "cannot shift {} by {b}: it has {} bits",
                        width.a_name(),
                        width.bits()
                    ));
                }
                let b = b as u32;
                match op {
                    BinOp::Shl => Value::of_bits(width, x << b),
                    // Signed: the sign fills in from the left.
                    _ if width.signed() => Value::of_bits(width, width.bits_of(a >> b)),
                    _ => Value::of_bits(width, x >> b),
                }
            }
            BinOp::Lt => Value::Bool(a < b),
            BinOp::Le => Value::Bool(a <= b),
            BinOp::Gt => Value::Bool(a > b),
            BinOp::Ge => Value::Bool(a >= b),
            BinOp::Eq | BinOp::Ne => Value::Bool((a == b) == (op == BinOp::Eq)),
        })
    }

    /// Count `work` (items copied, bytes scanned) against the step limit: a
    /// step that copies a big list costs as much as many small ones.
    pub fn charge(&mut self, work: usize) -> Result<(), Flow> {
        self.steps += (work / WORK_PER_STEP) as u64;
        if self.steps > self.max_steps {
            return self.fail(format!(
                "stopped after {} steps: is there an endless loop?",
                self.max_steps
            ));
        }
        Ok(())
    }

    /// [`charge`](Self::charge), for built-ins.
    pub fn charge_builtin(&mut self, work: usize) -> Result<(), String> {
        match self.charge(work) {
            Ok(()) => Ok(()),
            Err(Flow::Error(e)) => Err(e.message),
            Err(_) => Ok(()),
        }
    }

    /// Check that a list or string of `len` may be built.
    pub fn check_len(len: usize) -> Result<(), String> {
        if len > MAX_LEN {
            return Err(format!("lists and strings can hold at most {MAX_LEN} items"));
        }
        Ok(())
    }
}

/// How many Ints `start..end` holds (at most `i64::MAX`). In i64, not
/// usize: the component's usize is 32 bits.
pub fn range_len(start: i64, end: i64) -> i64 {
    if end <= start {
        0
    } else {
        end.checked_sub(start).unwrap_or(i64::MAX)
    }
}

/// Roughly how much work looking at all of `value` takes.
fn size(value: &Value) -> usize {
    match value {
        Value::Str(s) => s.len(),
        Value::List(items) => items.borrow().len(),
        Value::Bytes(bytes) => bytes.borrow().len(),
        _ => 1,
    }
}

/// Break the reference cycles a finished block leaves behind: a function
/// defined in a scope holds the scope, which holds the function. If
/// nothing else holds the scope or those functions (they did not escape:
/// returned, stored, captured), empty it. Cycles through escaped functions
/// still leak until a real collector (WebAssembly GC) takes over.
fn release(scope: &Env) {
    let vars = scope.vars.borrow();
    let mut cycles = 0;
    for (_, value) in vars.iter() {
        if let Value::Fn(f) = value
            && f.env.as_ref().is_some_and(|env| Rc::ptr_eq(env, scope))
        {
            if Rc::strong_count(f) > 1 {
                return;
            }
            cycles += 1;
        }
    }
    if cycles > 0 && Rc::strong_count(scope) == 1 + cycles {
        drop(vars);
        let vars = std::mem::take(&mut *scope.vars.borrow_mut());
        drop(vars);
    }
}

fn closure(def: &Rc<FnDef>, env: Option<Env>) -> Value {
    Value::Fn(Rc::new(Closure {
        def: def.clone(),
        env,
    }))
}
