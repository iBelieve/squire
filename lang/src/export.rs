//! A package file's contracts and what it serves, defined in Squire. The file
//! starts with a `package` line and holds blocks of three kinds:
//!
//! ```text
//! package squire:todo@0.1.0
//!
//! /// A contract only: signatures, for others to implement.
//! interface Archive {
//!     fn keep(item: Item)
//!
//!     /// A box of items: a WIT resource, with no fields here.
//!     resource Box
//!     fn Box.add(self, item: Item) -> Result<Nil, Str>
//! }
//!
//! /// A contract the file defines and serves: its types and its code.
//! provide Todos {
//!     /// One thing to do.
//!     record Item { id: U32, text: Str, done: Bool }
//!
//!     /// Add `text` to the list.
//!     fn add(text: Str) -> Result<Item, Str> { ... }
//!
//!     /// A list of its own: a WIT resource.
//!     class List { var items: List<Item> }
//!     fn List.new() -> List { ... }
//!     fn List.add(self, text: Str) -> Item { ... }
//! }
//!
//! /// A contract defined elsewhere, served here: only code, and what the
//! /// resources it hands out are made of.
//! provide squire:hw/Rng {
//!     fn read(n: U32) -> Bytes { ... }
//!
//!     class Stream { var left: U32 }
//!     fn Stream.next(self) -> Option<U8> { ... }
//! }
//! ```
//!
//! A file with a `fn run(args: List<Str>) -> Result<Nil, Str>` outside the
//! blocks exports that too, as an app does: init runs it with the words that
//! its graph has for the instance, to configure the service.
//!
//! The build generates the WIT package of the `interface` and `provide
//! Name` blocks ([`wit`]), so components in any language can import it,
//! and the component exports the `provide` blocks. A type a contract
//! uses lives in its block; one outside every block is the file's own.
//! In a package, a block can take a record or an enum from a module or a
//! library instead. It is the interface's then, like one that the block
//! defines, `Syntax.Problem` outside it:
//!
//! ```text
//! provide Syntax {
//!     use @/package/{Problem, Sources}
//!
//!     fn check(sources: Sources) -> List<Problem> { ... }
//! }
//! ```
//!
//! A contract can also pass a resource of an interface that the file uses:
//! after `use squire:shared/Memory`, that is `pixels: Memory.SharedBuffer`.
//!
//! The parser (`lang/parser/parser.sq`) gives what a block defines as code
//! that the language already knows: a block becomes a type of its
//! name (`record Todos {}`), its types top-level types named after it
//! (`record Todos.Item`), and its functions static functions of that type
//! (`fn Todos.add`), so the file calls and names them as its clients do,
//! `Todos.add(text)`. Inside the block, its types have short names, `Item`. A
//! class or resource in a `provide` block, or a resource in an `interface`,
//! is a WIT resource, its functions (`fn Todos.List.add`) the resource's:
//! `new` its constructor, one with `self` a method, any other a static
//! function; a resource's own `drop` is not the contract's. A signature in an
//! `interface` gets a body that is never run, so the checker reads its
//! types, and a resource there gets no fields: whoever serves it has them.

use crate::ast::{
    Args, At, Block, CaseName, Constant, Expr, FnDef, Holds, Maker, StmtKind, TypeBody, TypeDef, TypeExpr,
};
use crate::module::{Package, Use, field_name, type_name};
use crate::package::{own_name, short_name};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::rc::Rc;

/// What a package file defines and serves, and the doc comments on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Exports {
    /// The blocks, in the file's order.
    pub interfaces: Vec<Interface>,
    /// Each `///` comment's text, by what it documents: a block
    /// (`Todos`), a function (`Todos.add`), a type (`Todos.Item`), a field or
    /// case (`Todos.Item.id`) or a case's field (`Todos.Shape.Rect.width`).
    pub docs: HashMap<String, String>,
}

impl Exports {
    /// The types defined in blocks (the file's, not the world's, though the
    /// world has them), each with its block.
    pub fn types(&self) -> impl Iterator<Item = (&str, &Interface)> {
        let blocks = self.interfaces.iter();
        blocks.flat_map(|block| block.types.iter().map(move |(name, _)| (name.as_str(), block)))
    }
}

/// What a block is.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// `interface Archive { ... }`: a contract, which the file does not
    /// serve.
    Contract,
    /// `provide Todos { ... }`: a contract the file defines and serves.
    Provide,
    /// `provide squire:hw/Rng { ... }`: a contract of another package,
    /// which the file serves. One interface, with no alias.
    Serves(Use),
}

/// A block: its Squire name (`Todos`), what it is, and its functions'
/// names (`add`), in the file's order, with their lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Interface {
    pub name: String,
    pub kind: Kind,
    pub fns: Vec<(String, u32)>,
    /// The functions of its classes and resources (WIT resources), in the
    /// file's order: type, name (`Todos.Counter`, `add`) and line. `new` is the
    /// constructor, a function with `self` a method, any other a static
    /// function, and a resource's `drop` its own, not the contract's.
    pub methods: Vec<(String, String, u32)>,
    /// The types it defines or takes from other files, with their lines.
    pub types: Vec<(String, u32)>,
    /// The functions that a contract says are async: `Todos.add`.
    pub waits: Vec<String>,
    pub line: u32,
}

impl Interface {
    /// Whether the package's WIT has it.
    pub fn generated(&self) -> bool {
        !matches!(self.kind, Kind::Serves(_))
    }

    /// Whether the component exports it.
    pub fn served(&self) -> bool {
        !matches!(self.kind, Kind::Contract)
    }
}

/// How a WIT file [`wit`] made starts.
pub const GENERATED: &str = "// Generated from";

/// WIT's words, which a name must be escaped (`%list`) to use.
const WIT_KEYWORDS: &[&str] = &[
    "use",
    "type",
    "func",
    "u8",
    "u16",
    "u32",
    "u64",
    "s8",
    "s16",
    "s32",
    "s64",
    "f32",
    "f64",
    "char",
    "record",
    "resource",
    "own",
    "borrow",
    "flags",
    "variant",
    "enum",
    "bool",
    "string",
    "option",
    "result",
    "future",
    "stream",
    "list",
    "as",
    "from",
    "static",
    "interface",
    "tuple",
    "import",
    "export",
    "world",
    "package",
    "constructor",
    "include",
    "with",
    "async",
    "error-context",
];

/// A Squire name as a WIT one: `wait_for` and `WallClock` as `wait-for`
/// and `wall-clock`.
pub fn wit_name(name: &str) -> Result<String, String> {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        match c {
            '_' => out.push('-'),
            c if c.is_ascii_uppercase() => {
                if i > 0 && !out.ends_with('-') {
                    out.push('-');
                }
                out.push(c.to_ascii_lowercase());
            }
            c => out.push(c),
        }
    }
    let ok = !out.is_empty()
        && out.split('-').all(|w| {
            w.starts_with(|c: char| c.is_ascii_lowercase())
                && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        });
    if !ok {
        return Err(format!(
            "{name} cannot be a WIT name: each word must start with a letter (WIT writes {name} as {out})"
        ));
    }
    Ok(match WIT_KEYWORDS.contains(&out.as_str()) {
        true => format!("%{out}"),
        false => out,
    })
}

/// The resources of the interfaces that a file's `use` lines name, which its
/// contracts can pass: by name (`Memory.SharedBuffer`), the interface that has
/// each, such as `squire:shared/memory@0.1.0`.
pub type Used = HashMap<String, String>;

/// The WIT name of the type `Todos.Item` of an interface: `item`.
fn type_wit_name(name: &str) -> Result<String, String> {
    wit_name(short_name(name))
}

/// The file's exports, read from its parsed code for [`wit`].
struct Contract<'a> {
    exports: &'a Exports,
    used: &'a Used,
    types: HashMap<&'a str, &'a TypeDef>,
    fns: HashMap<&'a str, &'a FnDef>,
    /// Every type the file defines, exported or not.
    defined: BTreeSet<&'a str>,
    /// What the interface that is being written calls types of others, where that is
    /// not their own name, as it has something of that name itself.
    renamed: HashMap<String, String>,
    /// The types holding resources that a function is lent: what they hold
    /// is borrowed in WIT, where one definition says that for all of them.
    lent: BTreeSet<String>,
    /// Those that a function is given or gives for good, each with one.
    given: HashMap<String, String>,
}

impl<'a> Contract<'a> {
    /// What the interface that is being written calls the type `name`, in WIT.
    fn type_name(&self, name: &str) -> Result<String, String> {
        match self.renamed.get(name) {
            Some(here) => Ok(here.clone()),
            None => type_wit_name(name),
        }
    }

    fn new(exports: &'a Exports, used: &'a Used, program: &'a Block) -> Contract<'a> {
        let mut types = HashMap::new();
        let mut fns = HashMap::new();
        let mut defined = BTreeSet::new();
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Type(def) => {
                    defined.insert(&*def.name);
                    if exports.types().any(|(t, _)| *t == *def.name) {
                        types.insert(&*def.name, &**def);
                    }
                }
                StmtKind::Fn(def) => {
                    if let Some(name) = &def.name {
                        fns.insert(&**name, &**def);
                    }
                }
                _ => {}
            }
        }
        let mut contract = Contract {
            exports,
            used,
            types,
            fns,
            defined,
            renamed: HashMap::new(),
            lent: BTreeSet::new(),
            given: HashMap::new(),
        };
        contract.sort_types();
        contract
    }

    /// Note which types its functions are lent, and which go for good.
    fn sort_types(&mut self) {
        let blocks = self.exports.interfaces.iter().filter(|block| block.generated());
        for block in blocks {
            let fns = block.fns.iter().map(|(f, _)| format!("{}.{f}", block.name));
            let methods = block.methods.iter().map(|(ty, f, _)| format!("{ty}.{f}"));
            for full in fns.chain(methods) {
                let Some(def) = self.fns.get(full.as_str()) else {
                    continue;
                };
                for p in &def.params {
                    let Some(ty) = &p.ty else { continue };
                    let held = self.holding(ty);
                    match p.own {
                        true => self.given.extend(held.map(|name| (name, full.clone()))),
                        false => self.lent.extend(held),
                    }
                }
                let held = def.ret.iter().flat_map(|ty| self.holding(ty)).collect::<Vec<_>>();
                self.given
                    .extend(held.into_iter().map(|name| (name, full.clone())));
            }
        }
    }

    /// The exported types, but for the resources, that `ty` is or holds, and
    /// that hold a resource themselves.
    fn holding(&self, ty: &TypeExpr) -> impl Iterator<Item = String> + use<> {
        let mut held: Vec<String> = self.reaches(ty).into_iter().collect();
        held.retain(|name| {
            let ty = TypeExpr::Named(name.as_str().into(), Vec::new());
            self.resource(&ty).is_none() && self.holds_resource(&ty)
        });
        held.into_iter()
    }

    /// The interface that has the resource `name`, if it is not the file's own
    /// but one of an interface that the file uses.
    fn used(&self, name: &str) -> Option<&'a str> {
        let own = self.defined.contains(name);
        self.used.get(name).filter(|_| !own).map(String::as_str)
    }

    /// The resources of the interfaces that the file uses that `ty` names.
    fn names_used(&self, ty: &TypeExpr, out: &mut BTreeSet<String>) {
        match ty {
            TypeExpr::Named(name, args) => {
                if self.used(name).is_some() {
                    out.insert(name.to_string());
                }
                args.iter().for_each(|a| self.names_used(a, out));
            }
            TypeExpr::Fn(params, ret, _) => {
                let parts = params.iter().chain(ret.as_deref());
                parts.for_each(|p| self.names_used(p, out));
            }
            TypeExpr::Tuple(parts) => parts.iter().for_each(|p| self.names_used(p, out)),
            TypeExpr::Lent(ty) => self.names_used(ty, out),
        }
    }

    /// The exported types `ty` names, directly.
    fn named(&self, ty: &TypeExpr, out: &mut Vec<String>) {
        match ty {
            TypeExpr::Named(name, args) => {
                if self.types.contains_key(&**name) {
                    out.push(name.to_string());
                }
                args.iter().for_each(|a| self.named(a, out));
            }
            TypeExpr::Fn(params, ret, _) => {
                params.iter().for_each(|p| self.named(p, out));
                if let Some(ret) = ret {
                    self.named(ret, out);
                }
            }
            TypeExpr::Tuple(parts) => parts.iter().for_each(|p| self.named(p, out)),
            TypeExpr::Lent(ty) => self.named(ty, out),
        }
    }

    /// Whether the function `full` passes a Stream: that goes on after it
    /// returned, so WIT's function is async.
    fn passes_stream(&self, full: &str) -> bool {
        let Some(def) = self.fns.get(full) else {
            return false;
        };
        let mut seen = BTreeSet::new();
        let types = def.params.iter().filter_map(|p| p.ty.as_ref());
        types.chain(&def.ret).any(|t| self.has_stream(t, &mut seen))
    }

    fn has_stream(&self, ty: &TypeExpr, seen: &mut BTreeSet<String>) -> bool {
        match ty {
            TypeExpr::Named(name, args) => {
                if &**name == crate::check::STREAM || args.iter().any(|a| self.has_stream(a, seen)) {
                    return true;
                }
                let Some(def) = self.types.get(&**name) else {
                    return false;
                };
                if !seen.insert(name.to_string()) {
                    return false;
                }
                match &def.body {
                    TypeBody::Record(fields) => fields.iter().any(|(_, t)| self.has_stream(t, seen)),
                    TypeBody::Enum(cases) => cases
                        .iter()
                        .flat_map(|(_, holds)| holds.types())
                        .any(|t| self.has_stream(t, seen)),
                    TypeBody::Class(_) | TypeBody::Resource(_) | TypeBody::Refined(_) => false,
                }
            }
            TypeExpr::Fn(..) => false,
            TypeExpr::Tuple(parts) => parts.iter().any(|p| self.has_stream(p, seen)),
            TypeExpr::Lent(ty) => self.has_stream(ty, seen),
        }
    }

    /// The types each exported type's fields or cases hold.
    fn holds(&self, def: &TypeDef) -> Vec<String> {
        let mut out = Vec::new();
        self.members(&def.name, &mut |t| self.named(t, &mut out));
        out
    }

    /// Call `f` on the type of each field, or of what each case holds, of the
    /// exported type `name`.
    fn members(&self, name: &str, f: &mut dyn FnMut(&TypeExpr)) {
        match &self.types[name].body {
            TypeBody::Record(fields) => fields.iter().for_each(|(_, t)| f(t)),
            TypeBody::Enum(cases) => cases.iter().flat_map(|(_, holds)| holds.types()).for_each(f),
            TypeBody::Class(_) | TypeBody::Resource(_) | TypeBody::Refined(_) => {}
        }
    }

    /// `ty` in WIT, for what `context` says. If a call `lends` it, so are the
    /// resources in it.
    fn wit_type(&self, ty: &TypeExpr, lends: bool, context: &str) -> Result<String, String> {
        let wrong = |why: &str| Err(format!("{context}: {why}"));
        match ty {
            TypeExpr::Fn(..) => wrong("a function value cannot cross a component boundary"),
            TypeExpr::Lent(_) => {
                wrong("only this component can be lent what a function gives: give it for good, without lent")
            }
            TypeExpr::Tuple(parts) => {
                let parts: Vec<String> = parts
                    .iter()
                    .map(|t| self.wit_type(t, lends, context))
                    .collect::<Result<_, _>>()?;
                Ok(format!("tuple<{}>", parts.join(", ")))
            }
            TypeExpr::Named(name, args) => {
                let arg = |i: usize| -> Result<String, String> {
                    match args.get(i) {
                        Some(TypeExpr::Named(n, a)) if &**n == "Nil" && a.is_empty() => Ok("_".into()),
                        Some(t) => self.wit_type(t, lends, context),
                        None => Err(format!("{context}: {name} needs its type arguments")),
                    }
                };
                Ok(match (&**name, args.len()) {
                    ("Bool", 0) => "bool".into(),
                    ("Char", 0) => "char".into(),
                    ("Str", 0) => "string".into(),
                    ("Int", 0) => "s64".into(),
                    ("Float", 0) => "f64".into(),
                    ("U8", 0) => "u8".into(),
                    ("U16", 0) => "u16".into(),
                    ("U32", 0) => "u32".into(),
                    ("U64", 0) => "u64".into(),
                    ("S8", 0) => "s8".into(),
                    ("S16", 0) => "s16".into(),
                    ("S32", 0) => "s32".into(),
                    ("Bytes", 0) => "list<u8>".into(),
                    ("Nil", 0) => return wrong("Nil is no value to pass: leave it out"),
                    ("List", 1) => {
                        let item = self.wit_type(&args[0], lends, context)?;
                        format!("list<{item}>")
                    }
                    ("Option", 1) => {
                        let item = self.wit_type(&args[0], lends, context)?;
                        format!("option<{item}>")
                    }
                    ("Result", 2) => match (arg(0)?.as_str(), arg(1)?.as_str()) {
                        ("_", "_") => "result".into(),
                        (ok, "_") => format!("result<{ok}>"),
                        (ok, err) => format!("result<{ok}, {err}>"),
                    },
                    ("Stream", 2) => {
                        if !matches!(&args[0], TypeExpr::Named(n, a) if &**n == "Bytes" && a.is_empty()) {
                            return wrong("only a Stream of Bytes can cross a component boundary yet");
                        }
                        match arg(1)?.as_str() {
                            "_" => "tuple<stream<u8>, future<result>>".into(),
                            "string" => "tuple<stream<u8>, future<result<_, string>>>".into(),
                            // The kernel's links pass no others (crates/link).
                            _ => {
                                return wrong(
                                    "a Stream that crosses a component boundary can end only with a Str error, or Nil, yet",
                                );
                            }
                        }
                    }
                    ("Secret", 1) => {
                        return wrong(
                            "a Secret cannot cross a component boundary, as nothing says what is on the other side: x.reveal() is what can",
                        );
                    }
                    (name, 0) if self.types.contains_key(name) || self.used(name).is_some() => {
                        let here = self.type_name(name)?;
                        match lends && self.resource(ty).is_some() && self.holds_resource(ty) {
                            true => format!("borrow<{here}>"),
                            false => here,
                        }
                    }
                    (name, 0) if self.defined.contains(name) && name.contains('/') => {
                        let own = own_name(name);
                        let line = match name.contains(':') {
                            true => format!("a line like use LIBRARY/{own}"),
                            false => format!("use @/{name}"),
                        };
                        return wrong(&format!(
                            "{own} is another file's type, and a contract's types are in its interface or provide block: name it at the top of the block, with {line}"
                        ));
                    }
                    (name, 0) if self.defined.contains(name) => {
                        return wrong(&format!(
                            "{name} is the file's own type, outside every block: a type a contract uses goes inside its interface or provide block"
                        ));
                    }
                    (name, _) => {
                        let mut whole: Vec<&str> = self
                            .types
                            .keys()
                            .copied()
                            .filter(|t| short_name(t) == name)
                            .collect();
                        whole.sort();
                        let hint = match whole.is_empty() {
                            true => String::new(),
                            false => {
                                format!(": an interface's type goes by both names, {}", whole.join(" or "))
                            }
                        };
                        return wrong(&format!("{name} is not a type a component can pass{hint}"));
                    }
                })
            }
        }
    }

    /// The doc comment of `key` (as [`Exports::docs`] names it), as WIT
    /// lines indented by `indent`.
    fn doc(&self, out: &mut String, key: &str, indent: &str) {
        if let Some(text) = self.exports.docs.get(key) {
            for line in text.lines() {
                match line.is_empty() {
                    true => _ = writeln!(out, "{indent}///"),
                    false => _ = writeln!(out, "{indent}/// {line}"),
                }
            }
        }
    }

    /// The `fields` of `of` (a record, or a case with named fields) in WIT.
    fn fields(
        &self,
        out: &mut String,
        of: &str,
        fields: &[(Rc<str>, TypeExpr)],
        lends: bool,
        indent: &str,
    ) -> Result<(), String> {
        for (field, ty) in fields {
            let member = format!("{of}.{field}");
            self.doc(out, &member, indent);
            let ty = self.wit_type(ty, lends, &member)?;
            _ = writeln!(out, "{indent}{}: {ty},", wit_name(field)?);
        }
        Ok(())
    }

    /// An exported type's WIT definition: for a class or resource, a WIT
    /// resource with its functions (`methods`, as [`Interface::methods`]),
    /// each async if `suspends` says it can suspend.
    fn type_def(
        &self,
        out: &mut String,
        name: &str,
        indent: &str,
        methods: &[(String, String, u32)],
        suspends: &dyn Fn(&str) -> bool,
    ) -> Result<(), String> {
        let def = self.types[name];
        if !def.generics.is_empty() {
            return Err(format!(
                "line {}: {name}<{}>: a generic type cannot cross a component boundary (WIT has no type parameters): define it for the types it holds",
                def.pos.line,
                def.generics.join(", ")
            ));
        }
        self.doc(out, name, indent);
        let member = |m: &str| format!("{name}.{m}");
        let lends = self.lent.contains(name);
        let inner = format!("{indent}  ");
        let placed = |e: String| format!("line {}: {e}", def.pos.line);
        // The records of an enum's cases with named fields, after it.
        let mut records = String::new();
        match &def.body {
            TypeBody::Refined(_) => unreachable!("refused where its block is read"),
            TypeBody::Record(fields) => {
                if fields.is_empty() {
                    return Err(format!("record {name}: a WIT record needs a field"));
                }
                _ = writeln!(out, "{indent}record {} {{", type_wit_name(name)?);
                self.fields(out, name, fields, lends, &inner).map_err(placed)?;
            }
            TypeBody::Enum(cases) => {
                // WIT's cases have no named fields: a record holds them,
                // named after the enum and the case (crate::abi::note_case_fields).
                for (case, holds) in cases {
                    let record = format!("{name}{case}");
                    match holds {
                        Holds::Fields(fields) => {
                            if self.types.contains_key(&*record) {
                                return Err(format!(
                                    "line {}: {record} is the name in WIT of the fields of {name}'s case {case}: name the type something else",
                                    self.types[&*record].pos.line
                                ));
                            }
                            _ = writeln!(
                                records,
                                "\n{indent}/// The fields of `{}`'s `{}`.",
                                type_wit_name(name)?,
                                wit_name(case)?
                            );
                            _ = writeln!(records, "{indent}record {} {{", type_wit_name(&record)?);
                            self.fields(&mut records, &member(case), fields, lends, &inner)
                                .map_err(placed)?;
                            _ = writeln!(records, "{indent}}}");
                        }
                        Holds::One(TypeExpr::Named(held, _)) if **held == *record => {
                            return Err(format!(
                                "line {}: {name}'s case {case} holds a {record}, which in WIT is how a case with named fields looks: write {case} {{ ... }} with its fields, or name the record something else",
                                def.pos.line
                            ));
                        }
                        _ => {}
                    }
                }
                let plain = cases.iter().all(|(_, holds)| *holds == Holds::Nothing);
                let kind = if plain { "enum" } else { "variant" };
                _ = writeln!(out, "{indent}{kind} {} {{", type_wit_name(name)?);
                for (case, holds) in cases {
                    self.doc(out, &member(case), &inner);
                    match holds {
                        Holds::One(ty) => {
                            let ty = self.wit_type(ty, lends, &member(case)).map_err(placed)?;
                            _ = writeln!(out, "{inner}{}({ty}),", wit_name(case)?);
                        }
                        Holds::Fields(_) => {
                            let record = type_wit_name(&format!("{name}{case}"))?;
                            _ = writeln!(out, "{inner}{}({record}),", wit_name(case)?);
                        }
                        Holds::Nothing => _ = writeln!(out, "{inner}{},", wit_name(case)?),
                    }
                }
            }
            TypeBody::Class(_) | TypeBody::Resource(_) => {
                let resource = matches!(def.body, TypeBody::Resource(_));
                _ = writeln!(out, "{indent}resource {} {{", type_wit_name(name)?);
                for (ty, f, line) in methods.iter().filter(|(t, ..)| t == name) {
                    let full = format!("{ty}.{f}");
                    let def = self
                        .fns
                        .get(full.as_str())
                        .ok_or_else(|| format!("{full} is missing"))?;
                    let at = |why: String| Err(format!("line {line}: {full}: {why}"));
                    let method = def.params.first().is_some_and(|p| &*p.name == "self");
                    if f == "drop" {
                        if resource && method {
                            // The resource's own drop, which runs when
                            // the handle goes.
                            continue;
                        }
                        return at("drop is the name of a resource's own drop: name it otherwise".into());
                    }
                    let (params, result) = self.signature(def, &full, *line)?;
                    self.doc(out, &full, &inner);
                    self.notes(out, &full, def, &inner)?;
                    let wait = if suspends(&full) { "async " } else { "" };
                    if f == "new" && !method {
                        if !matches!(&def.ret, Some(TypeExpr::Named(n, a)) if **n == *name && a.is_empty()) {
                            return at(format!(
                                "{name}(...) makes a {name}, so {full} returns one: a WIT constructor cannot fail or return anything else"
                            ));
                        }
                        if !wait.is_empty() {
                            return at("a WIT constructor cannot wait".into());
                        }
                        _ = writeln!(out, "{inner}constructor({params});");
                    } else {
                        let kind = if method { "" } else { "static " };
                        _ = writeln!(
                            out,
                            "{inner}{}: {kind}{wait}func({params}){result};",
                            wit_name(f)?
                        );
                    }
                }
            }
        }
        _ = writeln!(out, "{indent}}}");
        out.push_str(&records);
        Ok(())
    }

    /// The WIT name of the class or resource `ty` is, if it is one of the
    /// package's.
    fn resource(&self, ty: &TypeExpr) -> Option<String> {
        match ty {
            TypeExpr::Named(name, args) if args.is_empty() && self.used(name).is_some() => {
                self.type_name(name).ok()
            }
            TypeExpr::Named(name, args) if args.is_empty() => self
                .types
                .get(&**name)
                .filter(|def| matches!(def.body, TypeBody::Class(_) | TypeBody::Resource(_)))
                .and_then(|_| self.type_name(name).ok()),
            _ => None,
        }
    }

    /// The exported types `ty` names, and those their fields and cases
    /// hold, and so on.
    fn reaches(&self, ty: &TypeExpr) -> BTreeSet<String> {
        let mut all = BTreeSet::new();
        let mut next = Vec::new();
        self.named(ty, &mut next);
        while let Some(name) = next.pop() {
            if all.insert(name.clone()) {
                next.extend(self.holds(self.types[name.as_str()]));
            }
        }
        all
    }

    /// Whether `ty` is or holds a resource (not a class) of the
    /// package's: what a call takes for good.
    fn holds_resource(&self, ty: &TypeExpr) -> bool {
        let mut used = BTreeSet::new();
        self.names_used(ty, &mut used);
        let reached = self.reaches(ty);
        reached
            .iter()
            .for_each(|name| self.members(name, &mut |t| self.names_used(t, &mut used)));
        !used.is_empty()
            || reached
                .iter()
                .any(|name| matches!(self.types[name.as_str()].body, TypeBody::Resource(_)))
    }

    /// The first resource the exported type `name` is or holds that is a
    /// contract's only, and its block's name.
    fn unserved(&self, name: &str) -> Option<(String, &str)> {
        let ty = TypeExpr::Named(name.into(), Vec::new());
        self.reaches(&ty).into_iter().find_map(|name| {
            let (_, block) = self.exports.types().find(|(t, _)| *t == name)?;
            let resource = matches!(self.types[name.as_str()].body, TypeBody::Resource(_));
            (resource && !block.served()).then_some((name, block.name.as_str()))
        })
    }

    /// A function's WIT parameters (but `self`) and result (` -> ...`, or
    /// nothing). A class or resource it is lent is a `borrow`; one it takes
    /// (`own`) and one it returns, a handle of its own.
    fn signature(&self, def: &FnDef, full: &str, line: u32) -> Result<(String, String), String> {
        let at = |why: String| format!("line {line}: {full}: {why}");
        if !def.generics.is_empty() {
            return Err(at("an exported function cannot be generic".into()));
        }
        if def.params.iter().any(|p| &*p.name == "self" && p.own) {
            return Err(at(
                "self is own, but a WIT method only borrows it: make it a function of the interface that takes one".into(),
            ));
        }
        let mut params = Vec::new();
        for p in def.params.iter().filter(|p| &*p.name != "self") {
            let Some(ty) = &p.ty else {
                return Err(at(format!(
                    "give {} its type: the contract says what each parameter is",
                    p.name
                )));
            };
            // What the function is lent is a borrow, and so is a resource in
            // a list or a record that it is lent; what it takes for good
            // (`own`) is not. A class is shared, so it is only ever lent.
            let name = &p.name;
            let ty = match (self.resource(ty), p.own) {
                (Some(_), true) if !self.holds_resource(ty) => {
                    return Err(at(format!(
                        "{name} is a class, which is shared, not given: leave out own, and the call lends it"
                    )));
                }
                (Some(handle), true) => handle,
                (Some(handle), false) => format!("borrow<{handle}>"),
                (None, own) => {
                    let stream = self.has_stream(ty, &mut BTreeSet::new());
                    // What writes a Stream keeps all it is passed.
                    let keeps = own && crate::ast::writes_stream(def).is_some();
                    let holds = stream || self.holds_resource(ty);
                    if own && !holds && !keeps {
                        return Err(at(format!(
                            "{name} is own, so it holds resources of this package's contracts"
                        )));
                    }
                    if !own && stream {
                        return Err(at(format!(
                            "{name} is or holds a Stream, which a call gives away: mark it own"
                        )));
                    }
                    let both = self
                        .holding(ty)
                        .find_map(|t| Some((self.given.get(&t)?, t)).filter(|(_, t)| self.lent.contains(t)));
                    if let Some((other, held)) = both.filter(|_| !own) {
                        return Err(at(format!(
                            "{name} lends the resources in a {held}, and {other} gives them away in one: a type of a contract does only one of these, so mark {name} own, or define another type"
                        )));
                    }
                    self.wit_type(ty, !own, &format!("line {line}: {full}'s {name}"))?
                }
            };
            params.push(format!("{}: {ty}", wit_name(&p.name)?));
        }
        let result = match &def.ret {
            None => String::new(),
            Some(TypeExpr::Named(n, a)) if &**n == "Nil" && a.is_empty() => String::new(),
            Some(ty) => format!(
                " -> {}",
                self.wit_type(ty, false, &format!("line {line}: {full}'s result"))?
            ),
        };
        Ok((params.join(", "), result))
    }

    /// The constant `value` as the contract's importers know it: with its
    /// names as they come back from WIT, those of records without the
    /// interface's, which each importer calls something of its own, and every field of its records, as
    /// WIT has no defaults for those.
    fn wit_constant(&self, value: &Expr) -> Result<Expr, String> {
        let name = |name: &str| -> Result<Rc<str>, String> { Ok(type_name(&wit_name(name)?).into()) };
        // What a parameter's type is, its importers know, so a case has no
        // need of its enum's name; `None` and the like are the same there.
        let wit_case = |case: &CaseName| -> Result<Box<CaseName>, String> {
            let owner = case.owner.as_deref().unwrap_or_default();
            match matches!(owner, "Option" | "Result") {
                true => Ok(Box::new(case.clone())),
                false => Ok(CaseName::implied(name(&case.name)?)),
            }
        };
        let at = |e: &At<Expr>| Ok::<_, String>(At::new(e.pos, self.wit_constant(e)?));
        let all = |items: &[At<Expr>]| items.iter().map(at).collect::<Result<Vec<_>, _>>();
        Ok(match value {
            Expr::Case(case) => Expr::Case(wit_case(case)?),
            Expr::List(items) => Expr::List(all(items)?),
            Expr::Tuple(items) => Expr::Tuple(all(items)?),
            Expr::Call(case, args, _) => Expr::Call(
                Box::new(at(case)?),
                Args::plain(all(&args.given)?),
                Default::default(),
            ),
            Expr::Record(record, fields, None, _) => {
                let def = match record {
                    Maker::Record(record) => self.types.get(&**record),
                    Maker::Case(_) => None,
                };
                let defaults = def.map_or(&[][..], |def| &def.defaults);
                let left_out = defaults
                    .iter()
                    .filter(|(d, _)| !fields.iter().any(|(f, _)| f == d));
                let fields = fields
                    .iter()
                    .chain(left_out)
                    .map(|(field, value)| Ok((field_name(&wit_name(field)?).into(), at(value)?)));
                Expr::Record(
                    match record {
                        Maker::Record(record) => Maker::Record(name(short_name(record))?),
                        Maker::Case(case) => Maker::Case(wit_case(case)?),
                    },
                    fields.collect::<Result<_, String>>()?,
                    None,
                    Default::default(),
                )
            }
            other => other.constant().ok_or("a parameter's default is a constant")?,
        })
    }

    /// What WIT cannot say of the parameters of `def` (documented as `key`),
    /// for its Squire callers: those a call can leave out and what they are
    /// then (callers in other languages pass them all), and those it
    /// treats alike. [`crate::module::Notes`] reads it back.
    fn notes(&self, out: &mut String, key: &str, def: &FnDef, indent: &str) -> Result<(), String> {
        if let Some(needed) = def.requires.first() {
            return Err(format!(
                "{key} is an interface's function, which any component can call, so it cannot have requires: ask inside it, with if available {} {{ ... }}",
                needed.node
            ));
        }
        if def.checks_caller() {
            return Err(format!(
                "{key} is an interface's function, which any component can call, so it cannot have requires: check inside it, and give an Err or a None"
            ));
        }
        let mut notes = Vec::new();
        for p in &def.params {
            if let Some(default) = &p.default {
                let default = self.wit_constant(default)?;
                notes.push(format!(
                    "@default {} = {}",
                    wit_name(&p.name)?,
                    Constant(&default)
                ));
            }
        }
        if !def.symmetric.is_empty() {
            let names: Vec<String> = def
                .symmetric
                .iter()
                .map(|n| wit_name(n))
                .collect::<Result<_, _>>()?;
            notes.push(format!("@symmetric {}", names.join(", ")));
        }
        if !notes.is_empty() && self.exports.docs.contains_key(key) {
            _ = writeln!(out, "{indent}///");
        }
        for note in notes {
            _ = writeln!(out, "{indent}/// {note}");
        }
        Ok(())
    }

    /// The function `Iface.f` of an interface, as a WIT function.
    fn func(
        &self,
        out: &mut String,
        iface: &str,
        name: &str,
        line: u32,
        suspends: bool,
    ) -> Result<(), String> {
        let full = format!("{iface}.{name}");
        let def = self
            .fns
            .get(full.as_str())
            .ok_or_else(|| format!("{full} is missing"))?;
        let (params, result) = self.signature(def, &full, line)?;
        self.doc(out, &full, "  ");
        self.notes(out, &full, def, "  ")?;
        let kind = if suspends { "async func" } else { "func" };
        _ = writeln!(out, "  {}: {kind}({params}){result};", wit_name(name)?);
        Ok(())
    }
}

/// The WIT package of a package file's `interface` and `provide Name`
/// blocks, if it has any: `package` is its line, `program` the file
/// parsed, `suspends` whether the function of this
/// global name (`Todos.add`) can suspend, and `source` the file's path,
/// for the header. Each block's types go in its interface, and another
/// interface that uses one has a `use` line for it, as one has for each of the
/// resources `used` that it passes.
pub fn wit(
    package: &Package,
    exports: &Exports,
    used: &Used,
    program: &Block,
    suspends: &dyn Fn(&str) -> bool,
    source: &str,
) -> Result<Option<String>, String> {
    if exports.interfaces.is_empty() {
        return Err(format!(
            "line {}: package {package} defines and serves nothing: add a block, like provide Todos {{ fn add(text: Str) -> Item {{ ... }} }}",
            package.line
        ));
    }
    if !exports.interfaces.iter().any(Interface::generated) {
        return Ok(None);
    }
    let mut contract = Contract::new(exports, used, program);
    let owner: HashMap<&str, usize> = exports
        .interfaces
        .iter()
        .enumerate()
        .flat_map(|(i, block)| block.types.iter().map(move |(t, _)| (t.as_str(), i)))
        .collect();
    let mut out = format!(
        "{GENERATED} {source} by squire-mkimage (squire-mkimage wit). Do not edit:\n// change {source} and run it again.\npackage {package};\n"
    );
    for (index, iface) in exports.interfaces.iter().enumerate() {
        if !iface.generated() {
            continue;
        }
        let own: Vec<&String> = iface.types.iter().map(|(t, _)| t).collect();
        if iface.fns.is_empty() && own.is_empty() {
            return Err(format!(
                "line {}: interface {} is empty: a contract has functions or types",
                iface.line, iface.name
            ));
        }
        for (ty, f, line) in &iface.methods {
            let ours = own.contains(&ty)
                && contract
                    .resource(&TypeExpr::Named(ty.as_str().into(), Vec::new()))
                    .is_some();
            if !ours {
                return Err(format!(
                    "line {line}: {ty}.{f}: a function of a type in {} {} is one of its own {} (a WIT resource)",
                    if iface.served() { "provide" } else { "interface" },
                    iface.name,
                    if iface.served() {
                        "classes or resources"
                    } else {
                        "resources"
                    },
                ));
            }
        }
        // The types its functions and its own types name.
        let mut needed = Vec::new();
        let mut used = BTreeSet::new();
        let mut names = |t: &TypeExpr| {
            contract.named(t, &mut needed);
            contract.names_used(t, &mut used);
        };
        let fns = iface.fns.iter().map(|(f, _)| format!("{}.{f}", iface.name));
        let methods = iface.methods.iter().map(|(ty, f, _)| format!("{ty}.{f}"));
        for def in fns.chain(methods).filter_map(|f| contract.fns.get(f.as_str())) {
            def.params
                .iter()
                .filter_map(|p| p.ty.as_ref())
                .chain(&def.ret)
                .for_each(&mut names);
        }
        for ty in &own {
            contract.members(ty, &mut names);
        }
        if iface.served() {
            for ty in &needed {
                if let Some((resource, block)) = contract.unserved(ty) {
                    let holds = match *ty == resource {
                        true => String::new(),
                        false => format!("{ty} holds {resource}, and "),
                    };
                    return Err(format!(
                        "line {}: {}: {holds}{resource} is a resource of a contract only (interface {block}): nothing here serves it, so only an interface block can use it",
                        iface.line, iface.name
                    ));
                }
            }
        }
        // Other interfaces' types, by what WIT calls the interface here.
        let mut uses: std::collections::BTreeMap<String, BTreeSet<&str>> = Default::default();
        for ty in &needed {
            if let Some(&o) = owner.get(ty.as_str())
                && o != index
            {
                if !exports.interfaces[o].generated() {
                    return Err(format!(
                        "line {}: {} uses {ty}, which is in a contract of another package: a contract cannot use those yet",
                        iface.line, iface.name
                    ));
                }
                let from = wit_name(&exports.interfaces[o].name)?;
                uses.entry(from).or_default().insert(ty);
            }
        }
        for resource in &used {
            // (The version comes after the interface: `a:b/c@0.1.0.{d}`.)
            let from = contract.used(resource).expect("it is named as one that is used");
            uses.entry(from.to_string()).or_default().insert(resource);
        }
        // WIT names an interface's types and functions alike.
        let mut types: Vec<String> = own.iter().map(|t| type_wit_name(t)).collect::<Result<_, _>>()?;
        for ty in &own {
            if let TypeBody::Enum(cases) = &contract.types[ty.as_str()].body {
                for (case, _) in cases.iter().filter(|(_, h)| matches!(h, Holds::Fields(_))) {
                    types.push(type_wit_name(&format!("{ty}{case}"))?);
                }
            }
        }
        let functions = iface.fns.iter().map(|(f, _)| wit_name(f).unwrap_or_default());
        let mut taken: BTreeSet<String> = types.iter().cloned().chain(functions).collect();
        contract.renamed.clear();
        let mut lines = String::new();
        for (from, others) in &uses {
            let mut names = Vec::new();
            for ty in others {
                let name = type_wit_name(ty)?;
                if taken.insert(name.clone()) {
                    names.push(name);
                    continue;
                }
                let bare = |name: &str| name.trim_start_matches('%').to_string();
                let interface = from.rsplit('/').next().and_then(|name| name.split('@').next());
                let base = format!("{}-{}", bare(interface.unwrap_or_default()), bare(&name));
                let mut here = base.clone();
                let mut count = 1;
                // Two packages can each have an interface of one name.
                while !taken.insert(here.clone()) {
                    count += 1;
                    here = format!("{base}{count}");
                }
                names.push(format!("{name} as {here}"));
                contract.renamed.insert(ty.to_string(), here);
            }
            _ = writeln!(lines, "  use {from}.{{{}}};", names.join(", "));
        }
        out.push('\n');
        contract.doc(&mut out, &iface.name, "");
        _ = writeln!(out, "interface {} {{", wit_name(&iface.name)?);
        out.push_str(&lines);
        let mut first = lines.is_empty();
        // Whether the function `f` waits, so that it is async in WIT.
        let suspending = |f: &str| {
            let waits = match iface.served() {
                true => suspends(f),
                false => iface.waits.iter().any(|w| w == f),
            };
            waits || contract.passes_stream(f)
        };
        for ty in &own {
            if !first {
                out.push('\n');
            }
            contract.type_def(&mut out, ty, "  ", &iface.methods, &suspending)?;
            first = false;
        }
        for (f, line) in &iface.fns {
            if let Some(ty) = types.iter().find(|t| **t == wit_name(f).unwrap_or_default()) {
                return Err(format!(
                    "line {line}: {}.{f} and the type {} would have the same WIT name, {ty}: rename one",
                    iface.name,
                    crate::module::type_name(ty)
                ));
            }
        }
        for (f, line) in &iface.fns {
            if !first {
                out.push('\n');
            }
            first = false;
            let full = format!("{}.{f}", iface.name);
            contract.func(&mut out, &iface.name, f, *line, suspending(&full))?;
        }
        out.push_str("}\n");
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squire_names_become_wit_names() {
        assert_eq!(wit_name("WallClock").unwrap(), "wall-clock");
        assert_eq!(wit_name("wait_for").unwrap(), "wait-for");
        assert_eq!(wit_name("Todos").unwrap(), "todos");
        assert_eq!(wit_name("list").unwrap(), "%list");
        assert_eq!(wit_name("utf8_len").unwrap(), "utf8-len");
        assert!(wit_name("a_1").is_err());
        for name in ["WallClock", "wait_for", "Todos", "utf8_len", "Vec2"] {
            let wit = wit_name(name).unwrap();
            let back = match name.starts_with(|c: char| c.is_ascii_uppercase()) {
                true => crate::module::type_name(&wit),
                false => crate::module::value_name(&wit).unwrap(),
            };
            assert_eq!(back, name);
        }
    }
}
