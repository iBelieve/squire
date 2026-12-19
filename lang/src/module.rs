//! A Squire file as a component (the language roadmap's "modules as
//! components" step, first cut): the file names a WIT world, defines a
//! function for each function the world exports, and calls the world's
//! imports as static functions of a type per interface
//! (`Console.print("hi")`): an imported interface is not a value.
//!
//! ```text
//! world squire:todo/service
//!
//! var items: List<Item> = []
//!
//! fn add(text: Str) -> Item {
//!     let item = Item { id: u32(items.len() + 1), text: text, done: false }
//!     items.push(item)
//!     Console.print("added {item.id}")
//!     item
//! }
//! ```
//!
//! The host tool (`squire-mkimage`) turns the WIT world into a
//! [`Descriptor`] (the world's types and functions in Squire's terms,
//! `crate::wit`) and checks the file against it, so a file that does not
//! type-check never makes it into an image. Then the WebAssembly GC
//! compiler compiles it, with glue for each import and export
//! (`crate::compile::world_module`). Or the interpreter runs it: the host
//! tool packs the descriptor, with the file, into the interpreter's core
//! module (`lang/runtime`), with glue for each import and export, and
//! [`Module`] is what runs in there. Both run the file the same way: its
//! top-level code on the first call of an export, and an error printed on
//! the console, if the world imports it, before the component traps.
//!
//! WIT names become Squire's: `wall-clock` is `wall_clock` as a value or
//! function and `WallClock` as a type, and a WIT record `item` or variant
//! `shape` is a Squire `record Item` or `enum Shape`, its cases
//! capitalized too. WIT's integers are all `Int` for now, checked as they
//! cross (see [`crate::abi`]); tuples, flags and resources are not
//! supported yet.

use crate::abi::{AbiType, TypeDef};
use crate::ast::{Block, StmtKind};
use crate::check::{Checker, Kind};
use crate::interp::{Flow, HostFn, Interp, PrintFn, is_place};
use crate::parser::parse;
use crate::session::PRELUDE;
use crate::types::{Scheme, Ty, Width};
use crate::value::Value;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::rc::Rc;

/// The function the generated code calls an import through:
/// `__host(index, args...)`. Code in the file cannot call it.
pub const HOST: &str = "__host";

/// A module's world, in Squire's terms: what the host tool packs into the
/// component with the file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Descriptor {
    /// The Squire file.
    pub source: String,
    /// The records and variants its imports and exports use.
    pub types: Vec<TypeDef>,
    pub imports: Vec<Func>,
    pub exports: Vec<Func>,
}

/// A function the world imports or exports.
#[derive(Debug, Clone, PartialEq)]
pub struct Func {
    /// The interface's Squire name (`console`), for a function of an
    /// interface; none for a function of the world itself. An import of
    /// an interface is a static function of the type of that name
    /// (`Console.print`); an export is a function of the file, whichever
    /// interface it is in.
    pub interface: Option<String>,
    /// The function's Squire name (`wait_for`).
    pub name: String,
    pub params: Vec<AbiType>,
    pub result: Option<AbiType>,
    /// Whether WIT says it is an `async func`: calling an async import
    /// suspends, and only an async export can suspend.
    pub is_async: bool,
}

/// Squire's words, which a WIT name cannot become.
const KEYWORDS: &[&str] = &[
    "let", "var", "fn", "record", "enum", "match", "if", "else", "while", "for", "in", "return", "break",
    "continue", "true", "false", "nil", "self",
];

/// A WIT name (`wall-clock`) as a Squire value or function name
/// (`wall_clock`).
pub fn value_name(wit: &str) -> Result<String, String> {
    let name = wit.replace('-', "_");
    if KEYWORDS.contains(&name.as_str()) {
        return Err(format!(
            "{wit} is a Squire keyword, so it cannot name a function or value"
        ));
    }
    Ok(name)
}

/// A WIT name (`wall-clock`), or the value name made of one
/// (`wall_clock`), as a Squire type or case name (`WallClock`).
pub fn type_name(wit: &str) -> String {
    wit.split(['-', '_'])
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(c) => c.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

/// The world a Squire file names on its first line (`world
/// squire:todo/service`), and the file with that line blanked, so that
/// line numbers stay the same. Comments and blank lines may come first.
pub fn world_of(source: &str) -> Result<(&str, String), String> {
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            offset += line.len();
            continue;
        }
        let Some(world) = trimmed
            .strip_prefix("world ")
            .map(str::trim)
            .filter(|w| w.contains(':'))
        else {
            break;
        };
        let rest = format!(
            "{}{}",
            &source[..offset],
            &source[offset + line.trim_end_matches('\n').len()..]
        );
        return Ok((world, rest));
    }
    Err("a Squire module starts with the world it implements, like `world squire:todo/service`".into())
}

impl Descriptor {
    /// The Squire type a WIT type is.
    pub fn squire_type(&self, ty: &AbiType) -> Ty {
        use AbiType::*;
        match ty {
            Bool => Ty::Bool,
            S8 => Width::S8.ty(),
            U8 => Width::U8.ty(),
            S16 => Width::S16.ty(),
            U16 => Width::U16.ty(),
            S32 => Width::S32.ty(),
            U32 => Width::U32.ty(),
            S64 => Ty::Int,
            U64 => Width::U64.ty(),
            F32 | F64 => Ty::Float,
            Char => Ty::Char,
            String => Ty::Str,
            List(t) if **t == U8 => Ty::Bytes,
            List(t) => Ty::list(self.squire_type(t)),
            Option(t) => Ty::option(self.squire_type(t)),
            Result(ok, err) => {
                let or_nil = |t: &std::option::Option<Box<AbiType>>| {
                    t.as_deref().map_or(Ty::Nil, |t| self.squire_type(t))
                };
                Ty::result(or_nil(ok), or_nil(err))
            }
            Named(i) => Ty::named(self.types[*i as usize].name(), vec![]),
        }
    }

    /// The Squire type of a function.
    pub fn fn_type(&self, func: &Func) -> Ty {
        let params = func.params.iter().map(|t| self.squire_type(t)).collect();
        let ret = func.result.as_ref().map_or(Ty::Nil, |t| self.squire_type(t));
        Ty::func(params, ret)
    }

    /// The Squire code that defines the world's types and imports: each
    /// imported interface is a type (a record with no fields), and each of
    /// its functions a static function of that type. The interface is not
    /// a value a program could hold or pass on.
    pub fn preamble(&self) -> Result<String, String> {
        let mut out = String::new();
        let mut names = BTreeSet::new();
        let mut taken = |name: &str| -> Result<(), String> {
            match names.insert(name.to_string()) {
                true => Ok(()),
                false => Err(format!("the world uses the name {name} for two things")),
            }
        };
        for def in &self.types {
            taken(def.name())?;
            match def {
                TypeDef::Record { name, fields } => {
                    _ = write!(out, "record {name} {{");
                    for (i, (field, ty)) in fields.iter().enumerate() {
                        let sep = if i == 0 { " " } else { ", " };
                        _ = write!(out, "{sep}{field}: {}", self.squire_type(ty));
                    }
                    out.push_str(" }\n");
                }
                TypeDef::Enum { name, cases } => {
                    _ = write!(out, "enum {name} {{");
                    for (i, (case, ty)) in cases.iter().enumerate() {
                        let sep = if i == 0 { " " } else { ", " };
                        match ty {
                            Some(ty) => _ = write!(out, "{sep}{case}({})", self.squire_type(ty)),
                            None => _ = write!(out, "{sep}{case}"),
                        }
                    }
                    out.push_str(" }\n");
                }
            }
        }
        let mut interfaces = BTreeSet::new();
        for (index, func) in self.imports.iter().enumerate() {
            let ret = func.result.as_ref().map_or(Ty::Nil, |t| self.squire_type(t));
            let params: Vec<String> = (0..func.params.len()).map(|i| format!("a{i}")).collect();
            let typed: Vec<String> = func
                .params
                .iter()
                .zip(&params)
                .map(|(t, p)| format!("{p}: {}", self.squire_type(t)))
                .collect();
            let args: String = params.iter().map(|p| format!(", {p}")).collect();
            // An async import's call can suspend.
            let wait = if func.is_async { "await " } else { "" };
            match &func.interface {
                Some(interface) => {
                    let ty = type_name(interface);
                    if interfaces.insert(interface.clone()) {
                        taken(&ty)?;
                        _ = writeln!(out, "record {ty} {{}}");
                    }
                    _ = writeln!(
                        out,
                        "fn {ty}.{}({}) -> {ret} {{ {wait}{HOST}({index}{args}) }}",
                        func.name,
                        typed.join(", ")
                    );
                }
                None => {
                    taken(&func.name)?;
                    _ = writeln!(
                        out,
                        "fn {}({}) -> {ret} {{ {wait}{HOST}({index}{args}) }}",
                        func.name,
                        typed.join(", ")
                    );
                }
            }
        }
        Ok(out)
    }

    /// The descriptor as bytes, to pack into the component.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer(b"SQM2".to_vec());
        w.str(&self.source);
        w.u32(self.types.len() as u32);
        for def in &self.types {
            match def {
                TypeDef::Record { name, fields } => {
                    w.0.push(0);
                    w.str(name);
                    w.u32(fields.len() as u32);
                    for (field, ty) in fields {
                        w.str(field);
                        w.ty(ty);
                    }
                }
                TypeDef::Enum { name, cases } => {
                    w.0.push(1);
                    w.str(name);
                    w.u32(cases.len() as u32);
                    for (case, ty) in cases {
                        w.str(case);
                        w.opt_ty(ty.as_ref());
                    }
                }
            }
        }
        for funcs in [&self.imports, &self.exports] {
            w.u32(funcs.len() as u32);
            for func in funcs {
                match &func.interface {
                    Some(i) => {
                        w.0.push(1);
                        w.str(i);
                    }
                    None => w.0.push(0),
                }
                w.str(&func.name);
                w.u32(func.params.len() as u32);
                func.params.iter().for_each(|t| w.ty(t));
                w.opt_ty(func.result.as_ref());
                w.0.push(u8::from(func.is_async));
            }
        }
        w.0
    }

    /// Read what [`encode`](Self::encode) wrote.
    pub fn decode(bytes: &[u8]) -> Result<Descriptor, String> {
        let mut r = Reader(
            bytes
                .strip_prefix(b"SQM2")
                .ok_or("not a Squire module descriptor")?,
        );
        let source = r.str()?;
        let mut types = Vec::new();
        for _ in 0..r.u32()? {
            let tag = r.byte()?;
            let name = r.str()?;
            let mut items = Vec::new();
            for _ in 0..r.u32()? {
                let item = r.str()?;
                items.push((item, if tag == 0 { Some(r.ty()?) } else { r.opt_ty()? }));
            }
            types.push(match tag {
                0 => TypeDef::Record {
                    name,
                    fields: items
                        .into_iter()
                        .map(|(f, t)| (f, t.expect("a field's type")))
                        .collect(),
                },
                _ => TypeDef::Enum { name, cases: items },
            });
        }
        let mut funcs = [Vec::new(), Vec::new()];
        for list in &mut funcs {
            for _ in 0..r.u32()? {
                let interface = match r.byte()? {
                    0 => None,
                    _ => Some(r.str()?),
                };
                let name = r.str()?;
                let params = (0..r.u32()?).map(|_| r.ty()).collect::<Result<_, _>>()?;
                let result = r.opt_ty()?;
                let is_async = r.byte()? != 0;
                list.push(Func {
                    interface,
                    name,
                    params,
                    result,
                    is_async,
                });
            }
        }
        let [imports, exports] = funcs;
        let desc = Descriptor {
            source,
            types,
            imports,
            exports,
        };
        desc.validate()?;
        Ok(desc)
    }

    /// Check that every type index is in range, before any code indexes
    /// with them.
    fn validate(&self) -> Result<(), String> {
        fn ok(ty: &AbiType, n: usize) -> bool {
            match ty {
                AbiType::List(t) | AbiType::Option(t) => ok(t, n),
                AbiType::Result(a, b) => [a, b].iter().all(|t| t.as_deref().is_none_or(|t| ok(t, n))),
                AbiType::Named(i) => (*i as usize) < n,
                _ => true,
            }
        }
        let n = self.types.len();
        let in_types = self.types.iter().enumerate().all(|(i, def)| match def {
            // A type refers only to types before it: no cycles.
            TypeDef::Record { fields, .. } => fields.iter().all(|(_, t)| ok(t, i)),
            TypeDef::Enum { cases, .. } => cases.iter().all(|(_, t)| t.as_ref().is_none_or(|t| ok(t, i))),
        });
        let in_funcs = self
            .imports
            .iter()
            .chain(&self.exports)
            .all(|f| f.params.iter().chain(&f.result).all(|t| ok(t, n)));
        match in_types && in_funcs {
            true => Ok(()),
            false => Err("a Squire module descriptor refers to a type it does not have".into()),
        }
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn u32(&mut self, n: u32) {
        self.0.extend(n.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend(s.as_bytes());
    }
    fn ty(&mut self, ty: &AbiType) {
        use AbiType::*;
        let tag = match ty {
            Bool => 0,
            S8 => 1,
            U8 => 2,
            S16 => 3,
            U16 => 4,
            S32 => 5,
            U32 => 6,
            S64 => 7,
            U64 => 8,
            F32 => 9,
            F64 => 10,
            Char => 11,
            String => 12,
            List(_) => 13,
            Option(_) => 14,
            Result(..) => 15,
            Named(_) => 16,
        };
        self.0.push(tag);
        match ty {
            List(t) | Option(t) => self.ty(t),
            Result(ok, err) => {
                self.opt_ty(ok.as_deref());
                self.opt_ty(err.as_deref());
            }
            Named(i) => self.u32(*i),
            _ => {}
        }
    }
    fn opt_ty(&mut self, ty: Option<&AbiType>) {
        match ty {
            Some(t) => {
                self.0.push(1);
                self.ty(t);
            }
            None => self.0.push(0),
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or("a Squire module descriptor ends too soon")?;
        self.0 = rest;
        Ok(head)
    }
    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }
    fn str(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| "a name is not UTF-8".into())
    }
    fn ty(&mut self) -> Result<AbiType, String> {
        self.ty_at(0)
    }
    fn ty_at(&mut self, depth: u32) -> Result<AbiType, String> {
        use AbiType::*;
        if depth > 100 {
            return Err("a type in a Squire module descriptor nests too deeply".into());
        }
        let boxed = |r: &mut Self| r.ty_at(depth + 1).map(Box::new);
        Ok(match self.byte()? {
            0 => Bool,
            1 => S8,
            2 => U8,
            3 => S16,
            4 => U16,
            5 => S32,
            6 => U32,
            7 => S64,
            8 => U64,
            9 => F32,
            10 => F64,
            11 => Char,
            12 => String,
            13 => List(boxed(self)?),
            14 => Option(boxed(self)?),
            15 => {
                let ok = self.opt_ty_at(depth + 1)?.map(Box::new);
                Result(ok, self.opt_ty_at(depth + 1)?.map(Box::new))
            }
            16 => Named(self.u32()?),
            tag => return Err(format!("unknown type {tag} in a Squire module descriptor")),
        })
    }
    fn opt_ty(&mut self) -> Result<Option<AbiType>, String> {
        self.opt_ty_at(0)
    }
    fn opt_ty_at(&mut self, depth: u32) -> Result<Option<AbiType>, String> {
        match self.byte()? {
            0 => Ok(None),
            _ => self.ty_at(depth).map(Some),
        }
    }
}

/// A Squire file, checked against its world, ready to run.
pub struct Module {
    interp: Interp,
    /// The prelude, the code [`Descriptor::preamble`] made, and the file:
    /// checked, to run in this order.
    programs: Vec<Block>,
    /// Each export's function name.
    exports: Vec<Rc<str>>,
}

/// The core names of a world's functions, as `wit-component` expects
/// them: each import's module and name
/// (`squire:console/console@0.1.0`, `print`), and each export's name
/// (`squire:todo/todos@0.1.0#add`).
#[derive(Debug, Clone, Default)]
pub struct CoreNames {
    pub imports: Vec<(String, String)>,
    pub exports: Vec<String>,
}

/// The import that prints a line on the console, if the world has it:
/// where `print` prints.
pub fn console(desc: &Descriptor) -> Option<usize> {
    desc.imports.iter().position(|f| {
        f.interface.as_deref() == Some("console")
            && f.name == "print"
            && f.params == [AbiType::String]
            && f.result.is_none()
    })
}

/// A world's file, checked: the prelude, the code for the world's
/// imports ([`Descriptor::preamble`]) and the file, to run in this order.
pub struct Checked {
    pub blocks: Vec<Block>,
}

/// Parse and check `desc`'s file with `checker`, and check that it
/// defines every export with the type the world gives it.
pub fn check_world(desc: &Descriptor, checker: &mut Checker) -> Result<Checked, String> {
    let (_, source) = world_of(&desc.source)?;
    let preamble = desc.preamble()?;
    let mut blocks = Vec::new();
    let parts = [
        (PRELUDE, "the prelude"),
        (preamble.as_str(), "the code for the world's imports"),
        (source.as_str(), ""),
    ];
    for (text, what) in parts {
        let block = parse(text).map_err(|e| match what {
            "" => format!("syntax error: {e}"),
            what => format!("syntax error in {what}: {e}\n{text}"),
        })?;
        checker.allow_host = !what.is_empty();
        checker.host_async = desc.imports.iter().map(|f| f.is_async).collect();
        // The file's top-level code runs as the first export call starts.
        checker.top_never = what.is_empty().then(|| {
            "a module's top-level code runs when its first export is called, so it cannot suspend (not yet): move this into a function the export calls".to_string()
        });
        let checked = checker.check_program(&block);
        checker.allow_host = false;
        checker.top_never = None;
        checked.map_err(|e| match what {
            "" => format!("type error: {e}"),
            what => format!("type error in {what}: {e}\n{text}"),
        })?;
        blocks.push(block);
    }
    for func in &desc.exports {
        let want = Scheme::mono(desc.fn_type(func));
        let name = &func.name;
        let defined = checker.globals().get(name.as_str());
        let ok = defined.is_some_and(|g| {
            g.kind == Kind::Fn
                && checker.zonk(&g.scheme.ty).erased() == want.ty.erased()
                && g.scheme.params.is_empty()
        });
        if !ok {
            let found = match defined {
                Some(g) => format!(", not {}", g.scheme),
                None => String::new(),
            };
            return Err(format!(
                "the world exports {name}, so the file needs a function {name} : {want}{found}"
            ));
        }
        if !func.is_async
            && let Some(g) = defined
            && g.scheme.suspends()
        {
            return Err(format!(
                "type error: {name} suspends, but the world exports it as a func, not an async func: only an async func can wait"
            ));
        }
    }
    Ok(Checked { blocks })
}

impl Module {
    /// Parse and check `desc`'s file, and check that it defines every
    /// export with the type the world gives it. Nothing runs yet.
    pub fn check(desc: &Descriptor) -> Result<Module, String> {
        let mut checker = Checker::default();
        let programs = check_world(desc, &mut checker)?.blocks;
        let exports = desc.exports.iter().map(|f| Rc::from(f.name.as_str())).collect();
        let mut interp = Interp::default();
        interp.max_steps = u64::MAX;
        Ok(Module {
            interp,
            programs,
            exports,
        })
    }

    /// Run the file's top-level code (and the prelude's), with `host` to
    /// call imports and `print` for what it prints.
    pub fn start(&mut self, host: Rc<HostFn>, print: Rc<PrintFn>) -> Result<(), String> {
        self.interp.host = Some(host);
        self.interp.print_to = Some(print);
        for program in std::mem::take(&mut self.programs) {
            self.interp.start();
            self.interp.hoist_globals(&program);
            for stmt in &program.stmts {
                let value = self.interp.run_top(stmt).map_err(|e| e.report(true))?;
                // A resource made and not kept ends here, as in the REPL.
                let made = matches!(&stmt.kind, StmtKind::Expr(expr) if !is_place(expr));
                self.interp.finish_value(made.then_some(value))?;
            }
            // Globals given new values drop what they held.
            self.interp.finish()?;
        }
        Ok(())
    }

    /// Call export `index` with `args`, of the types the world says.
    pub fn call(&mut self, index: usize, args: Vec<Value>) -> Result<Value, String> {
        let name = self.exports.get(index).ok_or("no such export")?.clone();
        let f = self
            .interp
            .globals
            .get_mut()
            .get(&name)
            .cloned()
            .ok_or_else(|| format!("{name} has no value"))?;
        self.interp.start();
        let value = match self.interp.call(&f, args) {
            Ok(value) => value,
            Err(Flow::Error(e)) => return Err(format!("{name}: {}", e.report(true))),
            Err(_) => return Err(format!("{name}: break or continue outside a loop")),
        };
        // Globals the call gave new values drop what they held.
        self.interp.finish().map_err(|e| format!("{name}: {e}"))?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn todo_world(source: &str) -> Descriptor {
        let item = AbiType::Named(0);
        Descriptor {
            source: source.into(),
            types: vec![TypeDef::Record {
                name: "Item".into(),
                fields: vec![
                    ("id".into(), AbiType::U32),
                    ("text".into(), AbiType::String),
                    ("done".into(), AbiType::Bool),
                ],
            }],
            imports: vec![Func {
                interface: Some("console".into()),
                name: "print".into(),
                params: vec![AbiType::String],
                result: None,
                is_async: false,
            }],
            exports: vec![
                Func {
                    interface: Some("todos".into()),
                    name: "add".into(),
                    params: vec![AbiType::String],
                    result: Some(item.clone()),
                    is_async: false,
                },
                Func {
                    interface: Some("todos".into()),
                    name: "all".into(),
                    params: vec![],
                    result: Some(AbiType::List(Box::new(item))),
                    is_async: false,
                },
            ],
        }
    }

    const TODO: &str = "// A test.
world squire:todo/service

var items: List<Item> = []
Console.print(\"starting\")

fn add(text: Str) -> Item {
    let item = Item { id: u32(items.len() + 1), text: text, done: false }
    items.push(item)
    print(\"added {item.id}\")
    item
}

fn all() -> List<Item> { items }
";

    #[test]
    fn a_module_runs_its_exports_and_calls_its_imports() {
        let desc = todo_world(TODO);
        assert_eq!(Descriptor::decode(&desc.encode()).unwrap(), desc);
        let mut module = Module::check(&desc).unwrap();
        let printed = Rc::new(RefCell::new(Vec::<String>::new()));
        let host: Rc<HostFn> = {
            let printed = printed.clone();
            Rc::new(move |import, args| {
                assert_eq!(import, 0);
                printed
                    .borrow_mut()
                    .push(format!("console: {}", args[0].display()));
                Ok(Value::Nil)
            })
        };
        let print: Rc<dyn Fn(&str)> = {
            let printed = printed.clone();
            Rc::new(move |line| printed.borrow_mut().push(line.to_string()))
        };
        module.start(host, print).unwrap();
        let item = module.call(0, vec![Value::str("milk")]).unwrap();
        assert_eq!(item.repr(), "Item { id: 1, text: \"milk\", done: false }");
        module.call(0, vec![Value::str("eggs")]).unwrap();
        let all = module.call(1, vec![]).unwrap();
        assert!(all.repr().contains("\"eggs\""));
        assert_eq!(*printed.borrow(), ["console: starting", "added 1", "added 2"]);
    }

    #[test]
    fn a_module_must_define_its_exports_with_their_types() {
        let source = TODO.replace("fn all() -> List<Item> { items }", "fn all() -> Int { 1 }");
        let err = Module::check(&todo_world(&source)).err().unwrap();
        assert_eq!(
            err,
            "the world exports all, so the file needs a function all : fn() -> List<Item>, not fn() -> Int"
        );
        let source = TODO.replace("fn all()", "fn every()");
        let err = Module::check(&todo_world(&source)).err().unwrap();
        assert!(err.starts_with("the world exports all"), "{err}");
        let err = Module::check(&todo_world("fn add(text: Str) {}")).err().unwrap();
        assert!(err.contains("starts with the world"), "{err}");
    }

    #[test]
    fn a_module_cannot_call_the_host_itself() {
        let source = TODO.replace(
            "fn all() -> List<Item> { items }",
            "fn all() -> List<Item> { __host(0, \"hi\") }",
        );
        let err = Module::check(&todo_world(&source)).err().unwrap();
        assert!(err.contains("no function named __host"), "{err}");
    }

    #[test]
    fn interface_types_are_named_in_upper_camel_case() {
        let name = value_name("wall-clock").unwrap();
        assert_eq!(name, "wall_clock");
        assert_eq!(type_name(&name), "WallClock");
        assert_eq!(type_name("wall-clock"), "WallClock");
    }

    #[test]
    fn a_module_drops_the_resources_it_does_not_keep() {
        let source = TODO.replace(
            "fn all() -> List<Item> { items }",
            "resource File { name: Str }
fn File.drop(self) { print(\"closing {self.name}\") }
File { name: \"made\" }
var kept = File { name: \"first\" }
kept = File { name: \"second\" }
fn swap() { kept = File { name: \"third\" } }
fn all() -> List<Item> { swap(); items }",
        );
        let mut module = Module::check(&todo_world(&source)).unwrap();
        let printed = Rc::new(RefCell::new(Vec::<String>::new()));
        let host: Rc<HostFn> = Rc::new(|_, _| Ok(Value::Nil));
        let print: Rc<dyn Fn(&str)> = {
            let printed = printed.clone();
            Rc::new(move |line| printed.borrow_mut().push(line.to_string()))
        };
        module.start(host, print).unwrap();
        assert_eq!(*printed.borrow(), ["closing made", "closing first"]);
        module.call(1, vec![]).unwrap();
        assert_eq!(
            *printed.borrow(),
            ["closing made", "closing first", "closing second"]
        );
    }

    #[test]
    fn an_imported_interface_is_not_a_value() {
        let source = TODO.replace(
            "fn all() -> List<Item> { items }",
            "let c = console\nfn all() -> List<Item> { items }",
        );
        let err = Module::check(&todo_world(&source)).err().unwrap();
        assert!(err.contains("console"), "{err}");
    }

    #[test]
    fn errors_keep_the_file_s_line_numbers() {
        let source = TODO.replace("    items.push(item)", "    items.push(1)");
        let err = Module::check(&todo_world(&source)).err().unwrap();
        assert!(err.starts_with("type error: line 9:"), "{err}");
    }

    #[test]
    fn wit_names_become_squire_names() {
        assert_eq!(type_name("wall-clock"), "WallClock");
        assert_eq!(value_name("wait-for").unwrap(), "wait_for");
        assert!(value_name("match").is_err());
        let (world, rest) = world_of("// hi\n\nworld a:b/c\nfn x() {}\n").unwrap();
        assert_eq!(world, "a:b/c");
        assert_eq!(rest, "// hi\n\n\nfn x() {}\n");
    }
}
