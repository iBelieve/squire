//! The compiler: a checked Squire program to WebAssembly with GC.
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
//! | `List<T>` | a GC struct: its length, and a GC array with room for more; small integers take only their own size in it (`List<U16>` has an array of i16) |
//! | a function value | a GC struct with a typed function reference and how it prints, and a subtype per closure holding what it captured |
//! | a record | a GC struct; small integers and Bools take only their own size in it, and the compiler orders its fields (`layout`) |
//! | an enum, Option, Result | a GC struct holding a tag, and a subtype for each case that holds a value, its fields kept as a record's |
//!
//! References are all nullable, so locals need no initializer; the only
//! null a program sees is a local a resource was moved out of.
//!
//! Resources drop as in the interpreter (`func`): each block keeps a
//! frame of the locals owning one, dropped the last first as it ends, or
//! as `return`, `break`, `continue` or `?` leaves it. Moving a resource
//! (`let`, `own` arguments, a block's value, a field) nulls the local it
//! was in. A resource made just to be lent to a call, read or shown drops
//! right after. What a field held drops as it is replaced, unless
//! something still uses it: then once nothing does ([`crate::interp`]'s
//! `lend`). A global's old value drops when the program ends. Each is kept
//! in a list of what is owed until then (`helpers::Owed`). A failing drop does
//! not stop the others: each runs in a `try_table`, and the first failure
//! is thrown once all ran.
//!
//! The interpreter and the compiler stay in lock step. The interpreter is
//! the reference: the test programs in `lang/programs` run both ways and
//! must print the same, as their `.out` files say, and together they must
//! use every form of syntax and every operator and built-in with every
//! kind of value the checker lets it take (`coverage`). A built-in is
//! one entry in [`crate::builtins::BUILTINS`] holding how the
//! interpreter runs it and how this compiles it ([`builtins`]).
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
mod layout;
mod module;
#[cfg(not(target_arch = "wasm32"))]
pub mod plain;
mod resolve;
pub mod rt;
mod secrets;
mod split;
pub mod started;
pub(crate) mod stream;
mod suspend;
mod wit;
mod wit_stream;

use crate::ast::{At, Block, Callee, Expr, FnDef, Holds, Mutable, Stmt, StmtKind, TypeBody, TypeExpr, UnOp};
use crate::check::{Body, Checker, replace_params};
use crate::prove::{Proofs, Which};
use crate::types::{Eff, Ty, Width};
pub use func::FnGen;
use layout::{Field, Layout};
use module::{Code, ModuleBuilder, sub};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use wasm_encoder::{
    ArrayType, CompositeInnerType, FieldType, GlobalType, HeapType, RefType, StorageType, StructType, ValType,
};

/// What compiled code does with the checks in it: of contracts (`requires`,
/// `ensures`, `where` and `invariant`), indexes and numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Check each as the program runs. The compiler is quick.
    Debug,
    /// Leave out those that the prover ([`crate::prove`]) shows to pass,
    /// and refuse a contract that is never true somewhere. That takes longer.
    Release,
}

/// Compile `source` to a component in the `squire:console/app` world: its
/// `run` runs the program, printing through the console.
pub fn component(source: &str) -> Result<Vec<u8>, String> {
    let module = module(source)?;
    Ok(component_from(&module))
}

/// Compile `source` to a core module: the runtime and the program, which
/// imports the console's `print` and exports `run`, `memory` and
/// `cabi_realloc` as the component model expects.
///
/// A `todo()` in it compiles (and fails when it runs), except in CI
/// ([`crate::diag::in_ci`]), which refuses it.
pub fn module(source: &str) -> Result<Vec<u8>, String> {
    build(source, crate::diag::in_ci(), true)
}

/// Compile `source` as [`module`] does; with `refuse_todo`, a `todo()`
/// in it is an error, and with `refuse_mistakes`, a contract that is never
/// true somewhere, which the tests make on purpose to see it fail.
pub(crate) fn build(source: &str, refuse_todo: bool, refuse_mistakes: bool) -> Result<Vec<u8>, String> {
    // A file that names a world is a component of that world, with
    // exports and imports (`crate::module`), which squire-mkimage compiles.
    // Here, a program is its top-level code.
    match crate::package::Source::from(source).header()? {
        crate::module::Header::Program => {}
        crate::module::Header::World(world) => {
            return Err(format!(
                "this file is a component of the world {world}: squire build compiles programs (top-level code, no world line) for now, and squire-mkimage compiles a world's file with the world"
            ));
        }
        crate::module::Header::Uses(_) => {
            return Err(
                "this file uses interfaces, so it is an app with imports: squire build compiles programs (no use lines) for now, and squire-mkimage compiles a file with use lines"
                    .into(),
            );
        }
        crate::module::Header::Package(package, _) => {
            return Err(format!(
                "this file is a component in package {package}: squire build compiles programs for now, and squire-mkimage compiles a file with a package line"
            ));
        }
    }
    let (mut checker, prelude) = Checker::new();
    let program = checker
        .code(source, 1, None)
        .map_err(|refusal| refusal.message())?
        .block;
    let embed = crate::package::Source::from(source).embed();
    crate::comptime::build(&mut checker, &[&prelude.block, &program], Some(embed))
        .map_err(|e| format!("type error: {e}"))?;
    if refuse_todo && let Some(error) = crate::diag::todo_error(&checker) {
        return Err(error);
    }
    let mut c = Compiler::new(&checker, &[&prelude.block, &program], Some((&[], Which::All)));
    if refuse_mistakes && let Some(error) = crate::diag::mistake(&c.proofs) {
        return Err(error);
    }
    c.program(&program)?;
    c.m.finish(true)
}

/// Compile the file of a world (see [`crate::module`]) to a core module:
/// the runtime and the file, importing and exporting what the world does
/// under the core names `names` gives (`wit` has the glue). `wit-component`
/// makes it a component with the world, as for any core module.
pub fn world_module(
    desc: &crate::module::Descriptor,
    names: &crate::module::CoreNames,
    profile: Profile,
) -> Result<Vec<u8>, String> {
    if names.imports.len() != desc.imports.len() || names.exports.len() != desc.exports.len() {
        return Err("the world's core names do not match its functions".into());
    }
    let checked = crate::module::check_world(desc)?;
    let checker = &checked.checker;
    if crate::diag::in_ci()
        && let Some(error) = crate::diag::todo_error(checker)
    {
        return Err(error);
    }
    let blocks: Vec<&Block> = checked.blocks.iter().collect();
    let roots = desc.called_by_glue();
    let prove = (profile == Profile::Release).then_some((&roots[..], Which::All));
    let mut c = Compiler::new(checker, &blocks, prove);
    if let Some(error) = crate::diag::mistake(&c.proofs) {
        return Err(error);
    }
    // The imports first: the file's top-level code may call them. These are
    // each exported resource's intrinsics.
    let mut intrinsics = HashMap::new();
    for resource in &names.resources {
        use crate::abi::Core;
        let sigs: [(&str, &[Core], &[Core]); 3] = [
            ("resource-new", &[Core::I32], &[Core::I32]),
            ("resource-rep", &[Core::I32], &[Core::I32]),
            ("resource-drop", &[Core::I32], &[]),
        ];
        let made = sigs.map(|(what, params, results)| {
            let name = format!("[{what}]{}", resource.name);
            wit::import(&mut c, &resource.module, name, params, results)
        });
        intrinsics.insert(resource.index, made);
    }
    let streams = names.streams.iter().enumerate().map(|(k, names)| {
        let stream = desc.squire_type(&crate::abi::AbiType::Stream(k as u32));
        wit_stream::Kind::new(&mut c, names, &stream)
    });
    let streams = streams.collect();
    let glue = wit::Glue {
        desc,
        intrinsics,
        streams,
    };
    let mut imports = Vec::new();
    let mut glue_fns = Vec::new();
    for (func, (module, name)) in desc.imports.iter().zip(&names.imports) {
        let (params, results) = glue.lowered_signature(func);
        let name = match func.is_async {
            true => format!("[async-lower]{name}"),
            false => name.clone(),
        };
        imports.push(wit::import(&mut c, module, name, &params, &results));
        let squire: Vec<ValType> = func.params.iter().map(|t| c.val(&desc.squire_type(t))).collect();
        let ret = func.result.as_ref().map_or(Ty::Nil, |t| desc.squire_type(t));
        let ret = c.val(&ret);
        let ty = c.m.func_type(squire, vec![ret]);
        let index = c.m.add_func(ty);
        c.m.name_func(index, func.name.as_str());
        c.host_imports.push(index);
        glue_fns.push(index);
    }
    // `print` prints on the world's console, as in the interpreter.
    c.m.print_to(crate::module::console(desc).map(|i| imports[i]));
    for ((func, import), index) in desc.imports.iter().zip(&imports).zip(&glue_fns) {
        glue.import(&mut c, func, *import, *index)?;
    }
    for k in 0..desc.streams.len() {
        for call in crate::module::StreamCall::ALL {
            let (params, ret) = glue.stream_call_type(k, call);
            let params = params.iter().map(|t| c.val(t)).collect();
            let ret = c.val(&ret);
            let ty = c.m.func_type(params, vec![ret]);
            let index = c.m.add_func(ty);
            debug_assert_eq!(c.host_imports.len(), desc.stream_call(k, call));
            c.host_imports.push(index);
            glue.stream_call(&mut c, k, call, index)?;
        }
    }
    let file = checked.blocks.last().expect("the file");
    let main = c.main(file, false)?;
    if c.main_suspends {
        return Err("a module's top-level code cannot suspend".into());
    }
    let (start, try_start) = wit::start(&mut c, main);
    // The top-level code also runs as the instance starts, if the world
    // exports the lifecycle (as every file's does): its error fails it.
    if let Some(name) = &names.lifecycle {
        let (export, post) = glue.lifecycle(&mut c, try_start)?;
        c.m.export_func(name, export);
        c.m.export_func(&format!("cabi_post_{name}"), post);
    }
    for (func, name) in desc.exports.iter().zip(&names.exports) {
        let fn_name = Rc::from(desc.export_name(func).as_str());
        let target = c.instance(&fn_name, vec![], vec![])?;
        // An async export that can suspend runs as tasks, as one does that
        // starts some, or passes a stream: that is written after it returned.
        let global = &checker.globals()[&fn_name];
        let tasks = global.scheme.suspends() || global.starts || desc.passes_stream(func);
        let target = match tasks {
            true => {
                let params = func.params.iter().map(|t| c.val(&desc.squire_type(t))).collect();
                let ret = func.result.as_ref().map_or(Ty::Nil, |t| desc.squire_type(t));
                let ret = c.val(&ret);
                let (module, method) = match name.split_once('#') {
                    Some((interface, method)) => (interface, method),
                    None => ("$root", name.as_str()),
                };
                let returned = wit::import(
                    &mut c,
                    &format!("[export]{module}"),
                    format!("[task-return]{method}"),
                    &glue.returned_signature(func),
                    &[],
                );
                wit::Target::Tasks(c.as_task(&func.name, target, params, ret), returned)
            }
            false => wit::Target::Call(target),
        };
        glue.export(&mut c, func, name, target, start)?;
    }
    for resource in &names.resources {
        let dtor = glue.dtor(&mut c, resource.index)?;
        c.m.export_func(&resource.dtor, dtor);
    }
    for k in 0..desc.streams.len() {
        glue.define_stream(&mut c, k)?;
    }
    while let Some(job) = c.jobs.pop() {
        c.generate(job)?;
    }
    // What the runtime waits for async imports with, and runs async
    // exports.
    if desc.imports.iter().chain(&desc.exports).any(|f| f.is_async) {
        for (name, func) in [
            ("[waitable-set-new]", rt::func::waitable_set_new),
            ("[waitable-set-poll]", rt::func::waitable_set_poll),
            ("[waitable-set-drop]", rt::func::waitable_set_drop),
            ("[waitable-join]", rt::func::waitable_join),
            ("[subtask-drop]", rt::func::subtask_drop),
            ("[context-get-0]", rt::func::context_get),
            ("[context-set-0]", rt::func::context_set),
            ("[future-new-unit]bell", rt::func::future_new),
            ("[async-lower][future-read-unit]bell", rt::func::future_read),
            ("[async-lower][future-write-unit]bell", rt::func::future_write),
            ("[future-drop-readable-unit]bell", rt::func::future_drop_read),
            ("[future-drop-writable-unit]bell", rt::func::future_drop_write),
        ] {
            c.m.import(func, "$root", name);
        }
    }
    // Names would make a component's WebAssembly 10 to 20% larger.
    c.m.finish(false)
}

/// The contracts of the last of `blocks` (all checked by `checker`, which
/// recorded them), and those that compiled code does not check. `roots` are
/// the functions that other code calls.
pub(crate) fn proofs(checker: &Checker, blocks: &[Block], roots: &[Rc<str>], which: Which) -> Proofs {
    let all: Vec<&Block> = blocks.iter().collect();
    Compiler::new(checker, &all, Some((roots, which))).proofs
}

/// Compile the last of `blocks` (all checked by `checker`, which recorded
/// them) to run its `tests`: a core module like a program's ([`module`]),
/// but instead of `run` it exports [`test_export`]`(i)` for each test,
/// which sets the file's `let`s and `var`s and then runs that test, each
/// in an instance of its own.
///
/// `imports` are those of the file's world. Nothing stands in for one, so
/// calling it fails the test, but a top-level `let` that needs one (a
/// driver's device) only stays unset: see [`crate::testing`].
///
/// With `marked`, every number, Bool and byte that `secret(x)` makes a
/// secret goes through the import [`MARKS`]`.hide`, an `(i64) -> i64`, and
/// every one that `reveal()` gives through `show`. They are to give what
/// they get, but can note that it is a secret, or none any more.
pub(crate) fn test_module(
    checker: &Checker,
    blocks: &[Block],
    tests: &[&Stmt],
    imports: &[TestImport],
    marked: bool,
) -> Result<Vec<u8>, String> {
    let all: Vec<&Block> = blocks.iter().collect();
    let mut c = Compiler::new(checker, &all, None);
    if marked {
        use crate::abi::Core::I64;
        c.marks = Some(["hide", "show"].map(|name| wit::import(&mut c, MARKS, name.into(), &[I64], &[I64])));
    }
    c.missing_imports(imports);
    let file = blocks.last().expect("the file");
    let lets = crate::testing::lets(file);
    c.define_globals(&lets);
    let mut setup = Parts::default();
    for stmt in lets {
        let mut one = c.parts(&[stmt], "let")?;
        for part in &mut one.funcs {
            *part = c.unless_missing(*part, stmt)?;
        }
        setup.extend(one);
    }
    let end = c.drop_part()?;
    for (i, test) in tests.iter().enumerate() {
        let mut parts = setup.clone();
        parts.extend(c.parts(&[*test], &format!("test.{i}"))?);
        parts.funcs.extend(end);
        let suspends = parts.suspends;
        let main = c.join(&format!("test.{i}"), parts);
        c.run_export(&test_export(i), main, suspends);
    }
    while let Some(job) = c.jobs.pop() {
        c.generate(job)?;
    }
    c.m.finish(true)
}

/// The module of the imports of a marked [`test_module`].
pub const MARKS: &str = "squire:secrets/marks";

/// The names a top-level `let` or `var` defines. `_` is none: no code can
/// read it, and each may have a type of its own.
pub(crate) fn let_names(stmt: &Stmt) -> Vec<&Rc<str>> {
    match &stmt.kind {
        StmtKind::Let(name, ..) if &**name != "_" => vec![name],
        StmtKind::Unpack(pattern, _) => pattern.names(),
        _ => Vec::new(),
    }
}

/// The export of a [`test_module`] that runs test `i`, of `run`'s type.
pub fn test_export(i: usize) -> String {
    format!("test-{i}")
}

/// An import of a file's world, for [`test_module`]: what it takes and
/// gives, and the error calling it is.
pub(crate) struct TestImport {
    pub params: Vec<Ty>,
    pub result: Ty,
    pub error: String,
}

/// The functions a program's top-level statements are compiled to, to be
/// called in turn, and whether one can suspend.
#[derive(Clone, Default)]
struct Parts {
    funcs: Vec<u32>,
    suspends: bool,
}

impl Parts {
    fn extend(&mut self, more: Parts) {
        self.funcs.extend(more.funcs);
        self.suspends |= more.suspends;
    }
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

/// An export's function, run as tasks (see [`Compiler::as_task`]).
pub struct AsTask {
    /// The function a call runs.
    pub run: u32,
    /// The globals for the arguments.
    pub args: Vec<u32>,
    /// The global for the result.
    pub result: u32,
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
    /// An enum: the struct holding the tag, and its cases.
    Enum { base: u32, cases: Vec<Case> },
}

/// An enum's case: its name, and what it holds, if it holds anything.
pub type Case = (Rc<str>, Option<CaseBody>);

/// What a constant case holds (see [`Compiler::constant_case`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Constant {
    Nothing,
    /// A nil, a Bool or a Char, as code has it.
    Small(i32),
    /// The constant case in this global.
    Case(u32),
}

/// What a case holds: its subtype of the enum's struct has, after the
/// tag, a field for each value.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseBody {
    /// The subtype.
    pub ty: u32,
    pub holds: Holds<Ty>,
}

impl CaseBody {
    /// Each value it holds: its field in the subtype, and its type.
    pub fn fields(&self) -> impl Iterator<Item = (u32, &Ty)> {
        (1..).zip(self.holds.types())
    }

    /// The type of the one value it holds, if it has no named fields.
    pub fn one(&self) -> Result<&Ty, String> {
        match &self.holds {
            Holds::One(ty) => Ok(ty),
            _ => Err("a case with named fields, where one value goes".into()),
        }
    }
}

/// How many locals one part of `main` gets before the next part starts.
const MAIN_PART_LOCALS: usize = 1000;

/// What a generated function is: a copy of a top-level function for some
/// type arguments, and whether each of its effect parameters suspends (a
/// function given a function that suspends suspends itself: see
/// [`crate::types::Eff`]).
struct Job {
    name: Rc<str>,
    args: Vec<Ty>,
    effs: Vec<bool>,
    /// Whether it is for calls that are right for all it asks of them, so
    /// that it does not check that.
    right: bool,
    index: u32,
}

/// Which copy of a top-level function: its name, type arguments and
/// effect arguments (see [`Job`]).
type Inst = (Rc<str>, Vec<Ty>, Vec<bool>);

pub struct Compiler<'a> {
    pub checker: &'a Checker,
    pub m: ModuleBuilder,
    /// The top-level functions, by name (methods as `Type.name`, an
    /// impl's too).
    pub fns: HashMap<Rc<str>, Rc<FnDef>>,
    /// The prelude's own functions (the first block's), which code may
    /// redefine: those the compiler knows the meaning of.
    pub prelude: std::collections::HashSet<*const FnDef>,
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
    /// In a [`test_module`] whose file has imports, the global set to 1 by
    /// an error a `let` may stay unset for: calling an import, or reading
    /// a global that is unset for that.
    missing: Option<u32>,
    /// There, for each top-level variable, a global: whether it is unset
    /// for that.
    pub unset: HashMap<Rc<str>, u32>,
    /// Top-level `let`s of an integer literal that has its value before
    /// any code can run (only definitions come before it): each read is
    /// that number, as the i64 it is held as.
    pub consts: HashMap<Rc<str>, i64>,
    /// Binding sites whose variable lives in a box.
    pub boxed: HashSet<usize>,
    /// The `var`s whose lists are held in locals, and their sizes (see
    /// [`split`]).
    pub split: HashMap<usize, u32>,
    types: HashMap<Ty, Lowered>,
    boxes: HashMap<ValType, u32>,
    envs: HashMap<(u32, Vec<ValType>), u32>,
    /// Whether `main` can suspend: then the program runs as tasks.
    main_suspends: bool,
    /// The frames of functions that can suspend, by their locals' types.
    frames: HashMap<Vec<ValType>, u32>,
    /// What each closure environment struct captures, by field (from 2).
    env_fields: HashMap<u32, Vec<ValType>>,
    instances: HashMap<(Inst, bool), u32>,
    trampolines: HashMap<Inst, u32>,
    /// Each top-level function's value, made once, so that it equals
    /// itself (as in the interpreter): a global holding its closure.
    fn_values: HashMap<Inst, u32>,
    /// The globals holding enum cases that never differ, by struct type,
    /// tag and what they hold (see [`Compiler::constant_case`]).
    constant_cases: HashMap<(u32, i32, Constant), u32>,
    pub helpers: HashMap<(&'static str, Ty), u32>,
    /// The contracts that cannot fail, which are not checked.
    pub proofs: Proofs,
    jobs: Vec<Job>,
    /// The globals printing writes text with (`helpers::repr`).
    out: Option<[u32; 4]>,
    /// Whether the program defines a resource type: only then does code
    /// keep track of what it owes a drop to later.
    pub resources: bool,
    /// For a world's file, the function calling each import, which
    /// `__host(i, ...)` calls (see `wit`).
    pub host_imports: Vec<u32>,
    /// The functions `wit` generates for each type that needs one.
    pub wit_helpers: HashMap<(&'static str, String), u32>,
    /// In a [`test_module`] that a tool watches the time of: the imports that
    /// a secret goes through as it is made, and as it is revealed.
    pub marks: Option<[u32; 2]>,
    /// How many closures so far, to name each (`f.fn#3`).
    pub closures: u32,
    /// Each function looked at, if it is small enough to compile in place.
    small: HashMap<(*const FnDef, bool), Option<Rc<func::Small>>>,
    /// Whether the program starts tasks: only then does code that waits have a
    /// way to stop there.
    pub starts: bool,
}

impl<'a> Compiler<'a> {
    /// With `prove`, the functions that other code calls, compiled code does
    /// make the checks that are proved.
    fn new(checker: &'a Checker, blocks: &[&'a Block], prove: Option<(&[Rc<str>], Which)>) -> Compiler<'a> {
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
                let Some(t) = traits.get(&def.trait_name) else {
                    continue;
                };
                let target = checker.impl_target(def);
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
        let split = split::split(all.iter().copied());
        let boxed = resolve::boxed(all, blocks);
        // The prelude's is there only if a function takes or gives one.
        let resources = blocks.iter().flat_map(|b| &b.stmts).any(|s| match &s.kind {
            StmtKind::Type(def) => {
                matches!(def.body, TypeBody::Resource(_)) && &*def.name != crate::check::STREAM
            }
            StmtKind::Fn(def) if !def.receiver.as_ref().is_some_and(names_stream) => {
                let params = def.params.iter().filter_map(|p| p.ty.as_ref());
                params.chain(&def.ret).any(names_stream)
            }
            _ => false,
        });
        let prelude = blocks
            .first()
            .into_iter()
            .flat_map(|block| &block.stmts)
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Fn(def) => Some(Rc::as_ptr(def)),
                _ => None,
            })
            .collect();
        let proofs = prove.map_or_else(Proofs::default, |(roots, which)| {
            crate::prove::prove(checker, &fns, &prelude, blocks, roots, which)
        });
        Compiler {
            checker,
            proofs,
            m: ModuleBuilder::default(),
            fns,
            prelude,
            defaults,
            globals: HashMap::new(),
            global_set: HashMap::new(),
            missing: None,
            unset: HashMap::new(),
            consts: HashMap::new(),
            boxed,
            split,
            types: HashMap::new(),
            boxes: HashMap::new(),
            envs: HashMap::new(),
            frames: HashMap::new(),
            main_suspends: false,
            starts: started::starts(blocks),
            env_fields: HashMap::new(),
            instances: HashMap::new(),
            trampolines: HashMap::new(),
            fn_values: HashMap::new(),
            constant_cases: HashMap::new(),
            helpers: HashMap::new(),
            jobs: Vec::new(),
            out: None,
            resources,
            host_imports: Vec::new(),
            wit_helpers: HashMap::new(),
            marks: None,
            closures: 0,
            small: HashMap::new(),
        }
    }

    /// Compile the program: `main` runs its top-level statements, and the
    /// `run` export calls it, returning what it threw as its error.
    fn program(&mut self, program: &Block) -> Result<(), String> {
        let main = self.main(program, true)?;
        self.run_export("run", main, self.main_suspends || self.starts);
        while let Some(job) = self.jobs.pop() {
            self.generate(job)?;
        }
        Ok(())
    }

    /// `main`, running the program's top-level statements (its tests are
    /// left out), and then, if `drop_globals` (the program ends there),
    /// dropping what its globals hold.
    fn main(&mut self, program: &Block, drop_globals: bool) -> Result<u32, String> {
        let is_test = |s: &&Stmt| matches!(s.kind, StmtKind::Test(..));
        let mut stmts: Vec<&Stmt> = program.stmts.iter().filter(|s| !is_test(s)).collect();
        // The consts first: they have their values before any code runs.
        stmts.sort_by_key(|s| !s.comptime);
        self.define_globals(&stmts);
        let mut parts = self.parts(&stmts, "main")?;
        // Then what the globals hold drops.
        if drop_globals {
            parts.funcs.extend(self.drop_part()?);
        }
        self.main_suspends |= parts.suspends;
        Ok(self.join("main", parts))
    }

    /// The globals the top-level statements `stmts` define.
    fn define_globals(&mut self, stmts: &[&Stmt]) {
        for stmt in stmts {
            for name in let_names(stmt) {
                let ty = self.checker.globals()[name].scheme.ty.clone();
                let ty = self.checker.plain(&concrete(&ty, &[]));
                self.define_global(name, ty);
                let set = self.m.add_global(
                    GlobalType {
                        val_type: ValType::I32,
                        mutable: true,
                        shared: false,
                    },
                    &[zero(ValType::I32)],
                );
                self.m.name_global(set, format!("{name}.set"));
                self.global_set.insert(name.clone(), set);
                if self.missing.is_some() {
                    let unset = self.flag(&format!("{name}.unset"));
                    self.unset.insert(name.clone(), unset);
                }
            }
        }
        self.consts = constants(self.checker, stmts);
        // A const's number has its value before any code runs.
        for (name, value) in self.checker.built.iter() {
            if let Some((_, n)) = value.int() {
                self.consts.insert(name.clone(), ints::repr(n));
            }
        }
        self.consts
            .retain(|name, _| self.globals.get(name).is_some_and(|(_, ty)| ty.width().is_some()));
    }

    /// Add the global that holds `name`, a value of type `ty`.
    pub(super) fn define_global(&mut self, name: &Rc<str>, ty: Ty) -> u32 {
        let val = self.val(&ty);
        let index = self.m.add_global(
            GlobalType {
                val_type: val,
                mutable: true,
                shared: false,
            },
            &[zero(val)],
        );
        self.m.name_global(index, name.to_string());
        self.globals.insert(name.clone(), (index, ty));
        index
    }

    /// Functions running `stmts`, top-level statements, named after `name`.
    fn parts(&mut self, mut stmts: &[&Stmt], name: &str) -> Result<Parts, String> {
        // The top-level statements share nothing but globals, so a long
        // program's go in several functions, which `main` calls in turn:
        // each statement's temporaries are locals, and a function can
        // have only so many.
        let main_ty = self.m.func_type(vec![], vec![]);
        let mut parts = Parts::default();
        while !stmts.is_empty() {
            let part = self.m.add_func(main_ty);
            let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, true);
            f.name = format!("{name}.{}", parts.funcs.len() + 1);
            // A part that may hold code that suspends can.
            if stmts.iter().any(|s| f.stmt_has_sites(self, &s.kind)) {
                f.begin_suspending();
            }
            let mut n = 0;
            while n < stmts.len() && f.locals() < MAIN_PART_LOCALS {
                f.top_level(self, std::slice::from_ref(stmts[n]))?;
                n += 1;
            }
            stmts = &stmts[n..];
            if f.can_suspend() {
                f.end_suspending(self, None)?;
                parts.suspends = true;
            }
            f.define(self, part)?;
            parts.funcs.push(part);
        }
        Ok(parts)
    }

    /// A function dropping what the globals hold, if they can hold a
    /// resource.
    fn drop_part(&mut self) -> Result<Option<u32>, String> {
        if !self.resources {
            return Ok(None);
        }
        let ty = self.m.func_type(vec![], vec![]);
        let part = self.m.add_func(ty);
        let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, true);
        f.name = "main.drop".into();
        f.drop_globals(self)?;
        f.define(self, part)?;
        Ok(Some(part))
    }

    /// A function named `name` calling `parts` in turn.
    fn join(&mut self, name: &str, parts: Parts) -> u32 {
        let Parts { funcs, suspends } = parts;
        // Of the runtime's type, which `run_program` calls.
        let main = self.m.add_func(rt::ty::main_fn);
        self.m.name_func(main, name);
        let mut code = Vec::new();
        for (k, part) in funcs.into_iter().enumerate() {
            use wasm_encoder::{BlockType, Instruction as I};
            if !suspends {
                code.push(I::Call(part));
                continue;
            }
            // Resuming, the parts before the one that suspended are done.
            code.extend([
                I::GlobalGet(rt::global::main_part),
                I::I32Const(k as i32),
                I::I32LeU,
                I::If(BlockType::Empty),
                I::I32Const(k as i32),
                I::GlobalSet(rt::global::main_part),
                I::Call(part),
                I::GlobalGet(rt::global::mode),
                I::I32Const(1),
                I::I32Eq,
                I::If(BlockType::Empty),
                I::Return,
                I::End,
                I::End,
            ]);
        }
        self.m.define_func(main, Code::func([], &code));
        if suspends {
            self.m.declare(main);
        }
        main
    }

    /// For [`test_module`], a function for each of `imports` that fails
    /// with its error, having set the global `missing`.
    fn missing_imports(&mut self, imports: &[TestImport]) {
        use wasm_encoder::Instruction as I;
        if imports.is_empty() {
            return;
        }
        let missing = self.flag("test.missing");
        self.missing = Some(missing);
        for import in imports {
            let params = import.params.iter().map(|t| self.val(t)).collect();
            let result = self.val(&import.result);
            let ty = self.m.func_type(params, vec![result]);
            let index = self.m.add_func(ty);
            let (number, at, text) = self.m.text(import.error.as_bytes());
            let code = [
                I::I32Const(1),
                I::GlobalSet(missing),
                I::I32Const(number as i32),
                I::I32Const(at as i32),
                I::I32Const(import.error.len() as i32),
                I::Call(text),
                I::Call(rt::func::fail),
                I::Unreachable,
            ];
            self.m.define_func(index, Code::func([], &code));
            self.host_imports.push(index);
        }
    }

    /// A global that is 0 or 1, and starts as 0.
    fn flag(&mut self, name: &str) -> u32 {
        let flag = self.m.add_global(
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            &[zero(ValType::I32)],
        );
        self.m.name_global(flag, name);
        flag
    }

    /// A function calling `part`, the code of the `let` `stmt`, which fails
    /// if `part` does, unless that set `missing`: then the `let` stays
    /// unset.
    fn unless_missing(&mut self, part: u32, stmt: &Stmt) -> Result<u32, String> {
        use wasm_encoder::{BlockType, Instruction as I};
        let Some(missing) = self.missing else {
            return Ok(part);
        };
        let ty = self.m.func_type(vec![], vec![]);
        let index = self.m.add_func(ty);
        let mut f = FnGen::new(Rc::new([]), vec![], Ty::Nil, true);
        f.name = "let.try".into();
        let failed = f.local(reference(rt::ty::bytes));
        f.guarded(self, failed, |f| {
            f.emit(I::Call(part));
            Ok(())
        })?;
        f.emit(I::GlobalGet(missing));
        f.emit(I::I32Eqz);
        f.open(I::If(BlockType::Empty));
        f.throw_first(failed);
        f.emit(I::Else);
        for name in let_names(stmt) {
            f.emit(I::I32Const(1));
            f.emit(I::GlobalSet(self.unset[name]));
        }
        f.close();
        f.emit(I::I32Const(0));
        f.emit(I::GlobalSet(missing));
        f.define(self, index)?;
        Ok(index)
    }

    /// A function of the runtime's type for a call's `main` that calls
    /// `target` with the arguments in globals, and leaves its result in
    /// another: for an export that can suspend. Every call of it uses them,
    /// but only at once: as it starts, and as it is done.
    fn as_task(&mut self, name: &str, target: u32, params: Vec<ValType>, ret: ValType) -> AsTask {
        use wasm_encoder::Instruction as I;
        let global = |c: &mut Compiler, val: ValType| {
            c.m.add_global(
                GlobalType {
                    val_type: val,
                    mutable: true,
                    shared: false,
                },
                &[zero(val)],
            )
        };
        let args: Vec<u32> = params.into_iter().map(|val| global(self, val)).collect();
        for (i, arg) in args.iter().enumerate() {
            self.m.name_global(*arg, format!("{name}.arg.{i}"));
        }
        let result = global(self, ret);
        self.m.name_global(result, format!("{name}.result"));
        let run = self.m.add_func(rt::ty::main_fn);
        self.m.name_func(run, format!("{name}.task"));
        // Resuming, the arguments are the target's to restore: these go
        // in again, unused.
        let mut code: Vec<I> = args.iter().map(|arg| I::GlobalGet(*arg)).collect();
        code.extend([I::Call(target), I::GlobalSet(result)]);
        self.m.define_func(run, Code::func([], &code));
        self.m.declare(run);
        AsTask { run, args, result }
    }

    /// The export `name`, running `main`:
    /// `run(args: list<string>) -> result<_, string>`, as the canonical ABI
    /// lowers it: the arguments' address and length in, the result's
    /// address out.
    fn run_export(&mut self, name: &str, main: u32, suspends: bool) {
        use wasm_encoder::{BlockType, Catch, Instruction as I};
        let run = self.m.add_func(rt::ty::run);
        self.m.name_func(run, name);
        let bytes = ValType::Ref(RefType {
            nullable: true,
            heap_type: HeapType::Concrete(rt::ty::bytes),
        });
        let mut code = vec![
            I::Block(BlockType::Result(bytes)),
            I::TryTable(
                BlockType::Empty,
                vec![Catch::One {
                    tag: rt::tag::fail,
                    label: 0,
                }]
                .into(),
            ),
        ];
        // A program that can suspend runs as tasks.
        if suspends {
            code.extend([I::RefFunc(main), I::Call(rt::func::run_program)]);
        } else {
            code.push(I::Call(main));
        }
        code.extend([
            I::End,
            I::Call(rt::func::ok_result),
            I::Return,
            I::End,
            I::Call(rt::func::err_result),
        ]);
        self.m.define_func(run, Code::func([], &code));
        self.m.export_func(name, run);
    }

    /// The function for the top-level function `name` with type arguments
    /// `args`, made the first time it is asked for.
    pub fn instance(&mut self, name: &Rc<str>, args: Vec<Ty>, effs: Vec<bool>) -> Result<u32, String> {
        self.copy(name, args, effs, false)
    }

    /// The same: if `right`, for calls that are right for all it asks.
    pub fn copy(
        &mut self,
        name: &Rc<str>,
        args: Vec<Ty>,
        effs: Vec<bool>,
        right: bool,
    ) -> Result<u32, String> {
        let key = ((name.clone(), args, effs), right);
        if let Some(&index) = self.instances.get(&key) {
            return Ok(index);
        }
        let (params, ret) = self.signature(name, &key.0.1)?;
        let params: Vec<ValType> = params.iter().map(|p| self.val(p)).collect();
        let ret = self.val(&ret);
        let ty = self.m.func_type(params, vec![ret]);
        let index = self.m.add_func(ty);
        self.instances.insert(key.clone(), index);
        let ((name, args, effs), right) = key;
        self.jobs.push(Job {
            name,
            args,
            effs,
            right,
            index,
        });
        Ok(index)
    }

    /// The parameter and result types of `name` with type arguments `args`.
    fn signature(&self, name: &str, args: &[Ty]) -> Result<(Vec<Ty>, Ty), String> {
        let scheme = &self.checker.globals()[name].scheme;
        match concrete(&self.checker.plain(&scheme.ty), args) {
            Ty::Fn(params, ret, _) => Ok((params.to_vec(), (*ret).clone())),
            ty => Err(format!("{name} is a {ty}, not a function")),
        }
    }

    /// The type arguments of the top-level function `name` where its type
    /// is `ty` (a concrete instance of its scheme).
    pub fn type_args(&self, name: &str, ty: &Ty) -> Vec<Ty> {
        let scheme = &self.checker.globals()[name].scheme;
        let mut args = vec![None; scheme.params.len()];
        bind(&self.checker.plain(&scheme.ty), ty, &mut args);
        args.into_iter().map(|a| a.unwrap_or(Ty::Nil)).collect()
    }

    /// The effect arguments of the top-level function `name` where its
    /// type is `ty` (concrete): whether each function it is given, by its
    /// effect parameter, suspends.
    pub fn effect_args(&self, name: &str, ty: &Ty) -> Vec<bool> {
        let scheme = &self.checker.globals()[name].scheme;
        let mut effs = vec![false; scheme.effects as usize];
        if let (Ty::Fn(params, ret, _), Ty::Fn(actual, actual_ret, _)) = (&scheme.ty, ty) {
            for (p, a) in params.iter().zip(actual.iter()) {
                bind_effects(p, a, &mut effs);
            }
            bind_effects(ret, actual_ret, &mut effs);
        }
        effs
    }

    /// What each type parameter in the body of the top-level function
    /// `name` stands for, with type arguments `args`.
    fn body_types(&self, name: &str, args: &[Ty]) -> Vec<Ty> {
        match self.defaults.get(name) {
            // A trait's default: its body's first type parameter is `Self`.
            Some((target, n)) => std::iter::once(concrete(target, &args[..*n]))
                .chain(args[*n..].iter().cloned())
                .collect(),
            None => args.to_vec(),
        }
    }

    /// Fail if the prover left the function `name` out, taking it for one that
    /// nothing calls.
    pub fn expected(&self, name: &str) -> Result<(), String> {
        match self.proofs.covers(&self.fns[name]) {
            true => Ok(()),
            false => Err(format!("the prover did not expect a call of {name}")),
        }
    }

    fn generate(&mut self, job: Job) -> Result<(), String> {
        self.expected(&job.name)?;
        let def = self.fns[&job.name].clone();
        let (params, ret) = self.signature(&job.name, &job.args)?;
        let name = instance_name(&job.name, &job.args);
        let subst = self.body_types(&job.name, &job.args);
        if crate::ast::writes_stream(&def).is_some() {
            let body_name = format!("{name}.writer");
            return stream::function(self, &name, job.index, &params, &ret, |c, index, vals, ret| {
                let writer = vals.len() as u32 - 1;
                let mut f = FnGen::new(subst.into(), vals, ret, false);
                f.name = body_name;
                f.effs = job.effs.into();
                f.writer = Some(writer);
                f.right = job.right.then(|| def.clone());
                f.function_body(c, &def, &params, None)?;
                f.define(c, index)
            });
        }
        let mut f = FnGen::new(
            subst.into(),
            params.iter().map(|p| self.val(p)).collect(),
            ret,
            false,
        );
        f.name = name;
        f.is_code_of(&job.name);
        f.effs = job.effs.into();
        f.right = job.right.then(|| def.clone());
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
                &[zero(val)],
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
    /// length (unowned, retired, and what a drop still has to drop), and
    /// the first failure of the drop running.
    pub fn owed_globals(&mut self) -> [u32; 7] {
        use rt::global as g;
        [
            g::owed_unowned,
            g::owed_unowned_len,
            g::owed_retired,
            g::owed_retired_len,
            g::owed_work,
            g::owed_work_len,
            g::drop_error,
        ]
    }

    /// The global holding the top-level function `name` (with type
    /// arguments `args`) as a value of type `ty`.
    pub fn fn_value(&mut self, name: &Rc<str>, args: Vec<Ty>, ty: &Ty) -> Result<u32, String> {
        let effs = self.effect_args(name, ty);
        let key = (name.clone(), args, effs);
        if let Some(&global) = self.fn_values.get(&key) {
            return Ok(global);
        }
        let func = self.trampoline(name, key.1.clone(), ty)?;
        let (closure, _) = self.fn_types(ty);
        let text = self.fns[name].shown();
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
            &init,
        );
        self.m
            .name_global(global, format!("{}.value", instance_name(&key.0, &key.1)));
        self.fn_values.insert(key, global);
        Ok(global)
    }

    /// The global holding the case `tag` of an enum, which holds a
    /// constant: every such value is the same, so the program makes it once,
    /// as it starts. `base` is the enum's struct, and `ty` the case's.
    pub fn constant_case(&mut self, base: u32, ty: u32, tag: i32, holds: Constant) -> u32 {
        if let Some(&global) = self.constant_cases.get(&(ty, tag, holds)) {
            return global;
        }
        let mut init = vec![wasm_encoder::Instruction::I32Const(tag)];
        match holds {
            Constant::Nothing => {}
            Constant::Small(n) => init.push(wasm_encoder::Instruction::I32Const(n)),
            Constant::Case(global) => init.push(wasm_encoder::Instruction::GlobalGet(global)),
        }
        init.push(wasm_encoder::Instruction::StructNew(ty));
        let global = self.m.add_global(
            GlobalType {
                val_type: reference(base),
                mutable: false,
                shared: false,
            },
            &init,
        );
        let holds_name = match holds {
            Constant::Nothing => String::new(),
            Constant::Small(n) => format!(".{n}"),
            Constant::Case(global) => format!(".case.{global}"),
        };
        self.m.name_global(global, format!("case.{ty}.{tag}{holds_name}"));
        self.constant_cases.insert((ty, tag, holds), global);
        global
    }

    /// The constant that the instruction `i` alone pushes, if a constant
    /// case can hold it.
    pub fn constant(&self, i: &wasm_encoder::Instruction) -> Option<Constant> {
        match *i {
            wasm_encoder::Instruction::I32Const(n) => Some(Constant::Small(n)),
            wasm_encoder::Instruction::GlobalGet(global)
                if self.constant_cases.values().any(|&case| case == global) =>
            {
                Some(Constant::Case(global))
            }
            _ => None,
        }
    }

    /// A closure of the top-level function `name` (with type arguments
    /// `args`) as a value: one that captures nothing and calls it.
    pub fn trampoline(&mut self, name: &Rc<str>, args: Vec<Ty>, ty: &Ty) -> Result<u32, String> {
        let effs = self.effect_args(name, ty);
        let key = (name.clone(), args, effs);
        if let Some(&index) = self.trampolines.get(&key) {
            return Ok(index);
        }
        let (closure, func_ty) = self.fn_types(ty);
        let _ = closure;
        let target = self.instance(name, key.1.clone(), key.2.clone())?;
        let index = self.m.add_func(func_ty);
        self.m
            .name_func(index, format!("{}.value", instance_name(&key.0, &key.1)));
        self.trampolines.insert(key, index);
        let Ty::Fn(params, ..) = ty else {
            return Err("not a function".into());
        };
        let mut code: Vec<_> = (0..params.len())
            .map(|i| wasm_encoder::Instruction::LocalGet(i as u32 + 1))
            .collect();
        code.push(wasm_encoder::Instruction::Call(target));
        self.m.define_func(index, Code::func([], &code));
        self.m.declare(index);
        Ok(index)
    }

    // Types.

    /// The WebAssembly type of a Squire type (concrete: no parameters).
    pub fn val(&mut self, ty: &Ty) -> ValType {
        match ty.open() {
            Ty::Secret(_) => unreachable!("a secret is never of a secret"),
            // A Char is its code point.
            Ty::Nil | Ty::Bool | Ty::Char | Ty::Var(_) | Ty::Param(_) => ValType::I32,
            Ty::Int | Ty::Sized(_) => ValType::I64,
            Ty::Float => ValType::F64,
            Ty::U8x16 | Ty::Mask16 => ValType::V128,
            Ty::Bytes => reference(rt::ty::buf),
            Ty::Str => reference(rt::ty::bytes),
            Ty::Range => reference(rt::ty::range),
            Ty::Writer => reference(rt::ty::writer),
            Ty::Started => reference(rt::ty::task),
            // An Iter is no value: its code is compiled where it is used.
            Ty::Iter(..) => ValType::I32,
            Ty::List(_) => match self.lower(ty) {
                Lowered::List { list, .. } => reference(list),
                _ => unreachable!(),
            },
            Ty::Fn(..) => reference(self.fn_types(ty).0),
            Ty::Lent(ty) => self.val(ty),
            Ty::Named(..) | Ty::Tuple(_) => match self.lower(ty) {
                Lowered::Record { ty, .. } => reference(ty),
                Lowered::Enum { base, .. } => reference(base),
                _ => unreachable!(),
            },
        }
    }

    /// The struct (or for an enum, the tag struct) of a record or enum.
    pub fn lower(&mut self, ty: &Ty) -> Lowered {
        if ty.has_lent() {
            return self.lower_lent(ty);
        }
        let erased = ty.erased();
        let ty = &erased;
        if let Some(lowered) = self.types.get(ty) {
            return lowered.clone();
        }
        let lowered = match ty {
            Ty::List(item) => match item.open() {
                Ty::Str => Lowered::List {
                    list: rt::ty::list_str,
                    array: rt::ty::arr_str,
                },
                Ty::Sized(Width::U8 | Width::S8) => Lowered::List {
                    list: rt::ty::list_8,
                    array: rt::ty::bytes,
                },
                Ty::Sized(Width::U16 | Width::S16) => Lowered::List {
                    list: rt::ty::list_16,
                    array: rt::ty::arr_16,
                },
                Ty::Char | Ty::Sized(Width::U32 | Width::S32) => Lowered::List {
                    list: rt::ty::list_32,
                    array: rt::ty::arr_32,
                },
                Ty::Int | Ty::Sized(Width::U64 | Width::S64) => Lowered::List {
                    list: rt::ty::list_int,
                    array: rt::ty::arr_int,
                },
                Ty::Float => Lowered::List {
                    list: rt::ty::list_float,
                    array: rt::ty::arr_float,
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
                                fields: vec![
                                    field(ValType::I32, true),
                                    field(reference(array), true),
                                    // How many loops are walking it, and what else
                                    // has its items (`helpers::WALKERS`).
                                    field(ValType::I32, true),
                                ]
                                .into(),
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
                let fields = parts.iter().map(|t| Field::new(t, self.val(t), false)).collect();
                self.m.define_struct(index, Layout::new(fields, 0), true, None);
                return lowered;
            }
            Ty::Named(name, args) => {
                let info = self.checker.type_info(name).expect("a known type");
                match &info.body {
                    Body::Refined(_) => unreachable!("code runs with what it is made of"),
                    Body::Record(fields) => {
                        let index = self.m.reserve_type();
                        let fields: Vec<(Rc<str>, Ty)> = fields
                            .iter()
                            .map(|(f, t)| (f.clone(), self.checker.plain(&replace_params(t, args))))
                            .collect();
                        let lowered = Lowered::Record {
                            ty: index,
                            fields: fields.clone(),
                        };
                        let names: Vec<&str> = fields.iter().map(|(f, _)| &**f).collect();
                        self.m.name_type(index, ty.to_string(), &names);
                        self.types.insert(ty.clone(), lowered.clone());
                        // A class's `var` fields change.
                        let fields = fields
                            .iter()
                            .map(|(f, t)| Field::new(t, self.val(t), info.class && info.vars.contains(f)))
                            .collect();
                        self.m.define_struct(index, Layout::new(fields, 0), true, None);
                        return lowered;
                    }
                    Body::Enum(cases) => {
                        let base = self.m.reserve_type();
                        let tag = Field::tag(cases.len());
                        self.m.define_struct(base, Layout::new(vec![tag], 1), false, None);
                        // The cases' subtypes come right after, reserved
                        // before any type they hold is lowered.
                        let mut out = Vec::new();
                        for (case, holds) in cases {
                            let body = (*holds != Holds::Nothing).then(|| CaseBody {
                                ty: self.m.reserve_type(),
                                holds: holds.map(|t| self.checker.plain(&replace_params(t, args))),
                            });
                            out.push((case.clone(), body));
                        }
                        let lowered = Lowered::Enum {
                            base,
                            cases: out.clone(),
                        };
                        self.m.name_type(base, ty.to_string(), &["tag"]);
                        for (case, body) in &out {
                            if let Some(body) = body {
                                let mut names = vec!["tag"];
                                match &body.holds {
                                    Holds::Fields(fields) => names.extend(fields.iter().map(|(f, _)| &**f)),
                                    _ => names.push("value"),
                                }
                                self.m.name_type(body.ty, format!("{ty}.{case}"), &names);
                            }
                        }
                        self.types.insert(ty.clone(), lowered.clone());
                        for (_, body) in &out {
                            if let Some(body) = body {
                                let mut fields = vec![tag];
                                for held in body.holds.types() {
                                    fields.push(Field::new(held, self.val(held), false));
                                }
                                self.m
                                    .define_struct(body.ty, Layout::new(fields, 1), true, Some(base));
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

    /// [`Self::lower`], for a type that says what in it is lent: the same
    /// data, where the types of the parts say it too.
    fn lower_lent(&mut self, ty: &Ty) -> Lowered {
        let lowered = self.lower(&ty.erased());
        // One resource, or list of them, is lent as a whole.
        let inner = match ty {
            Ty::Lent(ty) if matches!(**ty, Ty::List(_)) || self.checker.is_resource(ty) => return lowered,
            Ty::Lent(ty) => ty,
            ty => ty,
        };
        let part = |part: Ty| match ty {
            Ty::Lent(_) if self.checker.affine(&part) => Ty::lent(&part),
            _ => part,
        };
        let body = match inner {
            Ty::Named(name, args) => {
                let info = self.checker.type_info(name).expect("a known type");
                Some((&info.body, args))
            }
            _ => None,
        };
        let of = |ty: &Ty, args: &[Ty]| part(self.checker.plain(&replace_params(ty, args)));
        match (lowered, inner, body) {
            (Lowered::Record { ty, fields }, Ty::Tuple(parts), _) => Lowered::Record {
                ty,
                fields: (fields.into_iter().zip(parts.iter()))
                    .map(|((name, _), ty)| (name, part(ty.clone())))
                    .collect(),
            },
            (Lowered::Record { ty, .. }, _, Some((Body::Record(fields), args))) => Lowered::Record {
                ty,
                fields: fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), of(ty, args)))
                    .collect(),
            },
            (Lowered::Enum { base, cases }, _, Some((Body::Enum(declared), args))) => Lowered::Enum {
                base,
                cases: (cases.into_iter().zip(declared))
                    .map(|((name, body), (_, holds))| {
                        let body = body.map(|body| CaseBody {
                            ty: body.ty,
                            holds: holds.map(|ty| of(ty, args)),
                        });
                        (name, body)
                    })
                    .collect(),
            },
            (lowered, ..) => lowered,
        }
    }

    /// Note, in the type arguments `types` of a call of the function `name`
    /// with `args`, those that stand for what the call is lent, although the
    /// parameter is `own`: dropping it there ends that use.
    pub fn lend_args(&self, name: &str, args: &[&At<Expr>], types: &mut [Ty]) {
        let Ty::Fn(params, ..) = &self.checker.globals()[name].scheme.ty else {
            return;
        };
        for ((param, own), arg) in params.iter().zip(func::owns(&self.fns[name])).zip(args) {
            if own && arg.is_lent() {
                self.lend_param(param, types);
            }
        }
    }

    /// The same for what the Iter that is its parameter `at` gives, which
    /// that only lends.
    pub fn lend_items(&self, name: &str, at: usize, types: &mut [Ty]) {
        if let Ty::Fn(params, ..) = &self.checker.globals()[name].scheme.ty {
            self.lend_param(&params[at], types);
        }
    }

    fn lend_param(&self, param: &Ty, types: &mut [Ty]) {
        for (i, ty) in types.iter_mut().enumerate() {
            if param.has_param(i as u32) && self.checker.affine(ty) && !ty.has_lent() {
                *ty = Ty::lent(ty);
            }
        }
    }

    /// A function type's closure struct and code type.
    pub fn fn_types(&mut self, ty: &Ty) -> (u32, u32) {
        // A function value is the same whether it suspends or not.
        let erased = ty.erased();
        let ty = &erased;
        if let Some(Lowered::Fn { closure, func }) = self.types.get(ty) {
            return (*closure, *func);
        }
        let Ty::Fn(params, ret, _) = ty else {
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

    /// The struct holding the locals of a function that suspended, of
    /// these types (see `suspend`).
    pub fn frame_type(&mut self, locals: Vec<ValType>) -> u32 {
        if let Some(&index) = self.frames.get(&locals) {
            return index;
        }
        let fields = locals.iter().map(|v| field(*v, false)).collect();
        let index = self.m.struct_type(fields, true, None);
        self.frames.insert(locals, index);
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

/// Whether the type `te` names Stream.
fn names_stream(te: &TypeExpr) -> bool {
    match te {
        TypeExpr::Named(name, args) => &**name == crate::check::STREAM || args.iter().any(names_stream),
        TypeExpr::Fn(params, ret, _) => params.iter().chain(ret.as_deref()).any(names_stream),
        TypeExpr::Tuple(parts) => parts.iter().any(names_stream),
        TypeExpr::Lent(ty) => names_stream(ty),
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
pub fn zero(val: ValType) -> wasm_encoder::Instruction<'static> {
    use wasm_encoder::Instruction as I;
    match val {
        ValType::I32 => I::I32Const(0),
        ValType::I64 => I::I64Const(0),
        ValType::F64 => I::F64Const(0.0.into()),
        ValType::V128 => I::V128Const(0),
        ValType::Ref(r) => I::RefNull(r.heap_type),
        _ => unreachable!(),
    }
}

/// `ty` with each type parameter replaced by `args`, and every unknown
/// left (a value no code looks at, like an empty list never used) as Nil.
pub fn concrete(ty: &Ty, args: &[Ty]) -> Ty {
    concrete_in(ty, args, &[])
}

/// [`concrete`], and each effect as whether it suspends, given whether
/// each effect parameter does (`effs`): [`Eff::Suspends`] or never.
pub fn concrete_in(ty: &Ty, args: &[Ty], effs: &[bool]) -> Ty {
    match ty {
        Ty::Param(i) => args.get(*i as usize).cloned().unwrap_or(Ty::Nil),
        Ty::Var(_) => Ty::Nil,
        Ty::List(item) => Ty::list(concrete_in(item, args, effs)),
        Ty::Iter(item, eff) => Ty::iter_eff(
            concrete_in(item, args, effs),
            match eff.suspends_with(effs) {
                true => Eff::Suspends,
                false => Eff::never(),
            },
        ),
        Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|t| concrete_in(t, args, effs)).collect()),
        Ty::Fn(params, ret, eff) => Ty::func_eff(
            params.iter().map(|p| concrete_in(p, args, effs)).collect(),
            concrete_in(ret, args, effs),
            match eff.suspends_with(effs) {
                true => Eff::Suspends,
                false => Eff::never(),
            },
        ),
        Ty::Named(name, a) => Ty::Named(
            name.clone(),
            a.iter().map(|t| concrete_in(t, args, effs)).collect(),
        ),
        Ty::Lent(inner) => Ty::lent(&concrete_in(inner, args, effs)),
        ty => ty.clone(),
    }
}

/// Match the effects of `pattern` (a type in a function's scheme) against
/// `actual`'s (concrete), noting which effect parameters suspend.
fn bind_effects(pattern: &Ty, actual: &Ty, out: &mut [bool]) {
    match (pattern, actual) {
        (Ty::Lent(a), b) => bind_effects(a, b, out),
        (a, Ty::Lent(b)) => bind_effects(a, b, out),
        (Ty::List(a), Ty::List(b)) => bind_effects(a, b, out),
        (Ty::Iter(a, ae), Ty::Iter(b, be)) => {
            if let Eff::Params(ps) = ae
                && be.suspends_with(&[])
            {
                for p in ps.iter() {
                    if let Some(slot) = out.get_mut(*p as usize) {
                        *slot = true;
                    }
                }
            }
            bind_effects(a, b, out)
        }
        (Ty::Tuple(a), Ty::Tuple(b)) => {
            for (a, b) in a.iter().zip(b.iter()) {
                bind_effects(a, b, out);
            }
        }
        (Ty::Fn(ap, ar, ae), Ty::Fn(bp, br, be)) => {
            if let Eff::Params(ps) = ae
                && be.suspends_with(&[])
            {
                for p in ps.iter() {
                    if let Some(slot) = out.get_mut(*p as usize) {
                        *slot = true;
                    }
                }
            }
            for (a, b) in ap.iter().zip(bp.iter()) {
                bind_effects(a, b, out);
            }
            bind_effects(ar, br, out);
        }
        (Ty::Named(_, aa), Ty::Named(_, ba)) => {
            for (a, b) in aa.iter().zip(ba.iter()) {
                bind_effects(a, b, out);
            }
        }
        _ => {}
    }
}

/// Match `pattern` (a type with parameters) against `actual`, noting what
/// each parameter is.
fn bind(pattern: &Ty, actual: &Ty, out: &mut [Option<Ty>]) {
    match (pattern, actual) {
        (Ty::Lent(a), Ty::Lent(b)) => bind(a, b, out),
        (Ty::Param(i), ty) => {
            if let Some(slot) = out.get_mut(*i as usize)
                && slot.is_none()
            {
                *slot = Some(ty.clone());
            }
        }
        (Ty::Lent(a), b) => bind(a, b, out),
        (a, Ty::Lent(b)) => bind(a, b, out),
        (Ty::List(a), Ty::List(b)) => bind(a, b, out),
        (Ty::Iter(a, _), Ty::Iter(b, _)) => bind(a, b, out),
        (Ty::Tuple(a), Ty::Tuple(b)) => {
            for (a, b) in a.iter().zip(b.iter()) {
                bind(a, b, out);
            }
        }
        (Ty::Fn(ap, ar, _), Ty::Fn(bp, br, _)) => {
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
mod stream_tests;
#[cfg(test)]
pub(crate) mod tests;

/// What `Side.cases().len()` or `Side.Word.index()` gives, if `e` is one: the
/// definition of the enum says it.
fn case_number(checker: &Checker, e: &Expr) -> Option<i64> {
    let cases = |of: &str| match &checker.type_info(of)?.body {
        Body::Enum(cases) => Some(cases),
        _ => None,
    };
    let Expr::Method(on, name, _, callee) = e else {
        return None;
    };
    let number = match (&on.node, callee) {
        (Expr::Method(_, _, _, Callee::Cases(of)), Callee::Builtin) if &**name == "len" => cases(of)?.len(),
        (Expr::Case(case), Callee::CaseIndex) => {
            let full = case.full();
            let (of, name) = full.rsplit_once('.')?;
            cases(of)?.iter().position(|(case, _)| **case == *name)?
        }
        _ => return None,
    };
    i64::try_from(number).ok()
}

/// The top-level `let`s of a program (`stmts`) that are integer constants: an
/// integer literal or what [`case_number`] knows, defined once, with only definitions before it, so no
/// code can read it before it has its value.
fn constants(checker: &Checker, stmts: &[&Stmt]) -> HashMap<Rc<str>, i64> {
    let mut defined: HashMap<&str, usize> = HashMap::new();
    for stmt in stmts {
        let names = match &stmt.kind {
            StmtKind::Let(name, ..) => vec![name],
            StmtKind::Unpack(pattern, _) => pattern.names(),
            _ => Vec::new(),
        };
        for name in names {
            *defined.entry(&**name).or_default() += 1;
        }
    }
    let mut consts = HashMap::new();
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) | StmtKind::Fn(_) => {}
            StmtKind::Let(name, _, value, Mutable(false)) if defined[&**name] == 1 => {
                let n = match &value.node {
                    Expr::Int(n, _) => *n,
                    Expr::Unary(UnOp::Neg, inner) => match &inner.node {
                        Expr::Int(n, _) => -*n,
                        _ => break,
                    },
                    value => match case_number(checker, value) {
                        Some(n) => n.into(),
                        None => break,
                    },
                };
                consts.insert(name.clone(), ints::repr(n));
            }
            _ => break,
        }
    }
    consts
}
