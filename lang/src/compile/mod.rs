//! The compiler: a checked Squire program to WebAssembly with GC (the
//! language roadmap's "Compile to WASM GC" step).
//!
//! A program is a file of top-level statements, compiled with the prelude
//! into one core module (and then a component in the `squire:console/app`
//! world, [`component`]). Its top-level statements become the body of
//! `run`; its top-level `let`s and `var`s become WebAssembly globals; its
//! functions become WebAssembly functions, one copy for each set of type
//! arguments a generic one is called with, so every value has its exact
//! WebAssembly type:
//!
//! | Squire | WebAssembly |
//! |---|---|
//! | Int, U8 to S32, U64, Float | i64 (holding the value; a U64 its bits), f64 |
//! | Bool, Nil | i32 (Nil is always 0) |
//! | Char | i32, its code point |
//! | Str | a GC array of UTF-8 bytes |
//! | Bytes | a GC struct: its length, and a GC array of bytes with room for more |
//! | `List<T>` | a GC struct: its length, and a GC array with room for more |
//! | a function value | a GC struct with a typed function reference and how it prints, and a subtype per closure holding what it captured |
//! | a record | a GC struct |
//! | an enum, Option, Result | a GC struct holding a tag, and a subtype for each case that holds a value |
//!
//! References are all nullable, so locals need no initializer; the only
//! null a program sees is a local a resource was moved out of.
//!
//! Resources drop as in the interpreter (`func`): each block keeps a
//! frame of the locals owning one, dropped the last first as it ends, or
//! as `return`, `break`, `continue` or `?` leaves it. Moving a resource
//! (`let`, `own` arguments, a block's value, a field) nulls the local it
//! was in. A resource made just to be lent to a call, read or shown drops
//! right after. A replaced field drops when the call replacing it ends,
//! and a global's old value when the program ends, so each is kept in a
//! list of what is owed until then (`helpers::Owed`). A failing drop does
//! not stop the others: each runs in a `try_table`, and the first failure
//! is thrown once all ran.
//!
//! The interpreter and the compiler stay in lock step. The interpreter is
//! the reference: the test programs in `lang/programs` run both ways and
//! must print the same, as their `.out` files say, and together they must
//! use every form of syntax and every operator and built-in with every
//! kind of value the checker lets it take (`coverage`). A built-in is
//! one entry in [`crate::builtins::BUILTINS`] holding its type rule, how
//! the interpreter runs it and how this compiles it ([`builtins`]).
//!
//! What a program can get wrong at run time (an index out of range, an Int
//! overflowing) throws the runtime's `fail` exception, which `run` returns
//! as its error. Unlike the interpreter, a compiled program has no step or
//! depth limit: an endless loop runs until it is stopped, and endless
//! recursion traps when the stack runs out.

pub mod builtins;
mod coverage;
mod func;
mod helpers;
mod ints;
mod link;
mod module;
mod resolve;
pub mod rt;
mod wit;

use crate::ast::{Block, FnDef, StmtKind, TypeBody};
use crate::check::{Body, Checker, Recorded, replace_params};
use crate::parser::parse;
use crate::session::PRELUDE;
use crate::types::Ty;
pub use func::FnGen;
use module::{ModuleBuilder, sub};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use wasm_encoder::{
    ArrayType, CompositeInnerType, ConstExpr, FieldType, Function, GlobalType, HeapType, RefType,
    StorageType, StructType, ValType,
};

/// Compile `source` to a component in the `squire:console/app` world: its
/// `run` runs the program, printing through the console.
pub fn component(source: &str) -> Result<Vec<u8>, String> {
    let module = module(source)?;
    Ok(component_from(&module))
}

/// Compile `source` to a core module: the runtime and the program, which
/// imports the console's `print` and exports `run`, `memory` and
/// `cabi_realloc` as the component model expects.
pub fn module(source: &str) -> Result<Vec<u8>, String> {
    // A file that names a world is a component of that world, with
    // exports and imports (`crate::module`): squire-mkimage runs those with
    // the interpreter for now. Compiled, a program is its top-level code.
    if let Ok((world, _)) = crate::module::world_of(source) {
        return Err(format!(
            "this file is a component of the world {world}: squire build compiles programs (top-level code, no world line) for now, and squire-mkimage compiles a world's file with the world"
        ));
    }
    let prelude = parse(PRELUDE).map_err(|e| format!("the prelude: {}", e.message))?;
    let program = parse(source).map_err(|e| format!("syntax error: {e}"))?;
    let mut checker = Checker::recording();
    checker
        .check_program(&prelude)
        .map_err(|e| format!("the prelude: {e}"))?;
    checker
        .check_program(&program)
        .map_err(|e| format!("type error: {e}"))?;
    let rec = checker.recorded().expect("recording");
    let mut c = Compiler::new(&checker, rec, &[&prelude, &program]);
    c.program(&program)?;
    c.m.finish()
}

/// Compile the file of a world (see [`crate::module`]) to a core module:
/// the runtime and the file, importing and exporting what the world does
/// under the core names `names` gives (`wit` has the glue). `wit-component`
/// makes it a component with the world, as for any core module.
pub fn world_module(
    desc: &crate::module::Descriptor,
    names: &crate::module::CoreNames,
) -> Result<Vec<u8>, String> {
    if names.imports.len() != desc.imports.len() || names.exports.len() != desc.exports.len() {
        return Err("the world's core names do not match its functions".into());
    }
    let mut checker = Checker::recording();
    let checked = crate::module::check_world(desc, &mut checker)?;
    let rec = checker.recorded().expect("recording");
    let blocks: Vec<&Block> = checked.blocks.iter().collect();
    let mut c = Compiler::new(&checker, rec, &blocks);
    let glue = wit::Glue { desc };
    // The imports first: the file's top-level code may call them.
    let mut stubs = Vec::new();
    let mut glue_fns = Vec::new();
    for func in &desc.imports {
        let (params, results) = glue.core_signature(func, true);
        stubs.push(wit::stub(&mut c, &params, &results));
        let squire: Vec<ValType> = func.params.iter().map(|t| c.val(&desc.squire_type(t))).collect();
        let ret = func.result.as_ref().map_or(Ty::Nil, |t| desc.squire_type(t));
        let ret = c.val(&ret);
        let ty = c.m.func_type(squire, vec![ret]);
        let index = c.m.add_func(ty);
        c.m.name_func(index, func.name.as_str());
        c.host_imports.push(index);
        glue_fns.push(index);
    }
    for ((func, stub), index) in desc.imports.iter().zip(&stubs).zip(&glue_fns) {
        glue.import(&mut c, func, *stub, *index)?;
    }
    let file = checked.blocks.last().expect("the file");
    let main = c.main(file, false)?;
    let start = wit::start(&mut c, main);
    for (func, name) in desc.exports.iter().zip(&names.exports) {
        let target = c.instance(&Rc::from(func.name.as_str()), vec![])?;
        let (export, post) = glue.export(&mut c, func, target, start)?;
        c.m.export_func(name, export);
        c.m.export_func(&format!("cabi_post_{name}"), post);
    }
    while let Some(job) = c.jobs.pop() {
        c.generate(job)?;
    }
    let module = c.m.finish()?;
    let console = crate::module::console(desc);
    link::link(
        &module,
        &link::Imports {
            names: &names.imports,
            stubs: &stubs,
            console,
        },
    )
}

/// Wrap a compiled core module in a component (see [`component`]). The
/// component's other parts are the same for every program: `build.rs`
/// makes them with `wit-component` around a stand-in module, and this puts
/// the real module in its place.
fn component_from(module: &[u8]) -> Vec<u8> {
    use wasm_encoder::Encode;
    const BEFORE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/component.before.bin"));
    const AFTER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/component.after.bin"));
    let mut out = Vec::with_capacity(BEFORE.len() + module.len() + AFTER.len() + 6);
    out.extend_from_slice(BEFORE);
    // A core module section: its id, its size, the module.
    out.push(0x01);
    module.len().encode(&mut out);
    out.extend_from_slice(module);
    out.extend_from_slice(AFTER);
    out
}

/// How a type is laid out, once lowered.
#[derive(Clone)]
pub enum Lowered {
    /// A list: its struct and its array.
    List { list: u32, array: u32 },
    /// A function value: the closure struct every closure of this type
    /// extends, and its code's function type.
    Fn { closure: u32, func: u32 },
    /// A record, class or resource, or a tuple (its fields named 0, 1, ...).
    Record { ty: u32, fields: Vec<(Rc<str>, Ty)> },
    /// An enum: the struct holding the tag, and for each case its name and,
    /// if it holds a value, its subtype and the value's type.
    Enum { base: u32, cases: Vec<Case> },
}

/// An enum's case: its name, and if it holds a value, its subtype and the
/// value's type.
pub type Case = (Rc<str>, Option<(u32, Ty)>);

/// How many locals one part of `main` gets before the next part starts.
const MAIN_PART_LOCALS: usize = 1000;

/// What a generated function is: a copy of a top-level function for some
/// type arguments.
struct Job {
    name: Rc<str>,
    args: Vec<Ty>,
    index: u32,
}

pub struct Compiler<'a> {
    pub checker: &'a Checker,
    pub rec: &'a Recorded,
    pub m: ModuleBuilder,
    /// The top-level functions, by name (methods as `Type.name`, an
    /// impl's too).
    pub fns: HashMap<Rc<str>, Rc<FnDef>>,
    /// The methods a type gets from a trait's default: the type the impl
    /// is for (with the impl's type parameters) and how many type
    /// parameters the impl has. The default's body was checked with
    /// `Self` as its first type parameter, then the method's own.
    defaults: HashMap<Rc<str>, (Ty, usize)>,
    /// Top-level `let`s and `var`s: their global and type.
    pub globals: HashMap<Rc<str>, (u32, Ty)>,
    /// For each of [`Self::globals`], an i32 global that is 1 once it has
    /// a value: a function can read a global before its `let` runs, which
    /// fails, as in the interpreter.
    pub global_set: HashMap<Rc<str>, u32>,
    /// Binding sites whose variable lives in a box.
    pub boxed: HashSet<usize>,
    types: HashMap<Ty, Lowered>,
    boxes: HashMap<ValType, u32>,
    envs: HashMap<(u32, Vec<ValType>), u32>,
    /// What each closure environment struct captures, by field (from 2).
    env_fields: HashMap<u32, Vec<ValType>>,
    instances: HashMap<(Rc<str>, Vec<Ty>), u32>,
    trampolines: HashMap<(Rc<str>, Vec<Ty>), u32>,
    /// Each top-level function's value, made once, so that it equals
    /// itself (as in the interpreter): a global holding its closure.
    fn_values: HashMap<(Rc<str>, Vec<Ty>), u32>,
    pub helpers: HashMap<(&'static str, Ty), u32>,
    jobs: Vec<Job>,
    /// The globals printing writes text with (`helpers::repr`).
    out: Option<[u32; 4]>,
    /// The globals holding what the program owes a drop to later
    /// (`helpers::Owed`): each list's array and length.
    owed: Option<[u32; 7]>,
    /// Whether the program defines a resource type: only then does code
    /// keep track of what it owes a drop to later.
    pub resources: bool,
    /// For a world's file, the function calling each import, which
    /// `__host(i, ...)` calls (see `wit`).
    pub host_imports: Vec<u32>,
    /// The functions `wit` generates for each type that needs one.
    pub wit_helpers: HashMap<(&'static str, String), u32>,
    /// How many closures so far, to name each (`f.fn#3`).
    pub closures: u32,
}

impl<'a> Compiler<'a> {
    fn new(checker: &'a Checker, rec: &'a Recorded, blocks: &[&'a Block]) -> Compiler<'a> {
        let mut fns = HashMap::new();
        let mut defaults = HashMap::new();
        let mut traits = HashMap::new();
        for block in blocks {
            for stmt in &block.stmts {
                match &stmt.kind {
                    StmtKind::Fn(def) => {
                        fns.insert(def.name.clone().expect("named"), def.clone());
                    }
                    StmtKind::Trait(def) => {
                        traits.insert(def.name.clone(), def.clone());
                    }
                    _ => {}
                }
            }
        }
        for block in blocks {
            for stmt in &block.stmts {
                let StmtKind::Impl(def) = &stmt.kind else { continue };
                for method in &def.methods {
                    fns.insert(method.name.clone().expect("named"), method.clone());
                }
                let (Some(t), Ok(target)) = (traits.get(&def.trait_name), checker.impl_target(def)) else {
                    continue;
                };
                for m in &t.methods {
                    let name: Rc<str> = format!("{}.{}", def.target, m.def.method_name()).into();
                    if m.default && !fns.contains_key(&name) {
                        fns.insert(name.clone(), m.def.clone());
                        defaults.insert(name, (target.clone(), def.generics.len()));
                    }
                }
            }
        }
        let mut all: Vec<&FnDef> = fns.values().map(|d| &**d).collect();
        all.sort_by_key(|d| *d as *const FnDef);
        all.dedup_by_key(|d| *d as *const FnDef);
        let boxed = resolve::boxed(all, blocks);
        let resources = blocks
            .iter()
            .flat_map(|b| &b.stmts)
            .any(|s| matches!(&s.kind, StmtKind::Type(def) if matches!(def.body, TypeBody::Resource(_))));
        Compiler {
            checker,
            rec,
            m: ModuleBuilder::default(),
            fns,
            defaults,
            globals: HashMap::new(),
            global_set: HashMap::new(),
            boxed,
            types: HashMap::new(),
            boxes: HashMap::new(),
            envs: HashMap::new(),
            env_fields: HashMap::new(),
            instances: HashMap::new(),
            trampolines: HashMap::new(),
            fn_values: HashMap::new(),
            helpers: HashMap::new(),
            jobs: Vec::new(),
            out: None,
            owed: None,
            resources,
            host_imports: Vec::new(),
            wit_helpers: HashMap::new(),
            closures: 0,
        }
    }

    /// Compile the program: `main` runs its top-level statements, and the
    /// `run` export calls it, returning what it threw as its error.
    fn program(&mut self, program: &Block) -> Result<(), String> {
        let main = self.main(program, true)?;
        self.run_export(main);
        while let Some(job) = self.jobs.pop() {
            self.generate(job)?;
        }
        Ok(())
    }

    /// `main`, running the program's top-level statements, and then, if
    /// `drop_globals` (the program ends there), dropping what its globals
    /// hold.
    fn main(&mut self, program: &Block, drop_globals: bool) -> Result<u32, String> {
        for stmt in &program.stmts {
            let names = match &stmt.kind {
                StmtKind::Let(name, ..) => vec![name],
                StmtKind::Unpack(pattern, _) => pattern.names(),
                _ => Vec::new(),
            };
            for name in names {
                let ty = self.checker.globals()[name].scheme.ty.clone();
                let ty = concrete(&ty, &[]);
                let val = self.val(&ty);
                let index = self.m.add_global(
                    GlobalType {
                        val_type: val,
                        mutable: true,
                        shared: false,
                    },
                    zero(val),
                );
                self.m.name_global(index, name.to_string());
                self.globals.insert(name.clone(), (index, ty));
                let set = self.m.add_global(
                    GlobalType {
                        val_type: ValType::I32,
                        mutable: true,
                        shared: false,
                    },
                    zero(ValType::I32),
                );
                self.m.name_global(set, format!("{name}.set"));
                self.global_set.insert(name.clone(), set);
            }
        }
        // The top-level statements share nothing but globals, so a long
        // program's go in several functions, which `main` calls in turn:
        // each statement's temporaries are locals, and a function can
        // have only so many.
        let main_ty = self.m.func_type(vec![], vec![]);
        let mut parts = Vec::new();
        let mut stmts = &program.stmts[..];
        while !stmts.is_empty() {
            let part = self.m.add_func(main_ty);
            let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, true);
            f.name = format!("main.{}", parts.len() + 1);
            let mut n = 0;
            while n < stmts.len() && f.locals() < MAIN_PART_LOCALS {
                f.top_level(self, &stmts[n..n + 1])?;
                n += 1;
            }
            stmts = &stmts[n..];
            f.define(self, part)?;
            parts.push(part);
        }
        // Then what the globals hold drops.
        if self.resources && drop_globals {
            let part = self.m.add_func(main_ty);
            let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, true);
            f.name = "main.drop".into();
            f.drop_globals(self)?;
            f.define(self, part)?;
            parts.push(part);
        }
        let main = self.m.add_func(main_ty);
        self.m.name_func(main, "main");
        let mut f = Function::new([]);
        for part in parts {
            f.instruction(&wasm_encoder::Instruction::Call(part));
        }
        f.instruction(&wasm_encoder::Instruction::End);
        self.m.define_func(main, f);
        Ok(main)
    }

    /// `run(args: list<string>) -> result<_, string>`, as the canonical ABI
    /// lowers it: the arguments' address and length in, the result's
    /// address out.
    fn run_export(&mut self, main: u32) {
        use wasm_encoder::{BlockType, Catch, Instruction as I};
        let run = self.m.add_func(rt::ty::run);
        self.m.name_func(run, "run");
        let mut f = Function::new([]);
        let bytes = ValType::Ref(RefType {
            nullable: true,
            heap_type: HeapType::Concrete(rt::ty::bytes),
        });
        f.instruction(&I::Block(BlockType::Result(bytes)));
        f.instruction(&I::TryTable(
            BlockType::Empty,
            vec![Catch::One {
                tag: rt::tag::fail,
                label: 0,
            }]
            .into(),
        ));
        f.instruction(&I::Call(main));
        f.instruction(&I::End);
        f.instruction(&I::Call(rt::func::ok_result));
        f.instruction(&I::Return);
        f.instruction(&I::End);
        f.instruction(&I::Call(rt::func::err_result));
        f.instruction(&I::End);
        self.m.define_func(run, f);
        self.m.export_func("run", run);
    }

    /// The function for the top-level function `name` with type arguments
    /// `args`, made the first time it is asked for.
    pub fn instance(&mut self, name: &Rc<str>, args: Vec<Ty>) -> Result<u32, String> {
        let key = (name.clone(), args);
        if let Some(&index) = self.instances.get(&key) {
            return Ok(index);
        }
        let (params, ret) = self.signature(name, &key.1)?;
        let params: Vec<ValType> = params.iter().map(|p| self.val(p)).collect();
        let ret = self.val(&ret);
        let ty = self.m.func_type(params, vec![ret]);
        let index = self.m.add_func(ty);
        self.instances.insert(key.clone(), index);
        self.jobs.push(Job {
            name: key.0,
            args: key.1,
            index,
        });
        Ok(index)
    }

    /// The parameter and result types of `name` with type arguments `args`.
    fn signature(&self, name: &str, args: &[Ty]) -> Result<(Vec<Ty>, Ty), String> {
        let scheme = &self.checker.globals()[name].scheme;
        match concrete(&scheme.ty, args) {
            Ty::Fn(params, ret) => Ok((params.to_vec(), (*ret).clone())),
            ty => Err(format!("{name} is a {ty}, not a function")),
        }
    }

    /// The type arguments of the top-level function `name` where its type
    /// is `ty` (a concrete instance of its scheme).
    pub fn type_args(&self, name: &str, ty: &Ty) -> Vec<Ty> {
        let scheme = &self.checker.globals()[name].scheme;
        let mut args = vec![None; scheme.params.len()];
        bind(&scheme.ty, ty, &mut args);
        args.into_iter().map(|a| a.unwrap_or(Ty::Nil)).collect()
    }

    fn generate(&mut self, job: Job) -> Result<(), String> {
        let def = self.fns[&job.name].clone();
        let (params, ret) = self.signature(&job.name, &job.args)?;
        let name = instance_name(&job.name, &job.args);
        // A trait's default: its body's first type parameter is `Self`.
        let subst: Vec<Ty> = match self.defaults.get(&job.name) {
            Some((target, n)) => std::iter::once(concrete(target, &job.args[..*n]))
                .chain(job.args[*n..].iter().cloned())
                .collect(),
            None => job.args,
        };
        let mut f = FnGen::new(
            subst.into(),
            params.iter().map(|p| self.val(p)).collect(),
            ret,
            false,
        );
        f.name = name;
        f.function_body(self, &def, &params, None)?;
        f.define(self, job.index)?;
        Ok(())
    }

    /// Globals of these types for printing (see `helpers::repr`), made
    /// the first time they are asked for.
    pub fn out_globals(&mut self, vals: [ValType; 4]) -> [u32; 4] {
        if let Some(globals) = self.out {
            return globals;
        }
        let globals = vals.map(|val| {
            self.m.add_global(
                GlobalType {
                    val_type: val,
                    mutable: true,
                    shared: false,
                },
                zero(val),
            )
        });
        for (i, global) in globals.iter().enumerate() {
            self.m.name_global(*global, format!("out.{i}"));
        }
        self.out = Some(globals);
        globals
    }

    /// The globals of the lists of what is owed (see `helpers::Owed`),
    /// made the first time they are asked for: each list's array and
    /// length (deferred, retired, and what a drop still has to drop), and
    /// the first failure of the drop running.
    pub fn owed_globals(&mut self) -> [u32; 7] {
        if let Some(globals) = self.owed {
            return globals;
        }
        let vals = [
            reference(rt::ty::owed_list),
            ValType::I32,
            reference(rt::ty::owed_list),
            ValType::I32,
            reference(rt::ty::owed_list),
            ValType::I32,
            reference(rt::ty::bytes),
        ];
        let globals = vals.map(|val| {
            self.m.add_global(
                GlobalType {
                    val_type: val,
                    mutable: true,
                    shared: false,
                },
                zero(val),
            )
        });
        self.owed = Some(globals);
        globals
    }

    /// The global holding the top-level function `name` (with type
    /// arguments `args`) as a value of type `ty`.
    pub fn fn_value(&mut self, name: &Rc<str>, args: Vec<Ty>, ty: &Ty) -> Result<u32, String> {
        let key = (name.clone(), args);
        if let Some(&global) = self.fn_values.get(&key) {
            return Ok(global);
        }
        let func = self.trampoline(name, key.1.clone(), ty)?;
        let (closure, _) = self.fn_types(ty);
        let text = fn_text(&self.fns[name]);
        let mut init = vec![wasm_encoder::Instruction::RefFunc(func)];
        init.extend(
            text.bytes()
                .map(|b| wasm_encoder::Instruction::I32Const(b.into())),
        );
        init.push(wasm_encoder::Instruction::ArrayNewFixed {
            array_type_index: rt::ty::bytes,
            array_size: text.len() as u32,
        });
        init.push(wasm_encoder::Instruction::StructNew(closure));
        let global = self.m.add_global(
            GlobalType {
                val_type: reference(closure),
                mutable: false,
                shared: false,
            },
            ConstExpr::extended(init),
        );
        self.m
            .name_global(global, format!("{}.value", instance_name(&key.0, &key.1)));
        self.fn_values.insert(key, global);
        Ok(global)
    }

    /// A closure of the top-level function `name` (with type arguments
    /// `args`) as a value: one that captures nothing and calls it.
    pub fn trampoline(&mut self, name: &Rc<str>, args: Vec<Ty>, ty: &Ty) -> Result<u32, String> {
        let key = (name.clone(), args);
        if let Some(&index) = self.trampolines.get(&key) {
            return Ok(index);
        }
        let (closure, func_ty) = self.fn_types(ty);
        let _ = closure;
        let target = self.instance(name, key.1.clone())?;
        let index = self.m.add_func(func_ty);
        self.m
            .name_func(index, format!("{}.value", instance_name(&key.0, &key.1)));
        self.trampolines.insert(key, index);
        let Ty::Fn(params, _) = ty else {
            return Err("not a function".into());
        };
        let mut f = Function::new([]);
        for i in 0..params.len() {
            f.instruction(&wasm_encoder::Instruction::LocalGet(i as u32 + 1));
        }
        f.instruction(&wasm_encoder::Instruction::Call(target));
        f.instruction(&wasm_encoder::Instruction::End);
        self.m.define_func(index, f);
        self.m.declare(index);
        Ok(index)
    }

    // Types.

    /// The WebAssembly type of a Squire type (concrete: no parameters).
    pub fn val(&mut self, ty: &Ty) -> ValType {
        match ty {
            // A Char is its code point.
            Ty::Nil | Ty::Bool | Ty::Char | Ty::Var(_) | Ty::Param(_) => ValType::I32,
            Ty::Int | Ty::Sized(_) => ValType::I64,
            Ty::Float => ValType::F64,
            Ty::Bytes => reference(rt::ty::buf),
            Ty::Str => reference(rt::ty::bytes),
            Ty::Range => reference(rt::ty::range),
            Ty::List(_) => match self.lower(ty) {
                Lowered::List { list, .. } => reference(list),
                _ => unreachable!(),
            },
            Ty::Fn(..) => reference(self.fn_types(ty).0),
            Ty::Named(..) | Ty::Tuple(_) => match self.lower(ty) {
                Lowered::Record { ty, .. } => reference(ty),
                Lowered::Enum { base, .. } => reference(base),
                _ => unreachable!(),
            },
        }
    }

    /// The struct (or for an enum, the tag struct) of a record or enum.
    pub fn lower(&mut self, ty: &Ty) -> Lowered {
        if let Some(lowered) = self.types.get(ty) {
            return lowered.clone();
        }
        let lowered = match ty {
            Ty::List(item) => match &**item {
                Ty::Str => Lowered::List {
                    list: rt::ty::list_str,
                    array: rt::ty::arr_str,
                },
                // Sized integers are i64s too.
                Ty::Int | Ty::Sized(_) => Lowered::List {
                    list: rt::ty::list_int,
                    array: rt::ty::arr_int,
                },
                Ty::Float => Lowered::List {
                    list: rt::ty::list_float,
                    array: rt::ty::arr_float,
                },
                Ty::Char => Lowered::List {
                    list: rt::ty::list_char,
                    array: rt::ty::arr_char,
                },
                item => {
                    let list = self.m.reserve_type();
                    let array = self.m.reserve_type();
                    let lowered = Lowered::List { list, array };
                    self.m.name_type(list, ty.to_string(), &["len", "items"]);
                    self.m.name_type(array, format!("{ty}.items"), &[]);
                    self.types.insert(ty.clone(), lowered.clone());
                    let item = self.val(item);
                    self.m.define_type(
                        array,
                        sub(
                            CompositeInnerType::Array(ArrayType(FieldType {
                                element_type: StorageType::Val(item),
                                mutable: true,
                            })),
                            true,
                            None,
                        ),
                    );
                    self.m.define_type(
                        list,
                        sub(
                            CompositeInnerType::Struct(StructType {
                                fields: vec![field(ValType::I32, true), field(reference(array), true)].into(),
                            }),
                            true,
                            None,
                        ),
                    );
                    return lowered;
                }
            },
            Ty::Fn(..) => {
                let (closure, func) = self.fn_types(ty);
                Lowered::Fn { closure, func }
            }
            // As a record whose fields are named 0, 1, and so on.
            Ty::Tuple(parts) => {
                let index = self.m.reserve_type();
                let fields: Vec<(Rc<str>, Ty)> = parts
                    .iter()
                    .enumerate()
                    .map(|(i, t)| (i.to_string().into(), t.clone()))
                    .collect();
                let lowered = Lowered::Record {
                    ty: index,
                    fields: fields.clone(),
                };
                self.types.insert(ty.clone(), lowered.clone());
                let vals: Vec<FieldType> = parts.iter().map(|t| field(self.val(t), false)).collect();
                self.m.define_type(
                    index,
                    sub(
                        CompositeInnerType::Struct(StructType { fields: vals.into() }),
                        true,
                        None,
                    ),
                );
                return lowered;
            }
            Ty::Named(name, args) => {
                let info = self.checker.type_info(name).expect("a known type");
                match &info.body {
                    Body::Record(fields) => {
                        let index = self.m.reserve_type();
                        let fields: Vec<(Rc<str>, Ty)> = fields
                            .iter()
                            .map(|(f, t)| (f.clone(), replace_params(t, args)))
                            .collect();
                        let lowered = Lowered::Record {
                            ty: index,
                            fields: fields.clone(),
                        };
                        let names: Vec<&str> = fields.iter().map(|(f, _)| &**f).collect();
                        self.m.name_type(index, ty.to_string(), &names);
                        self.types.insert(ty.clone(), lowered.clone());
                        // A class's `var` fields change.
                        let vals: Vec<FieldType> = fields
                            .iter()
                            .map(|(f, t)| field(self.val(t), info.class && info.vars.contains(f)))
                            .collect();
                        self.m.define_type(
                            index,
                            sub(
                                CompositeInnerType::Struct(StructType { fields: vals.into() }),
                                true,
                                None,
                            ),
                        );
                        return lowered;
                    }
                    Body::Enum(cases) => {
                        let base = self.m.reserve_type();
                        self.m.define_type(
                            base,
                            sub(
                                CompositeInnerType::Struct(StructType {
                                    fields: vec![field(ValType::I32, false)].into(),
                                }),
                                false,
                                None,
                            ),
                        );
                        // The cases' subtypes come right after, reserved
                        // before any type they hold is lowered.
                        let mut out = Vec::new();
                        for (case, holds) in cases {
                            let holds = holds
                                .as_ref()
                                .map(|t| (self.m.reserve_type(), replace_params(t, args)));
                            out.push((case.clone(), holds));
                        }
                        let lowered = Lowered::Enum {
                            base,
                            cases: out.clone(),
                        };
                        self.m.name_type(base, ty.to_string(), &["tag"]);
                        for (case, holds) in &out {
                            if let Some((index, _)) = holds {
                                self.m
                                    .name_type(*index, format!("{ty}.{case}"), &["tag", "value"]);
                            }
                        }
                        self.types.insert(ty.clone(), lowered.clone());
                        for (_, holds) in &out {
                            if let Some((index, held)) = holds {
                                let val = self.val(held);
                                self.m.define_type(
                                    *index,
                                    sub(
                                        CompositeInnerType::Struct(StructType {
                                            fields: vec![field(ValType::I32, false), field(val, false)]
                                                .into(),
                                        }),
                                        true,
                                        Some(base),
                                    ),
                                );
                            }
                        }
                        return lowered;
                    }
                }
            }
            _ => unreachable!("{ty} is not lowered to a GC type"),
        };
        self.types.insert(ty.clone(), lowered.clone());
        lowered
    }

    /// A function type's closure struct and code type.
    pub fn fn_types(&mut self, ty: &Ty) -> (u32, u32) {
        if let Some(Lowered::Fn { closure, func }) = self.types.get(ty) {
            return (*closure, *func);
        }
        let Ty::Fn(params, ret) = ty else {
            unreachable!("not a function type")
        };
        let closure = self.m.reserve_type();
        let func = self.m.reserve_type();
        self.m.name_type(closure, ty.to_string(), &["code"]);
        self.m.name_type(func, format!("{ty}.code"), &[]);
        self.types.insert(ty.clone(), Lowered::Fn { closure, func });
        self.m.define_type(
            closure,
            sub(
                CompositeInnerType::Struct(StructType {
                    fields: vec![
                        field(reference(func), false),
                        field(reference(rt::ty::bytes), false),
                    ]
                    .into(),
                }),
                false,
                None,
            ),
        );
        let mut vals = vec![reference(closure)];
        for p in params.iter() {
            vals.push(self.val(p));
        }
        let ret = self.val(ret);
        self.m.define_type(
            func,
            sub(
                CompositeInnerType::Func(wasm_encoder::FuncType::new(vals, [ret])),
                true,
                None,
            ),
        );
        (closure, func)
    }

    /// The struct a captured variable lives in.
    pub fn box_type(&mut self, val: ValType) -> u32 {
        if let Some(&index) = self.boxes.get(&val) {
            return index;
        }
        let index = self.m.struct_type(vec![field(val, true)], true, None);
        self.m
            .name_type(index, format!("box.{}", self.boxes.len() + 1), &["value"]);
        self.boxes.insert(val, index);
        index
    }

    /// The struct of a closure of `closure` type that captures `captures`.
    pub fn env_type(&mut self, closure: u32, func: u32, captures: Vec<ValType>) -> u32 {
        let key = (closure, captures);
        if let Some(&index) = self.envs.get(&key) {
            return index;
        }
        let mut fields = vec![
            field(reference(func), false),
            field(reference(rt::ty::bytes), false),
        ];
        fields.extend(key.1.iter().map(|v| field(*v, false)));
        let index = self.m.struct_type(fields, true, Some(closure));
        self.m
            .name_type(index, format!("env.{}", self.envs.len() + 1), &["code"]);
        self.env_fields.insert(index, key.1.clone());
        self.envs.insert(key, index);
        index
    }

    /// The type of field `field` of the closure environment `env`.
    pub fn env_field(&self, env: u32, field: u32) -> ValType {
        self.env_fields[&env][field as usize - 2]
    }
}

/// How a function value prints, as in the interpreter: `fn name(a, b)`,
/// or `fn(a, b)` for one without a name.
pub fn fn_text(def: &crate::ast::FnDef) -> String {
    let params: Vec<&str> = def.params.iter().map(|p| &*p.name).collect();
    match &def.name {
        Some(name) => format!("fn {name}({})", params.join(", ")),
        None => format!("fn({})", params.join(", ")),
    }
}

/// A copy of the top-level function `name` for type arguments `args`, as
/// the name section names it: `fib`, `List.map<Int, Str>`.
fn instance_name(name: &str, args: &[Ty]) -> String {
    if args.is_empty() {
        return name.to_string();
    }
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    format!("{name}<{}>", args.join(", "))
}

pub fn reference(index: u32) -> ValType {
    ValType::Ref(RefType {
        nullable: true,
        heap_type: HeapType::Concrete(index),
    })
}

fn field(val: ValType, mutable: bool) -> FieldType {
    FieldType {
        element_type: StorageType::Val(val),
        mutable,
    }
}

/// The zero of a WebAssembly type: what a local or global starts as.
pub fn zero(val: ValType) -> ConstExpr {
    match val {
        ValType::I32 => ConstExpr::i32_const(0),
        ValType::I64 => ConstExpr::i64_const(0),
        ValType::F64 => ConstExpr::f64_const(0.0.into()),
        ValType::Ref(r) => ConstExpr::ref_null(r.heap_type),
        _ => unreachable!(),
    }
}

/// `ty` with each type parameter replaced by `args`, and every unknown
/// left (a value no code looks at, like an empty list never used) as Nil.
pub fn concrete(ty: &Ty, args: &[Ty]) -> Ty {
    match ty {
        Ty::Param(i) => args.get(*i as usize).cloned().unwrap_or(Ty::Nil),
        Ty::Var(_) => Ty::Nil,
        Ty::List(item) => Ty::list(concrete(item, args)),
        Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|t| concrete(t, args)).collect()),
        Ty::Fn(params, ret) => Ty::func(
            params.iter().map(|p| concrete(p, args)).collect(),
            concrete(ret, args),
        ),
        Ty::Named(name, a) => Ty::Named(name.clone(), a.iter().map(|t| concrete(t, args)).collect()),
        ty => ty.clone(),
    }
}

/// Match `pattern` (a type with parameters) against `actual`, noting what
/// each parameter is.
fn bind(pattern: &Ty, actual: &Ty, out: &mut [Option<Ty>]) {
    match (pattern, actual) {
        (Ty::Param(i), ty) => {
            if let Some(slot) = out.get_mut(*i as usize)
                && slot.is_none()
            {
                *slot = Some(ty.clone());
            }
        }
        (Ty::List(a), Ty::List(b)) => bind(a, b, out),
        (Ty::Tuple(a), Ty::Tuple(b)) => {
            for (a, b) in a.iter().zip(b.iter()) {
                bind(a, b, out);
            }
        }
        (Ty::Fn(ap, ar), Ty::Fn(bp, br)) => {
            for (a, b) in ap.iter().zip(bp.iter()) {
                bind(a, b, out);
            }
            bind(ar, br, out);
        }
        (Ty::Named(_, aa), Ty::Named(_, ba)) => {
            for (a, b) in aa.iter().zip(ba.iter()) {
                bind(a, b, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
