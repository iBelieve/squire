//! The compiler: a checked Squire program to WebAssembly with GC. The code
//! generator is written in Squire (`lang/parser/compiling.sq` and what it
//! uses); this gives it the runtime and what the prover found ([`given`]).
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
//! | a record | a GC struct; small integers and Bools take only their own size in it, and the compiler orders its fields (`shapes.sq`) |
//! | an enum, Option, Result | a GC struct holding a tag, and a subtype for each case that holds a value, its fields kept as a record's |
//!
//! References are all nullable, so locals need no initializer; the only
//! null a program sees is a local a resource was moved out of.
//!
//! Resources drop as in the interpreter (`frames.sq`): each block keeps a
//! frame of the locals owning one, dropped the last first as it ends, or
//! as `return`, `break`, `continue` or `?` leaves it. Moving a resource
//! (`let`, `own` arguments, a block's value, a field) nulls the local it
//! was in. A resource made just to be lent to a call, read or shown drops
//! right after. What a field held drops as it is replaced, unless
//! something still uses it: then once nothing does ([`crate::interp`]'s
//! `lend`). A global's old value drops when the program ends. Each is kept
//! in a list of what is owed until then (`Owed` in `dropping.sq`). A failing drop does
//! not stop the others: each runs in a `try_table`, and the first failure
//! is thrown once all ran.
//!
//! The interpreter and the compiler stay in lock step. The interpreter is
//! the reference: the test programs in `lang/programs` run both ways and
//! must print the same, as their `.out` files say, and together they must
//! use every form of syntax and every operator and built-in with every
//! kind of value the checker lets it take (`coverage`). [`crate::builtins::BUILTINS`]
//! has how the interpreter runs each built-in, and `builtin_code.sq` how it
//! compiles.
//!
//! What a program can get wrong at run time (an index out of range, an Int
//! overflowing) throws the runtime's `fail` exception, which `run` returns
//! as its error. Unlike the interpreter, a compiled program has no step or
//! depth limit: an endless loop runs until it is stopped, and endless
//! recursion traps when the stack runs out.

#[cfg(test)]
mod coverage;
pub(crate) mod given;
#[cfg(not(target_arch = "wasm32"))]
pub mod plain;
mod rt;
#[cfg(test)]
mod stream_tests;
#[cfg(test)]
pub(crate) mod tests;

use crate::ast::{Block, FnDef, Stmt, StmtKind};
use crate::check::Checker;
use crate::front::wire::{Given, Making};
use crate::prove::{Proofs, Which};
use std::collections::HashMap;
use std::rc::Rc;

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
pub fn build(source: &str, refuse_todo: bool, refuse_mistakes: bool) -> Result<Vec<u8>, String> {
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
    let blocks = [&prelude.block, &program];
    let proved = Proved::new(&checker, &blocks, Some((&[], Which::All)));
    if refuse_mistakes && let Some(error) = crate::diag::mistake(&proved.proofs) {
        return Err(error);
    }
    proved.compile(&checker, &blocks, Making::Program)
}

/// Compile the file of a world (see [`crate::module`]) to a core module:
/// the runtime and the file, importing and exporting what the world does
/// under the core names `names` gives (`lang/parser/world_code.sq` has the glue). `wit-component`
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
    let proved = Proved::new(checker, &blocks, prove);
    if let Some(error) = crate::diag::mistake(&proved.proofs) {
        return Err(error);
    }
    proved.compile(checker, &blocks, Making::World(given::boundary(desc, names)))
}

/// The contracts of the last of `blocks` (all checked by `checker`, which
/// recorded them), and those that compiled code does not check. `roots` are
/// the functions that other code calls.
pub(crate) fn proofs(checker: &Checker, blocks: &[Block], roots: &[Rc<str>], which: Which) -> Proofs {
    let all: Vec<&Block> = blocks.iter().collect();
    Proved::new(checker, &all, Some((roots, which))).proofs
}

/// Compile the last of `blocks` (all checked by `checker`, which recorded
/// them) to run its tests, which `making` has ([`given::tests`]): a core
/// module like a program's ([`module`]), but instead of `run` it exports
/// [`test_export`]`(i)` for each test, which sets the file's `let`s and
/// `var`s and then runs that test, each in an instance of its own.
///
/// Nothing stands in for an import of the file's world, so calling it fails
/// the test, but a top-level `let` that needs one (a driver's device) only
/// stays unset: see [`crate::testing`].
///
/// If `making` says that it is `marked`, every number, Bool and byte that
/// `secret(x)` makes a secret goes through the import [`MARKS`]`.hide`, an
/// `(i64) -> i64`, and every one that `reveal()` gives through `show`. They are
/// to give what they get, but can note that it is a secret, or none any more.
pub(crate) fn test_module(checker: &Checker, blocks: &[Block], making: Making) -> Result<Vec<u8>, String> {
    let all: Vec<&Block> = blocks.iter().collect();
    Proved::new(checker, &all, None).compile(checker, &all, making)
}

/// The functions of a program, and what the prover says of its contracts.
struct Proved {
    /// The top-level functions, by name (methods as `Type.name`, an impl's too,
    /// and those that a type gets from a trait's default).
    fns: HashMap<Rc<str>, Rc<FnDef>>,
    proofs: Proofs,
}

impl Proved {
    /// With `prove`, the functions that other code calls, compiled code does
    /// not make the checks that are proved.
    fn new(checker: &Checker, blocks: &[&Block], prove: Option<(&[Rc<str>], Which)>) -> Proved {
        let mut fns = HashMap::new();
        let mut traits = HashMap::new();
        for stmt in blocks.iter().flat_map(|block| &block.stmts) {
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
        for stmt in blocks.iter().flat_map(|block| &block.stmts) {
            let StmtKind::Impl(def) = &stmt.kind else { continue };
            for method in &def.methods {
                fns.insert(method.name.clone().expect("named"), method.clone());
            }
            let methods = traits.get(&def.trait_name).map_or(&[][..], |t| &t.methods);
            for method in methods.iter().filter(|m| m.default) {
                let name = format!("{}.{}", def.target, method.def.method_name());
                fns.entry(name.into()).or_insert_with(|| method.def.clone());
            }
        }
        let proofs = prove.map_or_else(Proofs::default, |(roots, which)| {
            // Code may redefine the prelude's own functions.
            let prelude = (blocks.first().into_iter().flat_map(|block| &block.stmts))
                .filter_map(|stmt| match &stmt.kind {
                    StmtKind::Fn(def) => Some(Rc::as_ptr(def)),
                    _ => None,
                })
                .collect();
            crate::prove::prove(checker, &fns, &prelude, blocks, roots, which)
        });
        Proved { fns, proofs }
    }

    /// The module of the program that `checker` checked last, which is `blocks`.
    fn compile(&self, checker: &Checker, blocks: &[&Block], making: Making) -> Result<Vec<u8>, String> {
        checker.module(&Given {
            runtime: given::runtime(),
            consts: given::consts(&checker.built)?,
            proofs: given::proofs(&self.proofs, &self.fns, blocks),
            making,
        })
    }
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
