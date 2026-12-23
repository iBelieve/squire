//! A Squire file as a component (the language roadmap's "modules as
//! components" step, first cut): the file names a WIT world, defines a
//! function for each function the world exports, and calls the world's
//! imports as static functions of a type per interface
//! (`Console.print("hi")`): an imported interface is not a value.
//!
//! ```text
//! world squire:console/app
//!
//! fn run(_args: List<Str>) -> Result<Nil, Str> {
//!     Console.print("started at {Clock.now()}")
//!     Ok(nil)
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
//! `use optional` is for an interface the file can do without. The
//! component starts where nothing provides it, and `available Clock` says
//! whether it is there, which stays as it is while the component runs. The
//! checker sees that the file asks before it calls the interface: in an `if
//! available Clock { ... }`, after an `if !available Clock { return ... }`,
//! or in a function that `requires Clock`, which only such code can call.
//! Where it is known to be missing, `Clock.why_missing()` says why, as a
//! `Missing` (`wit/link.wit`), whose `message` is a line for people.
//! Without `optional`, the component needs a provider to start.
//!
//! ```text
//! use optional squire:clock/Clock
//!
//! fn stamp() -> Str requires Clock {
//!     "at {Clock.now()}"
//! }
//!
//! fn run(_args: List<Str>) -> Result<Nil, Str> {
//!     if available Clock {
//!         print(stamp())
//!     } else {
//!         print("no clock: {Clock.why_missing().message()}")
//!     }
//!     Ok(nil)
//! }
//! ```
//!
//! ```text
//! use squire:todo/Todos
//!
//! fn run(args: List<Str>) -> Result<Nil, Str> {
//!     for text in args.slice(start: 1, end: args.len()) {
//!         Todos.add(text)?
//!     }
//!     Ok(nil)
//! }
//! ```
//!
//! A package file defines what it offers in Squire too: a `package` line, and
//! blocks: `interface Rng { ... }` a contract only, `provide Todos { ...
//! }` a contract it defines and serves, `provide squire:hw/Rng { ... }`
//! another package's contract it serves. A served function is a static
//! function of the interface's type (`Todos.add`). The build generates
//! the WIT package of its contracts ([`crate::export`]), checked in under
//! `wit/gen` for other components, and makes its world: its `provide`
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
//! against: its top-level code as it starts ([`Module::start`]; compiled,
//! the [`LIFECYCLE`] export the kernel calls as the instance starts, whose
//! error fails the instance), and an error in an export printed on the
//! console, if the world imports it, before the component traps.
//!
//! WIT names become Squire's: `wall-clock` is `wall_clock` as a value or
//! function and `WallClock` as a type, and a WIT record `item` or variant
//! `shape` is a Squire `record Item` or `enum Shape`, its cases
//! capitalized too. WIT's integers are Squire's sized integers, checked as
//! they cross (see [`crate::abi`]), and a WIT `tuple<string, u32>` is a
//! `(Str, U32)`; flags are not supported yet.
//!
//! `tuple<stream<u8>, future<result<_, e>>>`, which is how WASI 0.3 passes
//! bytes that come as they are read, is Squire's `Stream<Bytes, E>`: what
//! the future says is how it ended. Generated code turns each into the
//! other ([`Descriptor::preamble`]). Only compiled files can pass one, not
//! those this interpreter runs, whose host has no streams.
//!
//! Resources cross both ways. One the world imports is a Squire resource
//! (`Tally`) holding its handle, which only generated code sees: its
//! constructor is `Tally.new` (so `Tally(5)` makes one), its methods and
//! static functions call the imports, and its `drop` drops the handle.
//! One the world exports is a class or resource the file defines, with
//! `fn Counter.new(...)` for its constructor and its methods and static
//! functions as WIT names them; each one handed out goes in a table, its
//! slot the handle's representation, until the host drops the handle
//! (the file's destructor then drops it, if it is a resource) or gives it
//! back. A parameter the world gives for good (`own<T>`, or a record or
//! list holding one) is an `own` parameter in Squire; a `borrow<T>` is a
//! plain one, lent, and an imported one's handle drops once the call
//! returns.

use crate::abi::{AbiType, IMPORTED_HANDLE, TypeDef, case_fields};
use crate::ast::{Block, Constant, Expr, FnDef, Node, StmtKind, WHY_MISSING};
use crate::check::{Checker, Kind, same_param};
use crate::diag::{Diagnostic, Kind as DiagKind};
use crate::interp::{Flow, Host, Interp, PrintFn, is_place};
use crate::lexer::Pos;
use crate::package::{Faked, Read, Source, Wrong};
use crate::parser::parse;
use crate::session::PRELUDE;
use crate::types::{Scheme, Ty, Width};
use crate::value::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::rc::Rc;

/// The function the generated code calls an import through:
/// `__host(index, args...)`. Code in the file cannot call it.
pub const HOST: &str = "__host";

/// The line that the code generated for a world's imports is on, where it
/// is in one block with the file's own: past every line of any file.
pub(crate) const IMPORTS_LINE: u32 = 1 << 30;

/// A module's world, in Squire's terms: its types and functions, with the
/// file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Descriptor {
    /// The Squire file, or the files of a package.
    pub source: Source,
    /// The records and variants its imports and exports use.
    pub types: Vec<TypeDef>,
    pub imports: Vec<Func>,
    pub exports: Vec<Func>,
    /// Whether the file serves its exports in `provide` blocks
    /// ([`crate::export`]): then an interface's export `add` is the
    /// static function `Todos.add`, and the file defines the types of the
    /// contracts it defines itself.
    pub package_file: bool,
    /// In a package file, the types of [`Descriptor::types`] the file defines:
    /// those in its `interface` and `provide` blocks.
    pub defined: Vec<String>,
    /// The full name of each optional import, by its Squire name
    /// (`entropy`).
    pub optional: Vec<(String, String)>,
    /// In a package file, the interfaces it defines: those whose WIT is
    /// generated from it.
    pub contracts: Vec<String>,
    /// The Squire code of the functions of [`Descriptor::types`], each type's
    /// with its index ([`crate::export::FUNCTIONS`]).
    pub code: Vec<(u32, String)>,
    /// The streams its imports and exports pass ([`AbiType::Stream`]), by
    /// the type of error each can end with.
    pub streams: Vec<Option<AbiType>>,
}

/// What the code generated for a kind of stream ([`Descriptor::preamble`])
/// calls the component model for, each a number after those of the world's
/// imports ([`Descriptor::stream_call`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCall {
    /// `(stream) -> Bytes`: read a part. Waits.
    Read,
    /// `(stream, Bytes) -> U32`: write some of a part. Waits; gives what
    /// `Copied` does.
    Write,
    /// `() -> U32`: how the last read or write went: how many bytes it
    /// copied, above 4 bits that are not 0 if the other end is gone.
    Copied,
    /// `(future) -> Result<Nil, E>`: how the stream ended. Waits.
    ReadEnd,
    /// `(future, Result<Nil, E>)`: say how it ended. Waits.
    WriteEnd,
    /// `(stream, future)`: drop the ends that were read.
    DropRead,
    /// `(stream)`: drop the end that was written.
    DropWrite,
    /// `(future)`: drop the end that was written.
    DropWriteEnd,
}

impl StreamCall {
    pub const ALL: [StreamCall; 8] = [
        StreamCall::Read,
        StreamCall::Write,
        StreamCall::Copied,
        StreamCall::ReadEnd,
        StreamCall::WriteEnd,
        StreamCall::DropRead,
        StreamCall::DropWrite,
        StreamCall::DropWriteEnd,
    ];

    /// Whether it can suspend the task that calls it.
    pub fn waits(self) -> bool {
        matches!(
            self,
            StreamCall::Read | StreamCall::Write | StreamCall::ReadEnd | StreamCall::WriteEnd
        )
    }
}

/// The function of the preamble that makes a Stream of kind `k` of the
/// handles of one that comes in: `(stream, future) -> Stream<Bytes, E>`.
pub fn stream_in(k: usize) -> Rc<str> {
    format!("__stream_in{k}").into()
}

/// The one that writes a Stream of kind `k` to the handles of one that goes
/// out: `(own Stream<Bytes, E>, stream, future) -> Nil`. It suspends.
pub fn stream_out(k: usize) -> Rc<str> {
    format!("__stream_out{k}").into()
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
    /// The function's Squire name (`wait_for`); a resource's function's
    /// name within its type (`add` for `Counter.add`, `new` for its
    /// constructor, `drop` for its drop).
    pub name: String,
    /// A method's first parameter is the resource it is called on.
    pub params: Vec<AbiType>,
    /// Its parameters' Squire names, a method's `self` among them.
    pub names: Vec<String>,
    /// What its WIT says of them for Squire callers.
    pub notes: Notes,
    pub result: Option<AbiType>,
    pub kind: FuncKind,
    /// Whether WIT says it is an `async func`: calling an async import
    /// suspends, and only an async export can suspend.
    pub is_async: bool,
}

/// What a function's documentation in WIT says of its parameters that WIT
/// itself cannot, for Squire callers. [`crate::export::wit`] writes these
/// lines from the function's definition, and WIT written by hand can have
/// them too:
///
/// ```text
/// /// POST `body` to `url`.
/// ///
/// /// @default headers = []
/// post: func(url: string, body: list<u8>, headers: list<header>);
///
/// /// @symmetric a, b
/// mix: func(a: u32, b: u32) -> u32;
/// ```
///
/// A line of another form is only documentation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Notes {
    /// The parameters a call can leave out, by Squire name, and what each
    /// is then: a constant, as [`Constant`] shows it.
    pub defaults: Vec<(String, String)>,
    /// The parameters it treats alike.
    pub symmetric: Vec<String>,
}

impl Notes {
    /// The notes in `docs`, a function's whose parameters are `names`, of
    /// types `types`.
    pub fn read(docs: &str, names: &[String], types: &[AbiType]) -> Result<Notes, String> {
        let is_name = |s: &str| {
            let s = s.strip_prefix('%').unwrap_or(s);
            !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        };
        let param = |wit: &str| {
            let name = param_name(wit.trim_start_matches('%'));
            match names.iter().position(|n| *n == name) {
                Some(at) => Ok(at),
                None => Err(format!(
                    "its documentation names a parameter {wit}, which it does not have"
                )),
            }
        };
        let mut notes = Notes::default();
        let mut optional = BTreeSet::new();
        for line in docs.lines().map(str::trim) {
            if let Some(note) = line.strip_prefix("@default ")
                && let Some((name, value)) = note.split_once('=')
                && is_name(name.trim())
            {
                let at = param(name.trim())?;
                let value = constant(value).ok_or_else(|| {
                    format!("the default its documentation gives {} is no constant", names[at])
                })?;
                optional.insert(at);
                notes.defaults.push((names[at].clone(), value));
            } else if let Some(note) = line.strip_prefix("@symmetric ")
                && note.contains(',')
                && note.split(',').all(|name| is_name(name.trim()))
            {
                let alike: Vec<usize> = note
                    .split(',')
                    .map(|n| param(n.trim()))
                    .collect::<Result<_, _>>()?;
                if alike
                    .windows(2)
                    .any(|w| w[1] != w[0] + 1 || types[w[0]] != types[w[1]])
                {
                    return Err(format!(
                        "@symmetric is for parameters of one type side by side, in order: {note} are not"
                    ));
                }
                notes.symmetric = alike.iter().map(|at| names[*at].clone()).collect();
            }
        }
        if let Some(first) = optional.first()
            && let Some(at) = (*first..names.len()).find(|at| !optional.contains(at))
        {
            return Err(format!(
                "{} is required, so it goes before {}, which has a default",
                names[at], names[*first]
            ));
        }
        if let Some(name) = notes.symmetric.iter().find(|n| notes.default_of(n).is_some()) {
            return Err(format!("{name} has a default, so leave it out of @symmetric"));
        }
        Ok(notes)
    }

    /// The default of the parameter `name`, if it has one.
    pub fn default_of(&self, name: &str) -> Option<&str> {
        let found = self.defaults.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.as_str())
    }
}

/// The constant that `text` is, as [`Constant`] shows it.
fn constant(text: &str) -> Option<String> {
    let block = parse(text.trim()).ok()?;
    let [stmt] = &block.stmts[..] else { return None };
    let StmtKind::Expr(value) = &stmt.kind else {
        return None;
    };
    Some(Constant(&value.constant()?).to_string())
}

/// What a function is to a resource of the world, if anything: by the
/// resource's index in [`Descriptor::types`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuncKind {
    /// A function of an interface or the world.
    Free,
    /// `Counter.new`, which `Counter(...)` calls.
    Constructor(u32),
    /// `Counter.add(self, ...)`.
    Method(u32),
    /// `Counter.make(...)`, a static function.
    Static(u32),
    /// An imported resource's `drop`: the handle's `[resource-drop]`.
    Drop(u32),
    /// What the file asks about an interface it can do without, whether it is
    /// there (`available Clock`) or why it is not (`Clock.why_missing()`): a
    /// call of [`LINK`] with the import's name, its one parameter in WIT.
    Link,
}

impl FuncKind {
    /// The resource it belongs to.
    pub fn resource(self) -> Option<u32> {
        match self {
            FuncKind::Free | FuncKind::Link => None,
            FuncKind::Constructor(t) | FuncKind::Method(t) | FuncKind::Static(t) | FuncKind::Drop(t) => {
                Some(t)
            }
        }
    }
}

impl Func {
    /// Whether a call has to name the parameter `at`, as
    /// [`crate::check::Slot::named`]: it is optional, or beside another of
    /// its type.
    fn is_named(&self, at: usize) -> bool {
        let required = |at: usize| {
            let name = self.names.get(at)?;
            (name != "self" && self.notes.default_of(name).is_none()).then_some(name)
        };
        let Some(name) = required(at) else {
            return true;
        };
        let alike = |name| self.notes.symmetric.contains(name);
        [Some(at + 1), at.checked_sub(1)]
            .into_iter()
            .flatten()
            .any(|other| {
                required(other)
                    .is_some_and(|o| self.params[other] == self.params[at] && !(alike(name) && alike(o)))
            })
    }

    /// Its name in Squire: `wait_for`, or `Counter.add`.
    pub fn squire_name(&self, desc: &Descriptor) -> String {
        match self.kind.resource() {
            Some(t) => format!("{}.{}", desc.types[t as usize].name(), self.name),
            None => self.name.clone(),
        }
    }
}

/// Whether `name` is one of Squire's words, which a WIT name cannot
/// become.
fn is_keyword(name: &str) -> bool {
    name == "self" || crate::lexer::is_keyword(name)
}

/// A WIT name (`wall-clock`) as a Squire value or function name
/// (`wall_clock`).
pub fn value_name(wit: &str) -> Result<String, String> {
    let name = field_name(wit);
    if is_keyword(&name) {
        return Err(format!(
            "{wit} is a Squire keyword, so it cannot name a function or value"
        ));
    }
    Ok(name)
}

/// A WIT name as a Squire field's, which can be any word.
pub fn field_name(wit: &str) -> String {
    wit.replace('-', "_")
}

/// A WIT name as a Squire parameter's: one of Squire's words gets a `_`
/// after it (`in_`).
pub fn param_name(wit: &str) -> String {
    let name = field_name(wit);
    match is_keyword(&name) {
        true => name + "_",
        false => name,
    }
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
    /// `world squire:console/app`: a component of that WIT world.
    World(String),
    /// `use squire:todo/Todos` lines: an app (the `squire:console/app`
    /// world) that also imports each interface they name. Only those
    /// interfaces: a file cannot reach a service it does not `use`.
    Uses(Vec<Use>),
    /// `package squire:todo@0.1.0`, and any `use` lines: a package file, which
    /// exports the interfaces it serves (`provide Todos { ... }`, see
    /// [`crate::export`]) and imports what the lines name.
    Package(Package, Vec<Use>),
}

impl Header {
    /// Its `use` lines that name WIT interfaces.
    pub fn uses(&self) -> &[Use] {
        match self {
            Header::Uses(uses) | Header::Package(_, uses) => uses,
            Header::Program | Header::World(_) => &[],
        }
    }
}

/// A package file's `package squire:todo@0.1.0` line: the WIT package its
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
fn package_line(text: &str, line: usize) -> Result<Package, String> {
    parse_package(text, line).map_err(|why| {
        format!(
            "syntax error: line {line}: {why}: a package line names the file's WIT package and its version, like `package squire:todo@0.1.0`"
        )
    })
}

/// A package's name and version, `squire:todo@0.1.0`, on line `line`; or
/// why `text` is not that.
pub(crate) fn parse_package(text: &str, line: usize) -> Result<Package, String> {
    let text = text.trim();
    let Some((name, version)) = text.split_once('@') else {
        return Err(format!("`{text}` has no version"));
    };
    match name.split_once(':') {
        Some((ns, n)) if wit_word(ns) && wit_word(n) => {}
        _ => return Err(format!("`{name}` is not a package name")),
    }
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3
        || !parts
            .iter()
            .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(format!("`{version}` is not a version of three numbers"));
    }
    Ok(Package {
        name: name.to_string(),
        version: version.to_string(),
        line,
    })
}

/// One `use` line: `use squire:todo/Todos`, `use squire:todo/Todos@0.1`,
/// `use squire:todo/Todos as Tasks`, `use squire:clock/{Timer, WallClock}`,
/// `use squire:virtio/Device for "virtio:rng"`,
/// `use optional squire:random/Entropy`.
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
    /// What its one interface is for (`for "virtio:rng"`): a string for
    /// whoever links the import, WIT's `@external-id`. For an interface
    /// that hands out a device, it is the device's ID, which the kernel
    /// checks before the file's code runs.
    pub external_id: Option<String>,
    /// Whether the file can do without them (`use optional`): it runs where
    /// nothing provides them, and asks before it calls them.
    pub optional: bool,
    /// Its line, from 1.
    pub line: usize,
}

/// The interface that says whether an optional import is there, which an
/// `available Clock` asks.
pub const LINK: &str = "squire:link/optional";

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

/// The names between the braces of a `use` line. A comma can follow the
/// last one.
fn listed(names: &str) -> Vec<&str> {
    let names = names.trim();
    let names = names.strip_suffix(',').unwrap_or(names);
    names.split(',').map(str::trim).collect()
}

/// A colon path's text, `squire:todo/Todos@0.1` or `squire:clock/{Timer,
/// WallClock}`, with any `as Name` and `for "id"` after it: what `use`
/// lines and `provide squire:hw/Rng { ... }` blocks name. `bad` makes the
/// error for what is wrong.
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
    // The interfaces, then a version, an alias and an ID, in that order.
    let (names, rest) = match rest.strip_prefix('{') {
        Some(list) => {
            let Some((names, rest)) = list.split_once('}') else {
                return Err(bad("no } after the interfaces"));
            };
            (listed(names), rest)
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
        let a = a.trim_start();
        let (a, after) = a.split_once(' ').unwrap_or((a, ""));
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
        rest = after.trim_start();
    }
    let mut external_id = None;
    if let Some(id) = rest.strip_prefix("for ") {
        let id = id.trim();
        let Some(id) = id
            .strip_prefix('"')
            .and_then(|id| id.strip_suffix('"'))
            .filter(|id| {
                !id.is_empty()
                    && id
                        .chars()
                        .all(|c| (c.is_ascii_graphic() || c == ' ') && !matches!(c, '"' | '\\'))
            })
        else {
            return Err(bad(&format!(
                "`for` takes an ID in quotes, like `for \"virtio:rng\"`, not `{id}`"
            )));
        };
        if names.len() != 1 {
            return Err(bad(
                "`for` says what one interface is for, not a list: give that interface a use line of its own",
            ));
        }
        external_id = Some(id.to_string());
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
        external_id,
        optional: false,
        line,
    })
}

/// One `use` line's text after `use `.
fn parse_use(text: &str, line: usize) -> Result<Use, String> {
    let bad = |why: &str| {
        format!(
            "syntax error: line {line}: {why}: a use line names an interface as Squire code calls it, like `use squire:todo/Todos`, `use squire:todo/Todos@0.1`, `use squire:todo/Todos as Tasks`, `use squire:clock/{{Timer, WallClock}}`, `use squire:virtio/Device for \"virtio:rng\"` or `use optional squire:random/Entropy`"
        )
    };
    let Some(path) = text.trim_start().strip_prefix("optional ") else {
        return parse_path(text, line, &bad);
    };
    Ok(Use {
        optional: true,
        ..parse_path(path, line, &bad)?
    })
}

/// A `use` line that names items of a module or library (see
/// [`crate::package`]): `use @/commands/ls/run as ls`, `use http/{Url, get}`,
/// or in a library's root, `pub use @/url/Url`.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleUse {
    /// Whether it is a module of the same package (`@/url/Url`), and not a
    /// library (`http/Url`).
    pub own: bool,
    /// The module's path from the package's folder, or a library's name.
    pub path: Vec<String>,
    /// Each item, and the name it goes by here if not its own.
    pub items: Vec<(String, Option<String>)>,
    /// Whether it passes them on (`pub use`).
    pub public: bool,
    /// Its line, from 1.
    pub line: usize,
}

impl ModuleUse {
    /// The module or library, as the line writes it.
    pub fn from(&self) -> String {
        format!("{}{}", if self.own { "@/" } else { "" }, self.path.join("/"))
    }
}

/// Whether `s` can be an item's name: a word, capitalized or not.
fn item_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !is_keyword(s)
}

/// The text after `use `, for a line that names items of a module.
fn parse_module_use(text: &str, public: bool, line: usize) -> Result<ModuleUse, String> {
    let bad = |why: String| {
        Err(format!(
            "syntax error: line {line}: {why}: a use line names items of a module by its path, where @ is the package's folder, like `use @/url/Url` or `use @/commands/ls/run as ls`, or of a library, like `use http/{{Url, get}}`"
        ))
    };
    if text.starts_with("optional ") {
        return bad("only an interface of another component can be optional".into());
    }
    let (path, items) = match text.split_once('{') {
        Some((path, list)) => {
            let Some((items, rest)) = list.split_once('}') else {
                return bad("no } after the items".into());
            };
            if !rest.trim().is_empty() {
                return bad(format!("`{}` is not part of it", rest.trim()));
            }
            let Some(path) = path.strip_suffix('/') else {
                return bad("no / before {".into());
            };
            (path, items)
        }
        None => {
            let whole = text.split(' ').next().unwrap_or_default();
            let Some((path, _)) = whole.rsplit_once('/') else {
                return bad(format!("`{whole}` has no item, only a module"));
            };
            (path, &text[path.len() + 1..])
        }
    };
    let (own, path) = match path.split_once('/') {
        Some(("@", path)) => (true, path),
        None if path == "@" => {
            return bad(format!("`{text}` names no module"));
        }
        _ => (false, path),
    };
    let path: Vec<String> = path.split('/').map(String::from).collect();
    if let Some(part) = path.iter().find(|p| !crate::package::module_name(p)) {
        return bad(format!("`{part}` is not a module's name"));
    }
    let capital = |s: &str| s.starts_with(|c: char| c.is_ascii_uppercase());
    let mut named = Vec::new();
    for item in listed(items) {
        let (name, alias) = match item.split_once(" as ") {
            Some((name, alias)) => (name.trim(), Some(alias.trim())),
            None => (item, None),
        };
        if let Some(wrong) = [Some(name), alias].into_iter().flatten().find(|n| !item_name(n)) {
            return bad(format!("`{wrong}` is not an item's name"));
        }
        if let Some(alias) = alias
            && capital(alias) != capital(name)
        {
            return bad(format!(
                "{alias} cannot stand for {name}: a type is Capitalized, and nothing else is"
            ));
        }
        if let Some(alias) = alias
            && crate::builtins::find(alias).is_some()
        {
            return bad(format!("{alias} is built in: pick another name"));
        }
        named.push((name.to_string(), alias.map(String::from)));
    }
    Ok(ModuleUse {
        own,
        path,
        items: named,
        public,
        line,
    })
}

/// A file's header lines, read, and its code.
pub struct FileHeader {
    pub header: Header,
    /// Its `use` lines that name items of modules.
    pub modules: Vec<ModuleUse>,
    /// The file with the header lines blanked, so that line numbers stay
    /// the same.
    pub code: String,
}

/// What a Squire file's first lines say it is ([`Header`]), and the file
/// with those lines blanked, so that line numbers stay the same. Comments
/// and blank lines may come before and between them.
pub fn header(source: &str) -> Result<(Header, String), String> {
    let source = Source::from(source);
    let header = source.header()?;
    Ok((header, source.root_code()?))
}

/// [`header`], for a file whose first line is number `base` + 1 in its
/// package.
pub fn file_header(source: &str, base: usize) -> Result<FileHeader, String> {
    let mut modules = Vec::new();
    let mut out = String::with_capacity(source.len());
    let mut header = Header::Program;
    let mut rest_at = source.len();
    let mut offset = 0;
    let mut next = base;
    while offset < source.len() {
        let index = next;
        let first = source[offset..].split_inclusive('\n').next().unwrap_or_default();
        // A `use` line's list can go on over more lines.
        let list = use_list(&source[offset..]);
        let line = match &list {
            Some((_, len)) => &source[offset..offset + len],
            None => first,
        };
        next += line.split_inclusive('\n').count();
        let trimmed = list.as_ref().map_or(line, |(joined, _)| joined).trim();
        let blank = |out: &mut String| out.extend(line.chars().filter(|&c| c == '\n'));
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
                Header::Uses(_) | Header::Package(..) => {
                    return Err(format!(
                        "syntax error: line {}: a file names a world or uses interfaces, not both: the world says what it imports",
                        index + 1
                    ));
                }
            }
            blank(&mut out);
        } else if let Some(text) = trimmed.strip_prefix("package ") {
            let package = package_line(text, index + 1)?;
            header = match header {
                Header::Program => Header::Package(package, Vec::new()),
                Header::Uses(uses) => Header::Package(package, uses),
                Header::Package(..) => {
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
        } else if let Some((public, text)) = module_use(trimmed) {
            modules.push(parse_module_use(text, public, index + 1)?);
            blank(&mut out);
        } else if let Some(text) = trimmed.strip_prefix("use ") {
            let one = parse_use(text, index + 1)?;
            match &mut header {
                Header::Program => header = Header::Uses(vec![one]),
                Header::Uses(uses) | Header::Package(_, uses) => uses.push(one),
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
    Ok(FileHeader {
        header,
        modules,
        code: out,
    })
}

/// The `use` line that `source` starts with, if its list goes on over more
/// lines, up to the line with the `}`: as one line without its comments,
/// and how many bytes of `source` it takes.
fn use_list(source: &str) -> Option<(String, usize)> {
    let mut lines = source.split_inclusive('\n');
    let code = |line: &str| line.split("//").next().unwrap_or_default().trim().to_string();
    let first = lines.next()?;
    let mut joined = code(first);
    let start = joined.strip_prefix("pub ").unwrap_or(&joined).trim_start();
    let (path, names) = start.strip_prefix("use ")?.split_once('{')?;
    // An ID in quotes (`for "a{b"`) is no list.
    if path.contains('"') || names.contains('}') {
        return None;
    }
    let mut len = first.len();
    for line in lines {
        len += line.len();
        let line = code(line);
        let names = line.split('}').next().unwrap_or_default();
        // Not a list of names: the list has no end, and this is code.
        if names.contains(['{', '(', '=', ':', '"']) {
            return None;
        }
        joined.push(' ');
        joined.push_str(&line);
        if line.contains('}') {
            return Some((joined, len));
        }
    }
    None
}

/// The path of a `use` line that names items of a module, and whether it
/// is a `pub use`. (A WIT interface's path has a colon.)
fn module_use(line: &str) -> Option<(bool, &str)> {
    let (public, text) = match line.strip_prefix("pub ") {
        Some(rest) => (true, rest.trim_start().strip_prefix("use ")?),
        None => (false, line.strip_prefix("use ")?),
    };
    let text = text.split("//").next().unwrap_or_default().trim();
    (!text.contains(':')).then_some((public, text))
}

/// The world a Squire file names on its first line (`world
/// squire:console/app`), and the file with that line blanked, so that line
/// numbers stay the same. Comments and blank lines may come first.
pub fn world_of(source: &str) -> Result<(String, String), String> {
    match header(source)? {
        (Header::World(world), rest) => Ok((world, rest)),
        _ => {
            Err("a Squire module starts with the world it implements, like `world squire:console/app`".into())
        }
    }
}

impl Descriptor {
    /// The names its imports define in Squire: types and interfaces.
    pub(crate) fn world_names(&self) -> HashSet<String> {
        let interfaces = self.imports.iter().filter_map(|f| f.interface.as_deref());
        let types = self.types.iter().map(|t| t.name().to_string());
        interfaces
            .map(type_name)
            .chain(types.filter(|t| !self.defined.contains(t)))
            .collect()
    }

    /// The global name of the function of the file an export calls:
    /// `add`, or in a package file, `Todos.add`.
    pub fn export_name(&self, func: &Func) -> String {
        match (func.kind, &func.interface, self.package_file) {
            (FuncKind::Free, Some(interface), true) => format!("{}.{}", type_name(interface), func.name),
            _ => func.squire_name(self),
        }
    }

    /// Whether the file's function for the export `func` is a static
    /// function (`fn Counter.new`, or in a package file, `fn Todos.add`).
    pub fn export_is_static(&self, func: &Func) -> bool {
        match func.kind {
            FuncKind::Constructor(_) | FuncKind::Static(_) => true,
            FuncKind::Free => self.package_file && func.interface.is_some(),
            FuncKind::Method(_) | FuncKind::Drop(_) | FuncKind::Link => false,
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
            Tuple(parts) => Ty::tuple(parts.iter().map(|t| self.squire_type(t)).collect()),
            Named(i) | Own(i) | Borrow(i) => Ty::named(self.types[*i as usize].name(), vec![]),
            Stream(k) => Ty::named(crate::check::STREAM, vec![Ty::Bytes, self.stream_error(*k)]),
        }
    }

    /// Whether a value of `ty` moves across rather than being lent: it is
    /// or holds a stream, or an owned resource that the world imports (or
    /// a `resource` the file defines, which [`check_world`] asks the
    /// checker about).
    pub fn moves(&self, ty: &AbiType) -> bool {
        self.holds(ty, &mut |t| matches!(t, AbiType::Own(_) | AbiType::Stream(_)))
    }

    /// The Squire type of the error that streams of kind `k` can end with.
    fn stream_error(&self, k: u32) -> Ty {
        let error = self.streams[k as usize].as_ref();
        error.map_or(Ty::Nil, |t| self.squire_type(t))
    }

    /// The number that the preamble calls `call` by, for streams of kind `k`.
    pub fn stream_call(&self, k: usize, call: StreamCall) -> usize {
        self.imports.len() + k * StreamCall::ALL.len() + call as usize
    }

    /// Whether each function the preamble calls the host for can suspend, by
    /// number.
    fn host_waits(&self) -> Vec<bool> {
        let streams = self.streams.iter().flat_map(|_| StreamCall::ALL);
        let imports = self.imports.iter().map(|f| f.is_async);
        imports.chain(streams.map(StreamCall::waits)).collect()
    }

    /// Whether `func` passes a stream.
    pub fn passes_stream(&self, func: &Func) -> bool {
        let mut types = func.params.iter().chain(&func.result);
        types.any(|t| self.holds(t, &mut |t| matches!(t, AbiType::Stream(_))))
    }

    /// Fail if a function passes a stream and is not async, or a stream can
    /// end with a resource.
    fn check_streams(&self) -> Result<(), String> {
        for func in self.imports.iter().chain(&self.exports) {
            if !func.is_async && self.passes_stream(func) {
                return Err(format!(
                    "{} passes a stream, which goes on after it returned: it has to be an async func",
                    func.name
                ));
            }
        }
        for error in self.streams.iter().flatten() {
            let tied = |t: &AbiType| matches!(t, AbiType::Own(_) | AbiType::Borrow(_) | AbiType::Stream(_));
            if self.holds(error, &mut |t| tied(t)) {
                return Err("a stream cannot end with a resource or another stream yet".into());
            }
        }
        Ok(())
    }

    /// The code that reads and writes the streams that cross. One that
    /// comes in is a Stream like any other, which a function writes: it
    /// reads the component model's stream. One that goes out is read by a
    /// function that writes it there, which runs as a task of its own.
    /// Before each item, that writes no bytes, which waits until the reader
    /// wants more or left: so the item's own writer waits for that too.
    fn stream_code(&self, out: &mut String) {
        for k in 0..self.streams.len() {
            let error = self.stream_error(k as u32);
            let call = |call| format!("{HOST}({}", self.stream_call(k, call));
            use StreamCall::*;
            _ = write!(
                out,
                "resource Ends__{k} {{ stream: U32, end: U32 }}
fn Ends__{k}.drop(self) -> Nil {{ {drop_read}, 0, self.stream, self.end) }}
fn __stream_code{k}() -> U32 {{ {copied}, 0) }}
fn __stream_read{k}(stream: U32) -> Bytes {{ await {read}, 0, stream) }}
fn __stream_read_end{k}(end: U32) -> Result<Nil, {error}> {{ await {read_end}, 0, end) }}
fn __stream_write{k}(stream: U32, part: Bytes) -> U32 {{ await {write}, 0, stream, part) }}
fn __stream_write_end{k}(end: U32, how: Result<Nil, {error}>) -> Nil {{ await {write_end}, 0, end, how) }}
fn __stream_drop{k}(stream: U32) -> Nil {{ {drop_write}, 0, stream) }}
fn __stream_drop_end{k}(end: U32) -> Nil {{ {drop_end}, 0, end) }}
fn {stream_in}(stream: U32, end: U32) -> Stream<Bytes, {error}> {{
    __stream_parts{k}(Ends__{k} {{ stream: stream, end: end }})
}}
fn __stream_parts{k}(own from: Ends__{k}) -> Stream<Bytes, {error}> {{
    var open = true
    while open {{
        let part = await __stream_read{k}(from.stream)
        open = int(__stream_code{k}()) % 16 == 0
        if part.len() > 0 {{
            yield part
        }}
    }}
    (await __stream_read_end{k}(from.end))?
}}
fn {stream_out}(own from: Stream<Bytes, {error}>, stream: U32, end: U32) -> Nil {{
    let how = await __stream_send{k}(from, stream)
    __stream_drop{k}(stream)
    await __stream_write_end{k}(end, how)
    __stream_drop_end{k}(end)
}}
fn __stream_send{k}(own from: Stream<Bytes, {error}>, stream: U32) -> Result<Nil, {error}> {{
    if int(await __stream_write{k}(stream, bytes(0))) % 16 != 0 {{
        return Ok(nil)
    }}
    for await item in from {{
        let part = item?
        var start = 0
        while start < part.len() {{
            let end = if part.len() - start > {MAX_PART} {{ start + {MAX_PART} }} else {{ part.len() }}
            let code = int(await __stream_write{k}(stream, part.slice(start, end)))
            start += code / 16
            if code % 16 != 0 {{
                return Ok(nil)
            }}
        }}
        if int(await __stream_write{k}(stream, bytes(0))) % 16 != 0 {{
            return Ok(nil)
        }}
    }}
    Ok(nil)
}}
",
                drop_read = call(DropRead),
                copied = call(Copied),
                read = call(Read),
                read_end = call(ReadEnd),
                write = call(Write),
                write_end = call(WriteEnd),
                drop_write = call(DropWrite),
                drop_end = call(DropWriteEnd),
                stream_in = stream_in(k),
                stream_out = stream_out(k),
            );
        }
    }

    /// Whether `ty` is or holds a type `is` says yes to.
    fn holds(&self, ty: &AbiType, is: &mut dyn FnMut(&AbiType) -> bool) -> bool {
        if is(ty) {
            return true;
        }
        match ty {
            AbiType::List(t) | AbiType::Option(t) => self.holds(t, is),
            AbiType::Result(a, b) => [a, b].into_iter().flatten().any(|t| self.holds(t, is)),
            AbiType::Tuple(parts) => parts.iter().any(|t| self.holds(t, is)),
            AbiType::Named(i) => match &self.types[*i as usize] {
                TypeDef::Record { fields, .. } => fields.iter().any(|(_, t)| self.holds(t, is)),
                TypeDef::Enum { cases, .. } => cases
                    .iter()
                    .filter_map(|(_, t)| t.as_ref())
                    .any(|t| self.holds(t, is)),
                TypeDef::Resource { .. } => false,
            },
            _ => false,
        }
    }

    /// Whether the type `index` is only the named fields of an enum's case
    /// ([`case_fields`]), and nothing else uses it.
    fn only_fields(&self, index: u32) -> bool {
        fn names(ty: &AbiType, index: u32) -> bool {
            match ty {
                AbiType::List(t) | AbiType::Option(t) => names(t, index),
                AbiType::Result(a, b) => [a, b].into_iter().flatten().any(|t| names(t, index)),
                AbiType::Tuple(parts) => parts.iter().any(|t| names(t, index)),
                AbiType::Named(i) => *i == index,
                _ => false,
            }
        }
        let mut fields = false;
        for def in &self.types {
            match def {
                TypeDef::Record { fields, .. } => {
                    if fields.iter().any(|(_, t)| names(t, index)) {
                        return false;
                    }
                }
                TypeDef::Enum { cases, .. } => {
                    for (i, (_, holds)) in cases.iter().enumerate() {
                        if !holds.as_ref().is_some_and(|t| names(t, index)) {
                            continue;
                        }
                        if case_fields(&self.types, def, i).is_none() {
                            return false;
                        }
                        fields = true;
                    }
                }
                TypeDef::Resource { .. } => {}
            }
        }
        let mut funcs = self.imports.iter().chain(&self.exports);
        let mut errors = self.streams.iter().flatten();
        fields
            && !errors.any(|t| names(t, index))
            && !funcs.any(|f| f.params.iter().chain(&f.result).any(|t| names(t, index)))
    }

    /// The resources the world exports, by index in [`Self::types`].
    pub fn exported_resources(&self) -> impl Iterator<Item = (u32, &str)> {
        self.types.iter().enumerate().filter_map(|(i, def)| match def {
            TypeDef::Resource {
                name,
                imported: false,
            } => Some((i as u32, name.as_str())),
            _ => None,
        })
    }

    /// Fail if the world uses a resource in a way Squire cannot pass yet:
    /// a borrow anywhere but as a parameter itself, or a resource the
    /// file defines anywhere but in its exports' parameters and results.
    fn check_resources(&self) -> Result<(), String> {
        let exported = |t: &AbiType| match t {
            AbiType::Own(i) | AbiType::Borrow(i) => {
                matches!(self.types[*i as usize], TypeDef::Resource { imported: false, .. })
            }
            _ => false,
        };
        let borrow = |t: &AbiType| matches!(t, AbiType::Borrow(_));
        let nested_borrow = |t: &AbiType| match t {
            AbiType::Borrow(_) => false,
            t => self.holds(t, &mut |t| matches!(t, AbiType::Borrow(_))),
        };
        for def in &self.types {
            let mut held = Vec::new();
            match def {
                TypeDef::Record { fields, .. } => held.extend(fields.iter().map(|(_, t)| t)),
                TypeDef::Enum { cases, .. } => held.extend(cases.iter().filter_map(|(_, t)| t.as_ref())),
                TypeDef::Resource { .. } => {}
            }
            for t in held {
                if self.holds(t, &mut |t| exported(t)) {
                    return Err(format!(
                        "{} holds a resource the world exports: Squire passes those only as an export's parameter or result",
                        def.name()
                    ));
                }
                if self.holds(t, &mut |t| borrow(t)) {
                    return Err(format!(
                        "{} holds a borrow: Squire lends a resource only as a parameter",
                        def.name()
                    ));
                }
            }
        }
        for func in &self.imports {
            if func
                .params
                .iter()
                .chain(&func.result)
                .any(|t| self.holds(t, &mut |t| exported(t)))
            {
                return Err(format!(
                    "the import {} uses a resource the world exports: Squire cannot pass those to an import yet",
                    func.name
                ));
            }
        }
        for func in self.imports.iter().chain(&self.exports) {
            if func.params.iter().any(nested_borrow)
                || func.result.iter().any(|t| self.holds(t, &mut |t| borrow(t)))
            {
                return Err(format!(
                    "{} has a borrow inside another type: Squire lends a resource only as a parameter itself",
                    func.name
                ));
            }
        }
        Ok(())
    }

    /// The Squire type of a function.
    pub fn fn_type(&self, func: &Func) -> Ty {
        let params = match func.kind {
            FuncKind::Link => Vec::new(),
            _ => func.params.iter().map(|t| self.squire_type(t)).collect(),
        };
        let ret = func.result.as_ref().map_or(Ty::Nil, |t| self.squire_type(t));
        Ty::func(params, ret)
    }

    /// The global name of the import `func` in the file: `wait_for`,
    /// `Counter.add`, or `Clock.now`, a function of an interface.
    pub fn import_name(&self, func: &Func) -> String {
        match (&func.interface, func.kind) {
            (Some(interface), FuncKind::Free | FuncKind::Link) => {
                format!("{}.{}", type_name(interface), func.name)
            }
            _ => func.squire_name(self),
        }
    }

    /// Whether one of `fakes` stands in for what the import `func` is part
    /// of, its interface or its resource, whether it has the function or
    /// not.
    pub(crate) fn has_fake(&self, func: &Func, fakes: &[Faked]) -> bool {
        match (func.kind.resource(), &func.interface) {
            (Some(t), _) => faked_type(fakes, self.types[t as usize].name()),
            (None, Some(interface)) => fakes.iter().any(|f| *f.name == *type_name(interface)),
            (None, None) => false,
        }
    }

    /// The function with which a fake of the optional `interface` says
    /// whether it is there, `fn available() -> Bool`; without it, it is. None
    /// if that is a function of the interface.
    fn fake_says(&self, interface: &str) -> Option<String> {
        let says = format!("{}.available", type_name(interface));
        let taken = self.imports.iter().any(|f| self.import_name(f) == says);
        (!taken).then_some(says)
    }

    /// The functions of interfaces the file can do without, each with its
    /// interface, and whether that has to be there to call it (or missing,
    /// for `why_missing`). A resource's methods need no provider: whoever has
    /// the resource got it from one.
    fn optional_functions(&self) -> BTreeMap<Rc<str>, (Rc<str>, bool)> {
        let functions = self.imports.iter().filter_map(|f| {
            let there = match f.kind {
                FuncKind::Free | FuncKind::Constructor(_) | FuncKind::Static(_) => true,
                FuncKind::Link if f.name == WHY_MISSING => false,
                _ => return None,
            };
            let interface = f.interface.as_ref()?;
            let optional = self.optional.iter().any(|(name, _)| name == interface);
            optional.then(|| (self.import_name(f).into(), (type_name(interface).into(), there)))
        });
        functions.collect()
    }

    /// Whether one of `fakes` stands in for the import `func`. With a
    /// resource goes its drop: the fake's resource has its own, or none.
    fn is_faked(&self, func: &Func, fakes: &[Faked]) -> bool {
        let name = self.import_name(func);
        fakes.iter().any(|f| f.fns.iter().any(|(n, _)| **n == *name))
            || matches!(func.kind, FuncKind::Drop(t) if faked_type(fakes, self.types[t as usize].name()))
    }

    /// Define the world's types that `has` says, by their indexes, in Squire.
    fn define_types(&self, out: &mut String, has: &dyn Fn(usize) -> bool) {
        for (i, def) in self.types.iter().enumerate() {
            // Some case's named fields, and nothing else: no type of its
            // own.
            if self.only_fields(i as u32) {
                continue;
            }
            if !has(i) {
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
                TypeDef::Enum { name, cases, .. } => {
                    _ = write!(out, "enum {name} {{");
                    for (i, (case, ty)) in cases.iter().enumerate() {
                        let sep = if i == 0 { " " } else { ", " };
                        if let Some(fields) = case_fields(&self.types, def, i) {
                            let fields: Vec<String> = fields
                                .iter()
                                .map(|(field, ty)| format!("{field}: {}", self.squire_type(ty)))
                                .collect();
                            _ = write!(out, "{sep}{case} {{ {} }}", fields.join(", "));
                            continue;
                        }
                        match ty {
                            Some(ty) => _ = write!(out, "{sep}{case}({})", self.squire_type(ty)),
                            None => _ = write!(out, "{sep}{case}"),
                        }
                    }
                    out.push_str(" }\n");
                }
                TypeDef::Resource { name, imported: true } => {
                    _ = writeln!(out, "resource {name} {{ {IMPORTED_HANDLE}: U32 }}");
                }
                TypeDef::Resource { imported: false, .. } => {}
            }
        }
    }

    /// The types that those with the indexes `from` are made of, and they
    /// themselves.
    fn reaches(&self, from: &[u32]) -> BTreeSet<u32> {
        let mut all = BTreeSet::new();
        let mut next = from.to_vec();
        fn named(ty: &AbiType, out: &mut Vec<u32>) {
            match ty {
                AbiType::List(t) | AbiType::Option(t) => named(t, out),
                AbiType::Result(a, b) => [a, b].into_iter().flatten().for_each(|t| named(t, out)),
                AbiType::Tuple(parts) => parts.iter().for_each(|t| named(t, out)),
                AbiType::Named(i) | AbiType::Own(i) | AbiType::Borrow(i) => out.push(*i),
                _ => {}
            }
        }
        while let Some(i) = next.pop() {
            if !all.insert(i) {
                continue;
            }
            match &self.types[i as usize] {
                TypeDef::Record { fields, .. } => fields.iter().for_each(|(_, t)| named(t, &mut next)),
                TypeDef::Enum { cases, .. } => {
                    cases
                        .iter()
                        .filter_map(|(_, t)| t.as_ref())
                        .for_each(|t| named(t, &mut next));
                }
                TypeDef::Resource { .. } => {}
            }
        }
        all
    }

    /// The Squire code that defines the world's types and imports: each
    /// imported interface is a type (a record with no fields), and each of
    /// its functions a static function of that type. The interface is not
    /// a value a program could hold or pass on. An imported resource is a
    /// Squire resource holding its handle, its functions its methods and
    /// static functions, and its drop the handle's. An exported resource
    /// is the file's to define.
    ///
    /// What `fakes` define is left out: it is in the file.
    pub fn preamble(&self, fakes: &[Faked]) -> Result<String, String> {
        self.check_resources()?;
        self.check_streams()?;
        let mut out = String::new();
        let mut names = BTreeSet::new();
        let mut taken = |name: &str| -> Result<(), String> {
            match names.insert(name.to_string()) {
                true => Ok(()),
                false => Err(format!("the world uses the name {name} for two things")),
            }
        };
        for (i, def) in self.types.iter().enumerate() {
            if !self.only_fields(i as u32) {
                taken(def.name())?;
            }
        }
        self.define_types(&mut out, &|i| {
            let name = self.types[i].name();
            // A package file defines its exports' types itself.
            !faked_type(fakes, name) && !self.defined.iter().any(|d| d == name)
        });
        for (ty, code) in &self.code {
            let ty = self.types[*ty as usize].name();
            if !faked_type(fakes, ty) && !self.defined.iter().any(|d| d == ty) {
                _ = writeln!(out, "{code}");
            }
        }
        let mut interfaces = BTreeSet::new();
        // Whether the type of why one is missing has its method.
        let mut explained = false;
        for (index, func) in self.imports.iter().enumerate() {
            if let (Some(interface), None) = (&func.interface, func.kind.resource())
                && interfaces.insert(interface.clone())
            {
                let ty = type_name(interface);
                // An interface of one resource, both of one name.
                let resource = |def: &TypeDef| matches!(def, TypeDef::Resource { .. }) && def.name() == ty;
                let free = |f: &Func| f.kind == FuncKind::Free && f.interface.as_ref() == Some(interface);
                if self.imports.iter().any(free) || !self.types.iter().any(resource) {
                    taken(&ty)?;
                    _ = writeln!(out, "record {ty} {{}}");
                }
            }
            if self.is_faked(func, fakes) {
                continue;
            }
            if let (Some(interface), FuncKind::Link, Some(result)) =
                (&func.interface, func.kind, &func.result)
            {
                let import = self.optional.iter().find(|(name, _)| name == interface);
                let (_, import) = import.ok_or("an optional import without a name")?;
                let fake = fakes.iter().find(|f| *f.name == *type_name(interface));
                let says = self.fake_says(interface);
                let says = says.filter(|s| fake.is_some_and(|f| f.fns.iter().any(|(name, _)| **name == **s)));
                let result = self.squire_type(result);
                let answer = match (func.name == WHY_MISSING, says, fake) {
                    (false, Some(says), _) => format!("{says}()"),
                    (false, None, Some(_)) => "true".into(),
                    // Nothing is there in a test but what it has fakes of.
                    (false, None, None) if self.source.is_for_tests() => "false".into(),
                    (true, ..) if self.source.is_for_tests() => ".NoProvider".into(),
                    _ => format!("{HOST}({index}, 0, {import:?})"),
                };
                _ = writeln!(
                    out,
                    "fn {}.{}() -> {result} {{ {answer} }}",
                    type_name(interface),
                    func.name
                );
                if func.name == WHY_MISSING && !std::mem::replace(&mut explained, true) {
                    _ = writeln!(
                        out,
                        "fn {result}.message(self) -> Str {{ match self {{ .NoProvider => \"nothing provides it\", .Unsupported(why) | .Failed(why) => why }} }}"
                    );
                }
                continue;
            }
            let ret = func.result.as_ref().map_or(Ty::Nil, |t| self.squire_type(t));
            // A method's first parameter is `self`.
            let method = matches!(func.kind, FuncKind::Method(_) | FuncKind::Drop(_));
            let params = &func.names;
            let typed: Vec<String> = func
                .params
                .iter()
                .zip(params)
                .skip(usize::from(method))
                .map(|(t, p)| {
                    let own = if self.moves(t) { "own " } else { "" };
                    let default = func.notes.default_of(p);
                    let default = default.map_or(String::new(), |value| format!(" = {value}"));
                    format!("{own}{p}: {}{default}", self.squire_type(t))
                })
                .collect();
            let typed = match method {
                true => std::iter::once("self".to_string())
                    .chain(typed)
                    .collect::<Vec<_>>(),
                false => typed,
            };
            // Which arguments `__host` takes for good, rather than borrows.
            let mut owns = 0u64;
            for (i, t) in func.params.iter().enumerate() {
                if self.moves(t) {
                    owns |= 1 << i.min(63);
                }
            }
            if func.params.len() > 63 {
                return Err(format!("{} takes too many parameters", func.name));
            }
            let args: String = params.iter().map(|p| format!(", {p}")).collect();
            // An async import's call can suspend.
            let wait = if func.is_async { "await " } else { "" };
            let call = format!("{wait}{HOST}({index}, {owns}{args})");
            let ret = match &func.notes.symmetric[..] {
                [] => format!(" -> {ret}"),
                names => format!(" -> {ret} symmetric({})", names.join(", ")),
            };
            match (&func.interface, func.kind.resource()) {
                (_, Some(t)) => {
                    let ty = self.types[t as usize].name();
                    _ = writeln!(
                        out,
                        "fn {ty}.{}({}){ret} {{ {call} }}",
                        func.name,
                        typed.join(", ")
                    );
                }
                (Some(interface), None) => {
                    let ty = type_name(interface);
                    _ = writeln!(
                        out,
                        "fn {ty}.{}({}){ret} {{ {call} }}",
                        func.name,
                        typed.join(", ")
                    );
                }
                (None, None) => {
                    taken(&func.name)?;
                    _ = writeln!(out, "fn {}({}){ret} {{ {call} }}", func.name, typed.join(", "));
                }
            }
        }
        self.stream_code(&mut out);
        Ok(out)
    }
}

/// The most bytes a Stream that crosses reads or writes at a time.
pub const MAX_PART: u32 = 64 << 10;

/// Whether one of `fakes` defines the world's type `name`: its interface's,
/// or one that comes along with it from another (`Buffer` with a `Device`
/// whose queues take buffers).
fn faked_type(fakes: &[Faked], name: &str) -> bool {
    fakes.iter().any(|f| f.types.iter().any(|t| *t.name == *name))
}

/// A Squire file, checked against its world, ready to run.
pub struct Module {
    interp: Interp,
    /// The prelude, the code [`Descriptor::preamble`] made, and the file:
    /// checked, to run in this order.
    programs: Vec<Block>,
    /// Each export's function name, and which of its arguments are
    /// imported resources lent to it, which it drops (the borrow's
    /// handle) once it returns.
    exports: Vec<(Rc<str>, Vec<bool>)>,
    /// The resources the world exports that the file handed out.
    pub tables: Tables,
}

/// The resources of the types the world exports that the file handed
/// out, by type: a handle's representation is the index of its slot.
#[derive(Default)]
pub struct Tables {
    tables: std::collections::BTreeMap<u32, Table>,
}

#[derive(Default)]
struct Table {
    slots: Vec<Option<Value>>,
    free: Vec<u32>,
}

impl Tables {
    /// Keep `value`, of type `t`: its representation.
    pub fn put(&mut self, t: u32, value: Value) -> u32 {
        let table = self.tables.entry(t).or_default();
        match table.free.pop() {
            Some(rep) => {
                table.slots[rep as usize] = Some(value);
                rep
            }
            None => {
                table.slots.push(Some(value));
                table.slots.len() as u32 - 1
            }
        }
    }

    /// The value represented by `rep`, lent.
    pub fn get(&self, t: u32, rep: u32) -> Result<Value, String> {
        self.tables
            .get(&t)
            .and_then(|table| table.slots.get(rep as usize).cloned().flatten())
            .ok_or_else(|| format!("no resource {rep}"))
    }

    /// The value represented by `rep`, taken out: none if it was already.
    pub fn take(&mut self, t: u32, rep: u32) -> Option<Value> {
        let table = self.tables.get_mut(&t)?;
        let value = table.slots.get_mut(rep as usize)?.take()?;
        table.free.push(rep);
        Some(value)
    }
}

/// What the component model gives a component for each resource it
/// exports: its `[resource-new]`, `[resource-rep]` and `[resource-drop]`.
pub trait Intrinsics {
    /// A new handle owning the resource of type `t` represented by `rep`.
    fn resource_new(&mut self, t: u32, rep: u32) -> Result<u32, String>;
    /// The representation of the resource `handle` owns.
    fn resource_rep(&mut self, t: u32, handle: u32) -> Result<u32, String>;
    /// Drop `handle`, which the component owns. Its destructor then runs
    /// for the representation (and finds it taken: see
    /// `Boundary`'s `lift_resource`).
    fn resource_drop(&mut self, t: u32, handle: u32) -> Result<(), String>;
}

/// A component's memory, with its resources: what lifting and lowering
/// a module's values needs ([`crate::abi::Abi`]).
pub struct Boundary<'a> {
    pub mem: &'a mut dyn crate::abi::Memory,
    pub tables: &'a mut Tables,
    pub intrinsics: &'a mut dyn Intrinsics,
}

impl crate::abi::Memory for Boundary<'_> {
    fn read(&self, ptr: u32, out: &mut [u8]) -> Result<(), String> {
        self.mem.read(ptr, out)
    }
    fn write(&mut self, ptr: u32, data: &[u8]) -> Result<(), String> {
        self.mem.write(ptr, data)
    }
    fn alloc(&mut self, size: u32, align: u32) -> Result<u32, String> {
        self.mem.alloc(size, align)
    }
    fn free(&mut self, ptr: u32, size: u32, align: u32) {
        self.mem.free(ptr, size, align)
    }

    /// An exported resource: lent, the one its representation names; owned,
    /// the one its handle owns, taken out of the table, the handle then
    /// dropped (its destructor finds nothing to drop).
    fn lift_resource(
        &mut self,
        t: u32,
        name: &str,
        imported: bool,
        own: bool,
        bits: u32,
    ) -> Result<Value, String> {
        match (imported, own) {
            (true, _) => Ok(crate::abi::imported_resource(name, bits)),
            (false, false) => self.tables.get(t, bits),
            (false, true) => {
                let rep = self.intrinsics.resource_rep(t, bits)?;
                let value = self
                    .tables
                    .take(t, rep)
                    .ok_or_else(|| format!("no resource {rep}"))?;
                self.intrinsics.resource_drop(t, bits)?;
                Ok(value)
            }
        }
    }

    /// An exported resource, owned: kept in the table, and a new handle
    /// owning it.
    fn lower_resource(
        &mut self,
        t: u32,
        name: &str,
        imported: bool,
        own: bool,
        value: &Value,
    ) -> Result<u32, String> {
        match (imported, own) {
            (true, _) => crate::abi::imported_handle(name, value),
            (false, true) => {
                let ok = matches!(value, Value::Object(o) if *o.name == *name);
                if !ok {
                    return Err(format!("expected a {name}, not {}", value.repr()));
                }
                let rep = self.tables.put(t, value.clone());
                self.intrinsics.resource_new(t, rep)
            }
            (false, false) => Err(format!(
                "Squire cannot lend its own {name} to another component yet"
            )),
        }
    }
}

/// The core names of a world's functions, as `wit-component` expects
/// them: each import's module and name
/// (`squire:console/console@0.1.0`, `print`), and each export's name
/// (`squire:todo/todos@0.1.0#add`).
#[derive(Debug, Clone, Default)]
pub struct CoreNames {
    pub imports: Vec<(String, String)>,
    pub exports: Vec<String>,
    /// For each resource the world exports, by its index in the
    /// descriptor's types: the core module its intrinsics come from
    /// (`[export]squire:ping/pong@0.1.0`), its WIT name (`counter`), and
    /// the name its destructor is exported as
    /// (`squire:ping/pong@0.1.0#[dtor]counter`).
    pub resources: Vec<ExportedResource>,
    /// The core name of `start` in [`LIFECYCLE`], if the world exports it
    /// (`squire:lifecycle/lifecycle@0.1.0#start`): the file's top-level code,
    /// which the kernel runs as the instance starts.
    pub lifecycle: Option<String>,
    /// For each of the descriptor's streams, where its intrinsics are.
    pub streams: Vec<StreamNames>,
}

/// Where the intrinsics of a kind of stream come from: the core module and
/// the function they are named after (`[stream-new-0]open`), and the
/// places of the stream and the future among those the function passes.
#[derive(Debug, Clone)]
pub struct StreamNames {
    pub module: String,
    pub func: String,
    pub stream: usize,
    pub future: usize,
}

/// The interface every compiled file's component exports, whose `start`
/// runs its top-level code (`wit/lifecycle.wit`), without its version.
pub const LIFECYCLE: &str = "squire:lifecycle/lifecycle";

/// The core names of a resource the world exports (see [`CoreNames`]).
#[derive(Debug, Clone)]
pub struct ExportedResource {
    pub index: u32,
    pub module: String,
    pub name: String,
    pub dtor: String,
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
    check_world_in(desc, checker, false).map_err(Found::text)
}

/// Every error in `desc`'s file, for `squire check`: a syntax error alone,
/// or every type error, in line order. An error about the world's exports
/// is on line 1, where the file names the world.
/// Then, once it has no other errors, every repeat of
/// [`crate::dupes::LIMIT`] code lines or more.
pub fn diagnostics(desc: &Descriptor) -> Vec<Diagnostic> {
    match checked_file(desc) {
        Ok(checked) => checked.diagnostics(),
        Err(errors) => errors,
    }
}

/// `desc`'s own code, as parsed (its file after the lines naming what it
/// is, with a package file's contracts written out) and checked; or its
/// errors (and `todo()`s), as [`diagnostics`] gives them.
///
/// A file with fakes is checked twice: as it builds, and if that has no
/// errors, as its tests run.
pub fn checked_file(desc: &Descriptor) -> Result<crate::diag::Checked, Vec<Diagnostic>> {
    // The `todo()`s, placed in the file as the person sees it.
    let read = desc
        .source
        .read(&desc.world_names())
        .map_err(Wrong::diagnostics)?;
    let shifts = read.shifts;
    let mut checker = Checker::default();
    let checked = check_world_in(desc, &mut checker, true);
    let todos = || -> Vec<Diagnostic> {
        crate::diag::with_todos(Vec::new(), &checker)
            .into_iter()
            .map(|mut d| {
                d.col = crate::export::unshift(&shifts, d.line, d.col);
                d
            })
            .collect()
    };
    let mut found = match checked {
        Ok(mut checked) => {
            let program = checked.blocks.pop().expect("the file's own code");
            let program = desc.source.own_code(program);
            let mut todos = todos();
            // Without its fakes and the tests that use them, the code is
            // what a build takes. With them, it has to check too.
            if read.has_fakes && read.fakes.is_empty() {
                let tests = Descriptor {
                    source: desc.source.for_tests(),
                    ..desc.clone()
                };
                todos = checked_file(&tests)?.todos;
            }
            return Ok(crate::diag::Checked {
                source: read.text,
                program,
                todos,
            });
        }
        Err(Found::All(diagnostics)) => diagnostics,
        Err(Found::Message(message)) => {
            let message = message.strip_prefix("type error: ").unwrap_or(&message);
            vec![Diagnostic::new(
                DiagKind::Type,
                crate::lexer::Pos::line(1),
                message.to_string(),
            )]
        }
    };
    found.extend(todos());
    found.sort_by_key(|d| (d.line, d.col));
    Err(found)
}

/// What checking a world's file found.
enum Found {
    /// An error, as a message.
    Message(String),
    /// When checking for every error: the file's own errors.
    All(Vec<Diagnostic>),
}

impl Found {
    /// The error, as a message.
    fn text(self) -> String {
        match self {
            Found::Message(message) => message,
            Found::All(diagnostics) => diagnostics[0].message.clone(),
        }
    }
}

fn check_world_in(desc: &Descriptor, checker: &mut Checker, all: bool) -> Result<Checked, Found> {
    let blocks = check_file_in(desc, checker, all)?;
    for (_, name) in desc.exported_resources() {
        let ok = checker.type_info(name).is_some_and(|info| info.class);
        if !ok {
            return Err(Found::Message(format!(
                "the world exports the resource {name}, so the file needs a class or resource {name}"
            )));
        }
    }
    for func in &desc.exports {
        let name = desc.export_name(func);
        let is_static = desc.export_is_static(func);
        let requires = checker.globals().get(&*name).and_then(|g| g.requires.first());
        if let Some(interface) = requires {
            return Err(Found::Message(format!(
                "type error: the world exports {name}, which any component can call, so it cannot have requires: ask inside it, with if available {interface} {{ ... }}"
            )));
        }
        let Some(misfit) = misfit(desc, checker, func, &name, is_static) else {
            continue;
        };
        return Err(Found::Message(match misfit {
            Misfit::Type { want, found } => {
                let what = match func.kind {
                    FuncKind::Method(_) => format!("a method fn {name}(self, ...)"),
                    _ if is_static => format!("a static function fn {name}(...)"),
                    _ => format!("a function {name}"),
                };
                format!("the world exports {name}, so the file needs {what} : {want}{found}")
            }
            Misfit::Named { wanted, found } => format!(
                "the world exports {name} with {wanted} where the file has {found}: calls go by the world's names, so use them here too"
            ),
            Misfit::Default { param, value } => format!(
                "the world exports {name}, and its callers go by the world: {param} has no default {value} there, so leave it out"
            ),
            Misfit::Lends(n) => format!("the world gives {name} its parameter {n} for good: mark it own"),
            Misfit::Owns(n) => format!("the world lends {name} its parameter {n}: it cannot be own"),
            Misfit::Suspends => format!(
                "type error: {name} suspends, but the world exports it as a func, not an async func: only an async func can wait"
            ),
        }));
    }
    Ok(Checked { blocks })
}

/// How a function is not what the world says it is.
enum Misfit {
    /// Its type, or it is no function, or a method and not a static one:
    /// the type it has to have, and `, not ...` with what it is.
    Type { want: Scheme, found: String },
    /// It borrows this parameter (from 1), which is given for good.
    Lends(usize),
    /// It takes this parameter, which is lent, for good.
    Owns(usize),
    /// It calls a parameter `found` that calls name as `wanted`.
    Named { wanted: String, found: String },
    /// It has this default, and the world does not.
    Default { param: String, value: String },
    /// It can suspend, and the world's is no async func.
    Suspends,
}

/// How the file's global `name` is not the world's function `func`, if it
/// is not.
fn misfit(desc: &Descriptor, checker: &Checker, func: &Func, name: &str, is_static: bool) -> Option<Misfit> {
    let want = Scheme::mono(desc.fn_type(func));
    let defined = checker.globals().get(name);
    let fits = defined.filter(|g| {
        g.kind == Kind::Fn
            && checker.zonk(&g.scheme.ty).erased() == want.ty.erased()
            && g.scheme.params.is_empty()
            && g.static_fn == is_static
    });
    let Some(global) = fits else {
        let found = defined.map_or(String::new(), |g| format!(", not {}", g.scheme));
        return Some(Misfit::Type { want, found });
    };
    // What the world moves in, the function takes (`own`); what it lends, it
    // borrows. What gives a Stream may keep plain values to write it from:
    // the world passes copies.
    let gives_stream = matches!(want.ty.erased(), Ty::Fn(_, ret, _) if matches!(&*ret, Ty::Named(n, _) if &**n == crate::check::STREAM));
    for (i, param) in func.params.iter().enumerate() {
        let is_borrow = matches!(param, AbiType::Borrow(_));
        let moves = !is_borrow && checker.affine(&desc.squire_type(param));
        match (moves, global.owns.get(i).copied().unwrap_or(false)) {
            (true, false) => return Some(Misfit::Lends(i + 1)),
            (false, true) if is_borrow || !gives_stream => return Some(Misfit::Owns(i + 1)),
            _ => {}
        }
    }
    // Its callers go by the contract, so its names and defaults are those
    // (the contracts the file defines are made from it).
    let own = func.interface.as_deref().map(type_name);
    if !own.is_some_and(|own| desc.contracts.contains(&own)) {
        let names = func.names.iter().enumerate().filter(|(_, n)| *n != "self");
        for (slot, (at, wanted)) in global.slots.iter().flat_map(|s| s.iter()).zip(names) {
            if func.is_named(at) && !same_param(wanted, &slot.name) {
                let (wanted, found) = (wanted.clone(), slot.name.to_string());
                return Some(Misfit::Named { wanted, found });
            }
            if let Some(value) = slot.default.as_ref().map(|d| Constant(d).to_string())
                && func.notes.default_of(wanted) != Some(&value)
            {
                let param = wanted.clone();
                return Some(Misfit::Default { param, value });
            }
        }
    }
    (!func.is_async && global.scheme.suspends()).then_some(Misfit::Suspends)
}

/// What is wrong with a contract's code: in which function (`Page.shown`),
/// how many lines into it, and why.
pub struct WrongCode {
    pub function: String,
    pub line: u32,
    pub message: String,
}

/// Check the code of the types with the indexes `types` ([`Descriptor::code`])
/// on its own: with the prelude and the types those are made of. It comes from
/// whoever made the WIT, so it can call nothing of the world of the file that
/// uses it, and all it holds is functions of its type.
pub fn check_carried(desc: &Descriptor, types: &[u32]) -> Result<(), WrongCode> {
    let there = desc.reaches(types);
    let mut alone = desc.clone();
    for ty in &mut alone.types {
        // Another component's or the file's own: only a handle.
        if let TypeDef::Resource { imported, .. } = ty {
            *imported = true;
        }
    }
    let mut text = String::new();
    alone.define_types(&mut text, &|i| there.contains(&(i as u32)));
    // Only these may name a resource's handle, and not the code.
    let made = 1..text.lines().count() as u32 + 1;
    for (ty, code) in alone.code.iter().filter(|(ty, _)| there.contains(ty)) {
        let ty = desc.types[*ty as usize].name();
        let wrong = |message: String| WrongCode {
            function: ty.to_string(),
            line: 0,
            message,
        };
        let block = parse(code).map_err(|e| wrong(format!("syntax error: {e}")))?;
        for stmt in &block.stmts {
            let is_its = matches!(&stmt.kind, StmtKind::Fn(def)
                if def.name.as_deref().is_some_and(|n| n.split_once('.').is_some_and(|(of, _)| of == ty)));
            if !is_its {
                return Err(wrong(format!("only functions of {ty} go with it")));
            }
        }
        let tokens = crate::export::code_tokens(code).unwrap_or_default();
        if tokens
            .iter()
            .any(|t| matches!(&t.tok, crate::lexer::Tok::Ident(name) if &**name == "print"))
        {
            return Err(wrong("it cannot print: not every component has a console".into()));
        }
        _ = writeln!(text, "{code}");
    }
    // The function that the error on this line of the text is in.
    let wrong = |line: u32, message: String| {
        let lines: Vec<&str> = text.lines().collect();
        let at = (line as usize).min(lines.len());
        let start = (0..at).rev().find(|&i| lines[i].starts_with("fn ")).unwrap_or(0);
        let name = lines
            .get(start)
            .and_then(|l| l.strip_prefix("fn "))
            .unwrap_or_default();
        WrongCode {
            function: name.split(['(', '<']).next().unwrap_or_default().to_string(),
            line: (at.max(start + 1) - start - 1) as u32,
            message,
        }
    };
    let block = parse(&text).map_err(|e| wrong(1, format!("syntax error: {e}")))?;
    let mut checker = Checker::default();
    checker
        .check_program(&crate::parser::prelude())
        .and_then(|_| {
            checker.host_lines = made;
            checker.check_program(&block)
        })
        .map_err(|e| wrong(e.line, e.message.clone()))?;
    Ok(())
}

/// The names in the functions of contracts' types, `code`.
pub fn names_in<'a>(code: impl IntoIterator<Item = &'a str>) -> HashSet<Rc<str>> {
    let mut names = HashSet::new();
    for code in code {
        for token in crate::export::code_tokens(code).unwrap_or_default() {
            if let crate::lexer::Tok::Ident(name) = token.tok {
                names.insert(name);
            }
        }
    }
    names
}

/// The functions `block` defines, with their places.
fn functions(block: &Block) -> impl Iterator<Item = (Pos, &Rc<str>)> {
    block.stmts.iter().filter_map(|stmt| match &stmt.kind {
        StmtKind::Fn(def) => def.name.as_ref().map(|name| (stmt.pos, name)),
        _ => None,
    })
}

/// The functions of the prelude that `file` defines again, and that code
/// with the names `called` in it would then get.
pub fn redefined<'a>(called: &HashSet<Rc<str>>, file: &'a Block) -> Vec<(Pos, &'a Rc<str>)> {
    let prelude = crate::parser::prelude();
    let prelude: HashSet<&Rc<str>> = functions(&prelude).map(|(_, name)| name).collect();
    functions(file)
        .filter(|(_, name)| {
            let last = name.rsplit('.').next().unwrap_or(name);
            called.contains(last) && (prelude.contains(name) || crate::builtins::find(name).is_some())
        })
        .collect()
}

/// The functions of `file` that a type of a contract it uses has already
/// ([`Descriptor::code`]), or that its code calls and would get instead of
/// the prelude's, as errors.
fn defined_again(desc: &Descriptor, file: &Block) -> Result<Vec<(Pos, String)>, String> {
    let used: Vec<(&str, &String)> = desc
        .code
        .iter()
        .map(|(ty, code)| (desc.types[*ty as usize].name(), code))
        .filter(|(ty, _)| !desc.defined.iter().any(|d| d == ty))
        .collect();
    if used.is_empty() {
        return Ok(Vec::new());
    }
    let mut theirs = HashSet::new();
    for (ty, code) in &used {
        let block = parse(code).map_err(|e| format!("syntax error in the functions of {ty}: {e}\n{code}"))?;
        theirs.extend(functions(&block).map(|(_, name)| name.clone()));
    }
    let twice = functions(file).filter(|(_, name)| theirs.contains(*name));
    let twice = twice.map(|(pos, name)| {
        let message = format!("{name} comes with the contract of its type: name this one otherwise");
        (pos, message)
    });
    let called = names_in(used.iter().map(|(_, code)| code.as_str()));
    let changed = redefined(&called, file).into_iter().map(|(pos, name)| {
        let message = format!(
            "the code of a contract the file uses calls the prelude's {name}: name this one otherwise"
        );
        (pos, message)
    });
    Ok(twice.chain(changed).collect())
}

/// Why `fakes` do not stand in for interfaces of `desc`'s world, before
/// their code is checked: every reason, with its place.
fn wrong_fakes(desc: &Descriptor, fakes: &[Faked]) -> Vec<(Pos, String)> {
    let mut wrong = Vec::new();
    for fake in fakes {
        let name = &fake.name;
        let of_it = |f: &&Func| f.interface.as_deref().is_some_and(|i| type_name(i) == **name);
        if !desc.imports.iter().any(|f| of_it(&f)) {
            wrong.push((
                fake.pos,
                format!("a fake stands in for an interface the file uses, and it uses no {name}"),
            ));
            continue;
        }
        let says = fake.fns.iter().find(|(f, _)| {
            let optional = desc.optional.iter().find(|(i, _)| type_name(i) == **name);
            optional.and_then(|(i, _)| desc.fake_says(i)).as_deref() == Some(&**f)
        });
        if let Some((_, pos)) = says
            && !fake.says_available
        {
            wrong.push((
                *pos,
                "the fake's available says whether the interface is there: fn available() -> Bool { ... }"
                    .into(),
            ));
        }
        for ty in &fake.types {
            let of_world = desc.types.iter().find(|t| t.name() == &*ty.name);
            let resource = matches!(of_world, Some(TypeDef::Resource { .. }));
            let why = match (resource, ty.is_resource) {
                (true, true) => continue,
                (true, false) => {
                    format!(
                        "{0} is a resource of the interface: write resource {0} {{ ... }}",
                        ty.name
                    )
                }
                (false, _) => {
                    format!(
                        "the interface defines {}, and its fake uses that: leave it out here",
                        ty.name
                    )
                }
            };
            wrong.push((ty.pos, why));
        }
        for func in &desc.imports {
            let Some(resource) = func.kind.resource() else {
                continue;
            };
            let resource = desc.types[resource as usize].name();
            let called = desc.import_name(func);
            if let Some((_, pos)) = fake.fns.iter().find(|(f, _)| **f == *called)
                && !faked_type(fakes, resource)
            {
                wrong.push((
                    *pos,
                    format!("the fake has {called}, so it also needs the resource {resource} it hands out: resource {resource} {{ ... }}, with the fields it wants"),
                ));
            }
        }
    }
    wrong
}

/// How the functions of `fakes`, checked, are not those of the interfaces
/// they stand in for: every one that is not, with its place.
fn fake_misfits(desc: &Descriptor, checker: &Checker, fakes: &[Faked]) -> Vec<(Pos, String)> {
    let mut wrong = Vec::new();
    for (name, pos) in fakes.iter().flat_map(|f| &f.fns) {
        let Some(func) = desc.imports.iter().find(|f| *desc.import_name(f) == **name) else {
            // One of the fake's own, for the tests to call.
            continue;
        };
        let is_static = !matches!(func.kind, FuncKind::Method(_) | FuncKind::Drop(_));
        let Some(misfit) = misfit(desc, checker, func, name, is_static) else {
            continue;
        };
        wrong.push((
            *pos,
            match misfit {
                Misfit::Type { want, found } => format!("the interface has {name} : {want}{found}"),
                Misfit::Lends(n) => {
                    format!("the interface gives {name} its parameter {n} for good: mark it own")
                }
                Misfit::Owns(n) => format!("the interface lends {name} its parameter {n}: it cannot be own"),
                Misfit::Named { .. } | Misfit::Default { .. } => {
                    unreachable!("named_as_faked made them alike")
                }
                Misfit::Suspends => cannot_wait(name),
            },
        ));
    }
    wrong
}

/// Give `def`, which stands in for the world's function `func`, what calls
/// of that go by: its defaults, and which parameters it treats alike. Fail
/// if it has others of its own, or other names.
fn named_as_faked(def: &mut FnDef, func: &Func) -> Result<(), String> {
    let name = def.name.as_deref().unwrap_or_default();
    if def.params.len() != func.names.len() {
        // Its type is not the world's either, which is what to say.
        return Ok(());
    }
    let own = def.params.iter().find(|p| p.default.is_some()).map(|p| &p.name);
    if let Some(own) = own.or(def.symmetric.first()) {
        return Err(format!(
            "{name} takes its arguments as the interface says: leave out what it says of {own}"
        ));
    }
    for (at, (param, wanted)) in def.params.iter().zip(&func.names).enumerate() {
        if func.is_named(at) && !same_param(wanted, &param.name) {
            return Err(format!(
                "the interface has {name} with {wanted} where its fake has {}: calls go by the interface's names, so use them here too",
                param.name
            ));
        }
    }
    for (param, wanted) in def.params.iter_mut().zip(&func.names) {
        if let Some(value) = func.notes.default_of(wanted) {
            let mut block = parse(value).expect("notes hold constants");
            if let Some(StmtKind::Expr(value)) = block.stmts.pop().map(|s| s.kind) {
                param.default = Some(value);
            }
        }
        if func.notes.symmetric.contains(wanted) {
            def.symmetric.push(param.name.clone());
        }
    }
    Ok(())
}

/// Have the functions of `fakes` in `file` take their arguments as those
/// they stand in for ([`named_as_faked`]), and those for async ones let other
/// tasks run first, as a call to another component does. The others
/// cannot wait: also every place where one does, which would otherwise show
/// as an error of the code that calls it.
fn fit_fakes(desc: &Descriptor, file: &mut Block, fakes: &[Faked]) -> Vec<(Pos, String)> {
    let mut wrong = Vec::new();
    for stmt in &mut file.stmts {
        let StmtKind::Fn(def) = &mut stmt.kind else {
            continue;
        };
        let name = def.name.clone().expect("a statement's function has a name");
        let faked = fakes.iter().any(|f| f.fns.iter().any(|(n, _)| *n == name));
        let Some(func) = desc.imports.iter().find(|f| *desc.import_name(f) == *name) else {
            continue;
        };
        if faked {
            let def = Rc::get_mut(def).expect("just parsed");
            if let Err(why) = named_as_faked(def, func) {
                wrong.push((stmt.pos, why));
            }
        }
        if faked && func.is_async {
            let wait = parse("await yield_now()").expect("it parses").stmts;
            let def = Rc::get_mut(def).expect("just parsed");
            def.body.stmts.splice(0..0, wait);
        } else if faked {
            let mut waits = false;
            crate::ast::walk(&def.body, false, &mut |node| {
                waits |= matches!(node, Node::Expr(Expr::Await(_)));
            });
            if waits {
                wrong.push((stmt.pos, cannot_wait(&name)));
            }
        }
    }
    wrong
}

/// Why the fake's function `name` cannot suspend.
fn cannot_wait(name: &str) -> String {
    format!(
        "{name} suspends, but the interface has it as a func, not an async func: only an async func can wait"
    )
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
    check_file_in(desc, checker, false).map_err(Found::text)
}

/// [`check_file`], and with `all`, every error in the file itself.
fn check_file_in(desc: &Descriptor, checker: &mut Checker, all: bool) -> Result<Vec<Block>, Found> {
    let Read {
        header,
        block: mut file,
        shifts,
        mut private,
        fakes,
        ..
    } = desc.source.read(&desc.world_names()).map_err(|wrong| match all {
        true => Found::All(wrong.diagnostics()),
        false => Found::Message(wrong.message()),
    })?;
    // An error's place in the file, as the person sees it.
    let placed = |mut d: Diagnostic| {
        d.col = crate::export::unshift(&shifts, d.line, d.col);
        d
    };
    if header == Header::Program {
        return Err(Found::Message("a Squire module starts with the world it implements, like `world squire:console/app`, or with use lines naming the interfaces it uses, like `use squire:todo/Todos`".into()));
    }
    // Errors with places of their own, every one or the first.
    let errors = |mut wrong: Vec<(Pos, String)>| {
        wrong.sort_by_key(|(pos, _)| *pos);
        let found = wrong
            .into_iter()
            .map(|(pos, message)| placed(Diagnostic::new(DiagKind::Type, pos, message)));
        let found: Vec<Diagnostic> = found.collect();
        match all {
            _ if found.is_empty() => Ok(()),
            true => Err(Found::All(found)),
            false => Err(Found::Message(found[0].text())),
        }
    };
    errors(wrong_fakes(desc, &fakes))?;
    errors(defined_again(desc, &file).map_err(Found::Message)?)?;
    let code: Vec<u32> = desc
        .code
        .iter()
        .map(|(ty, _)| *ty)
        .filter(|ty| !desc.defined.iter().any(|d| d == desc.types[*ty as usize].name()))
        .collect();
    if !code.is_empty() {
        check_carried(desc, &code).map_err(|wrong| {
            Found::Message(format!(
                "the WIT has code for {}, which is wrong: {}",
                wrong.function, wrong.message
            ))
        })?;
    }
    let mut preamble = desc.preamble(&fakes).map_err(Found::Message)?;
    let mut blocks = Vec::new();
    let generated = |text: &str, what: &'static str| match parse(text) {
        Ok(block) => Ok((block, text.to_string(), what)),
        Err(e) => Err(Found::Message(format!("syntax error in {what}: {e}\n{text}"))),
    };
    if !fakes.is_empty() || !desc.streams.is_empty() {
        // The imports' code uses types the fakes define, and the fakes'
        // types those of the imports, so they are checked together. And a
        // stream can end with an error of a type the file defines.
        let (imports, _) = crate::parser::parse_file(&preamble, IMPORTS_LINE, false).map_err(|e| {
            Found::Message(format!(
                "syntax error in the code for the world's imports: {e}\n{preamble}"
            ))
        })?;
        file.stmts.splice(0..0, imports.stmts);
        errors(fit_fakes(desc, &mut file, &fakes))?;
        preamble.clear();
    }
    let parts = [
        (crate::parser::prelude(), PRELUDE.to_string(), "the prelude"),
        generated(&preamble, "the code for the world's imports")?,
        (file, String::new(), ""),
    ];
    for (block, text, what) in parts {
        if what.is_empty() {
            checker.private = std::mem::take(&mut private);
            checker.optional = desc.optional_functions();
            checker.faked = fakes
                .iter()
                .flat_map(|f| &f.fns)
                .map(|(name, _)| name.clone())
                .collect();
        }
        checker.host_lines = match what {
            "" => IMPORTS_LINE..u32::MAX,
            _ => 0..u32::MAX,
        };
        checker.host_async = desc.host_waits();
        // The file's top-level code runs as the instance starts.
        checker.top_never = what.is_empty().then(|| {
            "a module's top-level code runs as its instance starts, so it cannot suspend (not yet): move this into a function an export calls".to_string()
        });
        // Its `?` on an Err fails the start.
        checker.top_fails = what.is_empty();
        let checked = match what {
            "" if all => checker.check_program_all(&block).map_err(|errors| {
                Found::All(errors.iter().map(|e| placed(Diagnostic::type_error(e))).collect())
            }),
            "" => checker
                .check_program(&block)
                .map_err(|e| Found::Message(format!("type error: {e}"))),
            what => checker
                .check_program(&block)
                .map_err(|e| Found::Message(format!("type error in {what}: {e}\n{text}"))),
        };
        checker.host_lines = 0..0;
        checker.top_never = None;
        checker.top_fails = false;
        checked?;
        blocks.push(block);
    }
    errors(fake_misfits(desc, checker, &fakes))?;
    Ok(blocks)
}

impl Module {
    /// Parse and check `desc`'s file, and check that it defines every
    /// export with the type the world gives it. Nothing runs yet.
    pub fn check(desc: &Descriptor) -> Result<Module, String> {
        let mut checker = Checker::default();
        let checked = check_world(desc, &mut checker).map_err(|e| desc.source.locate(e))?;
        let programs = checked.blocks;
        let exports = desc
            .exports
            .iter()
            .map(|f| (Rc::from(desc.export_name(f).as_str()), lent_imported(desc, f)))
            .collect();
        let mut interp = Interp::default();
        interp.max_steps = u64::MAX;
        Ok(Module {
            interp,
            programs,
            exports,
            tables: Tables::default(),
        })
    }

    /// Run the file's top-level code (and the prelude's), with `host` to
    /// call imports and `print` for what it prints.
    pub fn start(&mut self, host: Rc<dyn Host>, print: Rc<PrintFn>) -> Result<(), String> {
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
        let mut values = self.call_all(vec![(index, args)])?;
        Ok(values.pop().expect("one call"))
    }

    /// [`call`](Self::call), for calls that overlap ([`Interp::calls`]):
    /// their results, or the first error, which ends them all.
    pub fn call_all(&mut self, calls: Vec<(usize, Vec<Value>)>) -> Result<Vec<Value>, String> {
        let mut names = Vec::new();
        // Imported resources lent to each call: their handles drop after.
        let mut temps: Vec<Vec<Value>> = Vec::new();
        let mut fns = Vec::new();
        for (index, args) in calls {
            let (name, lent) = self.exports.get(index).ok_or("no such export")?.clone();
            let f = self
                .interp
                .globals
                .borrow()
                .get(&name)
                .cloned()
                .ok_or_else(|| format!("{name} has no value"))?;
            temps.push(
                args.iter()
                    .zip(&lent)
                    .filter(|(_, lent)| **lent)
                    .map(|(arg, _)| arg.clone())
                    .collect(),
            );
            names.push(name);
            fns.push((f, args));
        }
        self.interp.start();
        let mut values = vec![Value::Nil; fns.len()];
        self.interp.calls(fns, |i, result| {
            let name = &names[i];
            let temps = std::mem::take(&mut temps[i]);
            match result.and_then(|value| self.interp.drop_all(temps).map(|()| value)) {
                Ok(value) => values[i] = value,
                Err(Flow::Error(e)) => return Err(format!("{name}: {}", e.report(true))),
                Err(_) => return Err(format!("{name}: break or continue outside a loop")),
            }
            // Globals the calls gave new values drop what they held.
            self.interp.finish().map_err(|e| format!("{name}: {e}"))
        })?;
        Ok(values)
    }

    /// The destructor of the exported resource type `t` (named `name`):
    /// the last handle to the one `rep` represents is gone, so it drops,
    /// unless the file took it back already.
    pub fn dtor(&mut self, t: u32, name: &str, rep: u32) -> Result<(), String> {
        let Some(value) = self.tables.take(t, rep) else {
            return Ok(());
        };
        self.interp.start();
        match self.interp.drop_value(value) {
            Ok(()) => {}
            Err(Flow::Error(e)) => return Err(format!("{name}.drop: {}", e.report(true))),
            Err(_) => return Err(format!("{name}.drop: break or continue outside a loop")),
        }
        self.interp.finish().map_err(|e| format!("{name}.drop: {e}"))
    }
}

/// Which parameters of `func` are imported resources lent to it.
pub fn lent_imported(desc: &Descriptor, func: &Func) -> Vec<bool> {
    func.params
        .iter()
        .map(|t| match t {
            AbiType::Borrow(i) => matches!(desc.types[*i as usize], TypeDef::Resource { imported: true, .. }),
            _ => false,
        })
        .collect()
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
                names: vec!["text".into()],
                notes: Notes::default(),
                result: None,
                kind: FuncKind::Free,
                is_async: false,
            }],
            exports: vec![
                Func {
                    interface: Some("todos".into()),
                    name: "add".into(),
                    params: vec![AbiType::String],
                    names: vec!["text".into()],
                    notes: Notes::default(),
                    result: Some(item.clone()),
                    kind: FuncKind::Free,
                    is_async: false,
                },
                Func {
                    interface: Some("todos".into()),
                    name: "all".into(),
                    params: vec![],
                    names: vec![],
                    notes: Notes::default(),
                    result: Some(AbiType::List(Box::new(item))),
                    kind: FuncKind::Free,
                    is_async: false,
                },
            ],
            ..Descriptor::default()
        }
    }

    const TODO: &str = "// A test.
world test:todo/list

var items: List<Item> = []
Console.print(\"starting\")

fn add(text: Str) -> Item {
    let item = Item { id: u32(items.len() + 1), text: text, done: false }
    items.push(item)
    print(\"added {item.id}\")
    item
}

fn all() -> List<Item> { list(items) }
";

    /// A WIT case holding a record named after the variant and the case is
    /// a case with named fields; the record is a type too only if something
    /// else uses it.
    #[test]
    fn a_case_s_own_record_is_its_fields() {
        let mut desc = todo_world(TODO);
        desc.types = vec![
            TypeDef::Record {
                name: "ShapeRect".into(),
                fields: vec![("wide".into(), AbiType::U32), ("tall".into(), AbiType::U8)],
            },
            TypeDef::Enum {
                name: "Shape".into(),
                cases: vec![("Dot".into(), None), ("Rect".into(), Some(AbiType::Named(0)))],
                with_fields: Vec::new(),
            },
        ];
        crate::abi::note_case_fields(&mut desc.types);
        desc.exports[0].result = Some(AbiType::Named(1));
        desc.exports[1].result = None;
        let shape = "enum Shape { Dot, Rect { wide: U32, tall: U8 } }\n";
        let code = desc.preamble(&[]).unwrap();
        assert!(code.starts_with(shape), "{code}");
        desc.exports[1].result = Some(AbiType::List(Box::new(AbiType::Named(0))));
        let code = desc.preamble(&[]).unwrap();
        let both = format!("record ShapeRect {{ wide: U32, tall: U8 }}\n{shape}");
        assert!(code.starts_with(&both), "{code}");
    }

    #[test]
    fn a_module_runs_its_exports_and_calls_its_imports() {
        let desc = todo_world(TODO);
        let mut module = Module::check(&desc).unwrap();
        let printed = Rc::new(RefCell::new(Vec::<String>::new()));
        let host: Rc<dyn Host> = {
            let printed = printed.clone();
            Rc::new(move |import: u32, args: Vec<Value>| {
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
        let source = TODO.replace("fn all() -> List<Item> { list(items) }", "fn all() -> Int { 1 }");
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
            "fn all() -> List<Item> { list(items) }",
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
            "fn all() -> List<Item> { list(items) }",
            "resource File { name: Str }
fn File.drop(self) { print(\"closing {self.name}\") }
File { name: \"made\" }
var kept = File { name: \"first\" }
kept = File { name: \"second\" }
fn swap() { kept = File { name: \"third\" } }
fn all() -> List<Item> { swap(); list(items) }",
        );
        let mut module = Module::check(&todo_world(&source)).unwrap();
        let printed = Rc::new(RefCell::new(Vec::<String>::new()));
        let host: Rc<dyn Host> = Rc::new(|_: u32, _: Vec<Value>| Ok(Value::Nil));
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
            "fn all() -> List<Item> { list(items) }",
            "let c = console\nfn all() -> List<Item> { list(items) }",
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
    fn a_use_line_s_list_can_go_on_over_more_lines() {
        let names = |source: &str| {
            let file = file_header(source, 0).unwrap();
            let uses = file.header.uses().iter();
            let interfaces = uses.map(|u| {
                let names: Vec<&str> = u.interfaces.iter().map(|(name, _)| &**name).collect();
                format!("{} {:?} {}", names.join(" "), u.version, u.line)
            });
            let items = file.modules.iter().map(|m| {
                let names: Vec<&str> = m.items.iter().map(|(name, _)| &**name).collect();
                format!("{} {}", names.join(" "), m.line)
            });
            (interfaces.chain(items).collect::<Vec<_>>(), file.code)
        };
        // Its other lines are blanked too, so that code keeps its line.
        assert_eq!(
            names(
                "use a:b/{ // two\n    Timer, // {one}\n\n    // and\n    WallClock,\n}@0.1\npub use @/x/{\n    f,\n    g as h, T }\nuse @/y/{A, b,}\nlet x = 1\n"
            ),
            (
                vec![
                    "timer wall-clock Some(\"0.1\") 1".to_string(),
                    "f g T 7".to_string(),
                    "A b 10".to_string()
                ],
                "\n\n\n\n\n\n\n\n\n\nlet x = 1\n".to_string()
            )
        );
        for (source, want) in [
            ("use @/x/{\n    f,\n    g\nfn h() { }\n", "no } after the items"),
            ("use a:b/{\n    C,\nlet x = 1\n", "no } after the interfaces"),
            ("use @/x/{\n    f", "no } after the items"),
            ("use @/x/{\n    f\n    g\n}\n", "`f g` is not an item's name"),
            ("use @/x/{\n    f,,\n}\n", "`` is not an item's name"),
            ("use @/x/{\n}\n", "`` is not an item's name"),
        ] {
            let got = file_header(source, 4).err().unwrap();
            assert!(
                got.starts_with("syntax error: line 5: ") && got.contains(want),
                "{source}: {got}"
            );
        }
        // An ID is no list.
        assert_eq!(names("use a:b/C for \"x{\"\n}\n").1, "\n}\n");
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
            "use a:b/C for\n",
            "use a:b/C for x\n",
            "use a:b/C for \"\"\n",
            "use a:b/C for \"x\n",
            "use a:b/C for \"x\" y\n",
            "use a:b/C for \"x\\\"\n",
            "use a:b/C for \"x\" as D\n",
            "use a:b/{C, D} for \"x\"\n",
        ] {
            let err = header(bad).unwrap_err();
            assert!(err.starts_with("syntax error: line 1:"), "{bad:?}: {err}");
        }
        // What an interface is for.
        for (line, alias) in [
            ("use a:b/C for \"virtio:rng\"\n", None),
            ("use a:b/C@0.1 as  D  for \"virtio:rng\"\n", Some("D")),
        ] {
            let Header::Uses(uses) = header(line).unwrap().0 else {
                panic!("{line:?}")
            };
            assert_eq!(uses[0].external_id.as_deref(), Some("virtio:rng"), "{line:?}");
            assert_eq!(uses[0].interfaces[0].1.as_deref(), alias, "{line:?}");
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
