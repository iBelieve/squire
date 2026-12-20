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
//! A file that is an app needs no world of its own: its `use` lines name
//! the interfaces it imports, and the build makes its world, the
//! console app's (`squire:console/app`: `run`, `console`) plus those
//! ([`Header`], `crate::wit::world_in`). Those lines are all it can
//! reach: a `use` line it never calls is an error, and so is a call of
//! an interface it does not use.
//!
//! ```text
//! use squire:todo/Todos
//!
//! fn run(args: List<Str>) -> Result<Nil, Str> {
//!     for text in args.slice(1, args.len()) {
//!         Todos.add(text)?
//!     }
//!     Ok(nil)
//! }
//! ```
//!
//! A service defines what it offers in Squire too: a `package` line, and
//! blocks: `interface Rng { ... }` a contract only, `service Todos { ...
//! }` a contract it defines and serves, `service squire:hw/Rng { ... }`
//! another package's contract it serves. A served function is a static
//! function of the interface's type (`Todos.add`). The build generates
//! the WIT package of its contracts ([`crate::export`]), checked in under
//! `wit/gen` for other components, and makes its world: its `service`
//! blocks' exports, its `use` lines' imports, and the console if it
//! prints.
//!
//! The host tool (`squire-mkimage`) turns the WIT world into a
//! [`Descriptor`] (the world's types and functions in Squire's terms,
//! `crate::wit`) and checks the file against it, so a file that does not
//! type-check never makes it into an image. Then the WebAssembly GC
//! compiler compiles it, with glue for each import and export
//! (`crate::compile::world_module`). [`Module`] runs the same file in the
//! interpreter, in the same way, as the reference the compiler is tested
//! against: its top-level code on the first call of an export, and an
//! error printed on the console, if the world imports it, before the
//! component traps.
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

/// A module's world, in Squire's terms: its types and functions, with the
/// file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Descriptor {
    /// The Squire file.
    pub source: String,
    /// The records and variants its imports and exports use.
    pub types: Vec<TypeDef>,
    pub imports: Vec<Func>,
    pub exports: Vec<Func>,
    /// Whether the file serves its exports in `service` blocks
    /// ([`crate::export`]): then an interface's export `add` is the
    /// static function `Todos.add`, and the file defines the types of the
    /// contracts it defines itself.
    pub service: bool,
    /// In a service, the types of [`Descriptor::types`] the file defines:
    /// those in its `interface` and `service` blocks.
    pub defined: Vec<String>,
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
    "let",
    "var",
    "fn",
    "record",
    "enum",
    "match",
    "if",
    "else",
    "while",
    "for",
    "in",
    "return",
    "break",
    "continue",
    "true",
    "false",
    "nil",
    "self",
    "use",
    "service",
    "interface",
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

/// What a Squire file's first lines say it is.
#[derive(Debug, Clone, PartialEq)]
pub enum Header {
    /// No `world` or `use` lines: a program, its top-level code being
    /// what it runs (`crate::compile::module`).
    Program,
    /// `world squire:todo/service`: a component of that WIT world.
    World(String),
    /// `use squire:todo/Todos` lines: an app (the `squire:console/app`
    /// world) that also imports each interface they name. Only those
    /// interfaces: a file cannot reach a service it does not `use`.
    Uses(Vec<Use>),
    /// `package squire:todo@0.1.0`, and any `use` lines: a service, which
    /// exports the interfaces it serves (`service Todos { ... }`, see
    /// [`crate::export`]) and imports what the lines name.
    Service(Package, Vec<Use>),
}

/// A service's `package squire:todo@0.1.0` line: the WIT package its
/// exported interfaces are in.
#[derive(Debug, Clone, PartialEq)]
pub struct Package {
    /// The namespace and name (`squire:todo`).
    pub name: String,
    /// Its version (`0.1.0`).
    pub version: String,
    /// Its line, from 1.
    pub line: usize,
}

impl std::fmt::Display for Package {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.name, self.version)
    }
}

/// A `package` line's text after `package `.
fn parse_package(text: &str, line: usize) -> Result<Package, String> {
    let bad = |why: String| {
        Err(format!(
            "syntax error: line {line}: {why}: a package line names the service's WIT package and its version, like `package squire:todo@0.1.0`"
        ))
    };
    let text = text.trim();
    let Some((name, version)) = text.split_once('@') else {
        return bad(format!("`{text}` has no version"));
    };
    match name.split_once(':') {
        Some((ns, n)) if wit_word(ns) && wit_word(n) => {}
        _ => return bad(format!("`{name}` is not a package name")),
    }
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3
        || !parts
            .iter()
            .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
    {
        return bad(format!("`{version}` is not a version of three numbers"));
    }
    Ok(Package {
        name: name.to_string(),
        version: version.to_string(),
        line,
    })
}

/// One `use` line: `use squire:todo/Todos`, `use squire:todo/Todos@0.1`,
/// `use squire:todo/Todos as Tasks`, `use squire:clock/{Timer, WallClock}`.
/// The package is named as WIT names it, and each interface as Squire
/// code calls it.
#[derive(Debug, Clone, PartialEq)]
pub struct Use {
    /// The package's namespace and name (`squire:todo`).
    pub package: String,
    /// The version it asks for, if any: a version (`0.1.0`) or the start
    /// of one (`0.1`).
    pub version: Option<String>,
    /// Each interface's WIT name (`wall-clock`), and the type name it
    /// goes by if not its own (`as Tasks`).
    pub interfaces: Vec<(String, Option<String>)>,
    /// Its line, from 1.
    pub line: usize,
}

impl Use {
    /// The interface of WIT name `name` as the line wrote it, for
    /// messages: `squire:todo/Todos`.
    pub fn path(&self, name: &str) -> String {
        format!("{}/{}", self.package, type_name(name))
    }
}

/// Whether `s` is a WIT name: lowercase words joined by `-`.
fn wit_word(s: &str) -> bool {
    !s.is_empty()
        && s.split('-').all(|w| {
            w.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// The WIT name of the interface Squire calls `name` (`WallClock`:
/// `wall-clock`), if `name` is one Squire could call an interface.
fn interface_wit_name(name: &str) -> Option<String> {
    if !name.starts_with(|c: char| c.is_ascii_uppercase()) || !name.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let wit = crate::export::wit_name(name).ok()?;
    let wit = wit.trim_start_matches('%').to_string();
    (type_name(&wit) == name).then_some(wit)
}

/// A colon path's text, `squire:todo/Todos@0.1` or `squire:clock/{Timer,
/// WallClock}`, with any `as Name` after it: what `use` lines and
/// `service squire:hw/Rng { ... }` blocks name. `bad` makes the error for
/// what is wrong.
pub(crate) fn parse_path(text: &str, line: usize, bad: &dyn Fn(&str) -> String) -> Result<Use, String> {
    let text = text.trim();
    let Some((package, rest)) = text.split_once('/') else {
        return Err(bad("no interface after the package"));
    };
    let package = package.trim();
    match package.split_once(':') {
        Some((ns, name)) if wit_word(ns) && wit_word(name) => {}
        _ => return Err(bad(&format!("`{package}` is not a package name"))),
    }
    // The interfaces, then a version and an alias, in that order.
    let (names, rest) = match rest.strip_prefix('{') {
        Some(list) => {
            let Some((names, rest)) = list.split_once('}') else {
                return Err(bad("no } after the interfaces"));
            };
            let names: Vec<&str> = names.split(',').map(str::trim).collect();
            (names, rest)
        }
        None => {
            let end = rest.find(['@', ' ']).unwrap_or(rest.len());
            (vec![&rest[..end]], &rest[end..])
        }
    };
    let mut rest = rest.trim_start();
    let mut version = None;
    if let Some(v) = rest.strip_prefix('@') {
        let end = v.find(' ').unwrap_or(v.len());
        let ver = &v[..end];
        if ver.is_empty()
            || !ver
                .split('.')
                .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            || ver.split('.').count() > 3
        {
            return Err(bad(&format!("`{ver}` is not a version")));
        }
        version = Some(ver.to_string());
        rest = v[end..].trim_start();
    }
    let mut alias = None;
    if let Some(a) = rest.strip_prefix("as ") {
        let a = a.trim();
        if !a.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            || !a.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(bad(&format!(
                "`{a}` cannot name the interface: it is a type, so Capitalized"
            )));
        }
        if names.len() != 1 {
            return Err(bad("`as` names one interface, not a list"));
        }
        alias = Some(a.to_string());
        rest = "";
    }
    if !rest.is_empty() {
        return Err(bad(&format!("`{rest}` is not part of it")));
    }
    let mut interfaces = Vec::new();
    for name in names {
        let Some(wit) = interface_wit_name(name) else {
            let hint = match wit_word(name) {
                true => format!(
                    "`{name}` is how WIT writes it: name the interface as Squire code calls it, {}",
                    type_name(name)
                ),
                false => format!("`{name}` is not an interface's name"),
            };
            return Err(bad(&hint));
        };
        interfaces.push((wit, alias.clone()));
    }
    Ok(Use {
        package: package.to_string(),
        version,
        interfaces,
        line,
    })
}

/// One `use` line's text after `use `.
fn parse_use(text: &str, line: usize) -> Result<Use, String> {
    parse_path(text, line, &|why| {
        format!(
            "syntax error: line {line}: {why}: a use line names an interface as Squire code calls it, like `use squire:todo/Todos`, `use squire:todo/Todos@0.1`, `use squire:todo/Todos as Tasks` or `use squire:clock/{{Timer, WallClock}}`"
        )
    })
}

/// What a Squire file's first lines say it is ([`Header`]), and the file
/// with those lines blanked, so that line numbers stay the same. Comments
/// and blank lines may come before and between them.
pub fn header(source: &str) -> Result<(Header, String), String> {
    let mut out = String::with_capacity(source.len());
    let mut header = Header::Program;
    let mut rest_at = source.len();
    let mut offset = 0;
    for (index, line) in source.split_inclusive('\n').enumerate() {
        let trimmed = line.trim();
        let blank = |out: &mut String| out.push_str(&line[line.trim_end_matches('\n').len()..]);
        if trimmed.is_empty() || trimmed.starts_with("//") {
            out.push_str(line);
        } else if let Some(world) = trimmed
            .strip_prefix("world ")
            .map(str::trim)
            .filter(|w| w.contains(':'))
        {
            match header {
                Header::Program => header = Header::World(world.to_string()),
                Header::World(_) => {
                    return Err(format!(
                        "syntax error: line {}: a file names one world",
                        index + 1
                    ));
                }
                Header::Uses(_) | Header::Service(..) => {
                    return Err(format!(
                        "syntax error: line {}: a file names a world or uses interfaces, not both: the world says what it imports",
                        index + 1
                    ));
                }
            }
            blank(&mut out);
        } else if let Some(text) = trimmed.strip_prefix("package ") {
            let package = parse_package(text, index + 1)?;
            header = match header {
                Header::Program => Header::Service(package, Vec::new()),
                Header::Uses(uses) => Header::Service(package, uses),
                Header::Service(..) => {
                    return Err(format!(
                        "syntax error: line {}: a file is in one package",
                        index + 1
                    ));
                }
                Header::World(_) => {
                    return Err(format!(
                        "syntax error: line {}: a file names a world or a package, not both",
                        index + 1
                    ));
                }
            };
            blank(&mut out);
        } else if let Some(text) = trimmed.strip_prefix("use ") {
            let one = parse_use(text, index + 1)?;
            match &mut header {
                Header::Program => header = Header::Uses(vec![one]),
                Header::Uses(uses) | Header::Service(_, uses) => uses.push(one),
                Header::World(_) => {
                    return Err(format!(
                        "syntax error: line {}: a file names a world or uses interfaces, not both: the world says what it imports",
                        index + 1
                    ));
                }
            }
            blank(&mut out);
        } else {
            rest_at = offset;
            break;
        }
        offset += line.len();
    }
    out.push_str(&source[rest_at.min(source.len())..]);
    Ok((header, out))
}

/// The world a Squire file names on its first line (`world
/// squire:todo/service`), and the file with that line blanked, so that
/// line numbers stay the same. Comments and blank lines may come first.
pub fn world_of(source: &str) -> Result<(String, String), String> {
    match header(source)? {
        (Header::World(world), rest) => Ok((world, rest)),
        _ => Err(
            "a Squire module starts with the world it implements, like `world squire:todo/service`".into(),
        ),
    }
}

impl Descriptor {
    /// The global name of the function of the file an export calls:
    /// `add`, or in a service, `Todos.add`.
    pub fn export_name(&self, func: &Func) -> String {
        match (&func.interface, self.service) {
            (Some(interface), true) => format!("{}.{}", type_name(interface), func.name),
            _ => func.name.clone(),
        }
    }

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
            // A service defines its exports' types itself.
            if self.defined.iter().any(|d| d == def.name()) {
                continue;
            }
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
    let blocks = check_file(desc, checker)?;
    for func in &desc.exports {
        let want = Scheme::mono(desc.fn_type(func));
        let name = desc.export_name(func);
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

/// A file's code, without its header lines (blanked) and, in a service,
/// with its exports taken out ([`crate::export::rewrite`]).
pub fn body(source: &str) -> Result<(Header, String), String> {
    let (head, body) = header(source)?;
    match head {
        Header::Service(..) => Ok((head, crate::export::rewrite(&body)?.0)),
        _ => Ok((head, body)),
    }
}

/// Which of the functions of these global names (`Todos.add`) can
/// suspend, once `desc`'s file is checked (its exports are not).
pub fn suspends(desc: &Descriptor, names: &[String]) -> Result<Vec<bool>, String> {
    let mut checker = Checker::default();
    check_file(desc, &mut checker)?;
    Ok(names
        .iter()
        .map(|name| {
            checker
                .globals()
                .get(name.as_str())
                .is_some_and(|g| g.scheme.suspends())
        })
        .collect())
}

/// Parse and check the prelude, the code for `desc`'s imports and its
/// file, with `checker`.
fn check_file(desc: &Descriptor, checker: &mut Checker) -> Result<Vec<Block>, String> {
    let (head, source) = body(&desc.source)?;
    if head == Header::Program {
        return Err("a Squire module starts with the world it implements, like `world squire:todo/service`, or with use lines naming the interfaces it uses, like `use squire:todo/Todos`".into());
    }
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
    Ok(blocks)
}

impl Module {
    /// Parse and check `desc`'s file, and check that it defines every
    /// export with the type the world gives it. Nothing runs yet.
    pub fn check(desc: &Descriptor) -> Result<Module, String> {
        let mut checker = Checker::default();
        let programs = check_world(desc, &mut checker)?.blocks;
        let exports = desc
            .exports
            .iter()
            .map(|f| Rc::from(desc.export_name(f).as_str()))
            .collect();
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
            ..Descriptor::default()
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
    fn use_lines_are_a_file_s_header() {
        let (head, rest) = header(
            "// An app.\nuse squire:todo/Todos\n\nuse squire:clock/{Timer, WallClock}@0.1\nuse a:b/C@1.2.3 as Thing\nfn run() {}\n",
        )
        .unwrap();
        assert_eq!(rest, "// An app.\n\n\n\n\nfn run() {}\n");
        let Header::Uses(uses) = head else {
            panic!("{head:?}")
        };
        // Each interface: its package, version, name, alias and line.
        type Flat = (String, Option<String>, String, Option<String>, usize);
        let flat: Vec<Flat> = uses
            .iter()
            .flat_map(|u| {
                u.interfaces
                    .iter()
                    .map(|(i, a)| (u.package.clone(), u.version.clone(), i.clone(), a.clone(), u.line))
            })
            .collect();
        let s = |x: &str| x.to_string();
        assert_eq!(
            flat,
            [
                (s("squire:todo"), None, s("todos"), None, 2),
                (s("squire:clock"), Some(s("0.1")), s("timer"), None, 4),
                (s("squire:clock"), Some(s("0.1")), s("wall-clock"), None, 4),
                (s("a:b"), Some(s("1.2.3")), s("c"), Some(s("Thing")), 5),
            ]
        );
        assert_eq!(header("let x = 1\n").unwrap().0, Header::Program);
        for bad in [
            "use squire:todo\n",
            "use squire:todo/Todos@x\n",
            "use squire:todo/Todos as\n",
            "use squire:todo/{A, B} as B\n",
            "use squire:todo/Todos extra\n",
            "use Squire:todo/Todos\n",
            "use squire:todo/todos\n",
            "use squire:clock/Wall_clock\n",
        ] {
            let err = header(bad).unwrap_err();
            assert!(err.starts_with("syntax error: line 1:"), "{bad:?}: {err}");
        }
        // The WIT spelling is refused with the Squire one to write.
        let err = header("use squire:clock/wall-clock\n").unwrap_err();
        assert!(err.contains("WallClock"), "{err}");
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
