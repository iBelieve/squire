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
//! capitalized too. WIT's integers are Squire's sized integers, checked as
//! they cross (see [`crate::abi`]); tuples and flags are not supported
//! yet.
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

use crate::abi::{AbiType, IMPORTED_HANDLE, TypeDef};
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
    /// The function's Squire name (`wait_for`); a resource's function's
    /// name within its type (`add` for `Counter.add`, `new` for its
    /// constructor, `drop` for its drop).
    pub name: String,
    /// A method's first parameter is the resource it is called on.
    pub params: Vec<AbiType>,
    pub result: Option<AbiType>,
    pub kind: FuncKind,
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
}

impl FuncKind {
    /// The resource it belongs to.
    pub fn resource(self) -> Option<u32> {
        match self {
            FuncKind::Free => None,
            FuncKind::Constructor(t) | FuncKind::Method(t) | FuncKind::Static(t) | FuncKind::Drop(t) => {
                Some(t)
            }
        }
    }
}

impl Func {
    /// Its name in Squire: `wait_for`, or `Counter.add`.
    pub fn squire_name(&self, desc: &Descriptor) -> String {
        match self.kind.resource() {
            Some(t) => format!("{}.{}", desc.types[t as usize].name(), self.name),
            None => self.name.clone(),
        }
    }
}

/// Squire's words, which a WIT name cannot become.
const KEYWORDS: &[&str] = &[
    "let", "var", "fn", "record", "enum", "match", "if", "else", "while", "for", "in", "return", "break",
    "continue", "true", "false", "nil", "self", "class", "resource", "own", "trait", "impl",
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
            Named(i) | Own(i) | Borrow(i) => Ty::named(self.types[*i as usize].name(), vec![]),
        }
    }

    /// Whether a value of `ty` moves across rather than being lent: it is
    /// or holds an owned resource that the world imports (or a
    /// `resource` the file defines, which [`check_world`] asks the
    /// checker about).
    pub fn moves(&self, ty: &AbiType) -> bool {
        self.holds(ty, &mut |t| matches!(t, AbiType::Own(_)))
    }

    /// Whether `ty` is or holds a type `is` says yes to.
    fn holds(&self, ty: &AbiType, is: &mut dyn FnMut(&AbiType) -> bool) -> bool {
        if is(ty) {
            return true;
        }
        match ty {
            AbiType::List(t) | AbiType::Option(t) => self.holds(t, is),
            AbiType::Result(a, b) => [a, b].into_iter().flatten().any(|t| self.holds(t, is)),
            AbiType::Named(i) => match &self.types[*i as usize] {
                TypeDef::Record { fields, .. } => fields.iter().any(|(_, t)| self.holds(t, is)),
                TypeDef::Enum { cases, .. } => cases.iter().flatten_types().any(|t| self.holds(t, is)),
                TypeDef::Resource { .. } => false,
            },
            _ => false,
        }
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
                TypeDef::Enum { cases, .. } => held.extend(cases.iter().flatten_types()),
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
        let params = func.params.iter().map(|t| self.squire_type(t)).collect();
        let ret = func.result.as_ref().map_or(Ty::Nil, |t| self.squire_type(t));
        Ty::func(params, ret)
    }

    /// The Squire code that defines the world's types and imports: each
    /// imported interface is a type (a record with no fields), and each of
    /// its functions a static function of that type. The interface is not
    /// a value a program could hold or pass on. An imported resource is a
    /// Squire resource holding its handle, its functions its methods and
    /// static functions, and its drop the handle's. An exported resource
    /// is the file's to define.
    pub fn preamble(&self) -> Result<String, String> {
        self.check_resources()?;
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
                TypeDef::Resource { name, imported: true } => {
                    _ = writeln!(out, "resource {name} {{ {IMPORTED_HANDLE}: U32 }}");
                }
                TypeDef::Resource { imported: false, .. } => {}
            }
        }
        let mut interfaces = BTreeSet::new();
        for (index, func) in self.imports.iter().enumerate() {
            let ret = func.result.as_ref().map_or(Ty::Nil, |t| self.squire_type(t));
            // A method's first parameter is `self`.
            let method = matches!(func.kind, FuncKind::Method(_) | FuncKind::Drop(_));
            let params: Vec<String> = (0..func.params.len())
                .map(|i| match i {
                    0 if method => "self".to_string(),
                    i => format!("a{i}"),
                })
                .collect();
            let typed: Vec<String> = func
                .params
                .iter()
                .zip(&params)
                .skip(usize::from(method))
                .map(|(t, p)| {
                    let own = if self.moves(t) { "own " } else { "" };
                    format!("{own}{p}: {}", self.squire_type(t))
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
            let call = format!("{HOST}({index}, {owns}{args})");
            let ret = format!(" -> {ret}");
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
                    if interfaces.insert(interface.clone()) {
                        taken(&ty)?;
                        _ = writeln!(out, "record {ty} {{}}");
                    }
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
                TypeDef::Resource { name, imported } => {
                    w.0.push(2);
                    w.str(name);
                    w.0.push(u8::from(*imported));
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
                let (tag, t) = match func.kind {
                    FuncKind::Free => (0, 0),
                    FuncKind::Constructor(t) => (1, t),
                    FuncKind::Method(t) => (2, t),
                    FuncKind::Static(t) => (3, t),
                    FuncKind::Drop(t) => (4, t),
                };
                w.0.push(tag);
                w.u32(t);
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
            if tag == 2 {
                let imported = r.byte()? != 0;
                types.push(TypeDef::Resource { name, imported });
                continue;
            }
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
                let tag = r.byte()?;
                let t = r.u32()?;
                let kind = match tag {
                    0 => FuncKind::Free,
                    1 => FuncKind::Constructor(t),
                    2 => FuncKind::Method(t),
                    3 => FuncKind::Static(t),
                    4 => FuncKind::Drop(t),
                    _ => {
                        return Err(format!(
                            "unknown function kind {tag} in a Squire module descriptor"
                        ));
                    }
                };
                list.push(Func {
                    interface,
                    name,
                    params,
                    result,
                    kind,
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

    /// Check that every type index is in range and of the right kind,
    /// before any code indexes with them.
    fn validate(&self) -> Result<(), String> {
        let resource = |i: u32| matches!(self.types.get(i as usize), Some(TypeDef::Resource { .. }));
        let ok = |ty: &AbiType, n: usize| -> bool {
            fn walk(ty: &AbiType, n: usize, resource: &dyn Fn(u32) -> bool) -> bool {
                match ty {
                    AbiType::List(t) | AbiType::Option(t) => walk(t, n, resource),
                    AbiType::Result(a, b) => [a, b]
                        .iter()
                        .all(|t| t.as_deref().is_none_or(|t| walk(t, n, resource))),
                    AbiType::Named(i) => (*i as usize) < n && !resource(*i),
                    AbiType::Own(i) | AbiType::Borrow(i) => resource(*i),
                    _ => true,
                }
            }
            walk(ty, n, &resource)
        };
        let n = self.types.len();
        let in_types = self.types.iter().enumerate().all(|(i, def)| match def {
            // A type refers only to types before it: no cycles.
            TypeDef::Record { fields, .. } => fields.iter().all(|(_, t)| ok(t, i)),
            TypeDef::Enum { cases, .. } => cases.iter().all(|(_, t)| t.as_ref().is_none_or(|t| ok(t, i))),
            TypeDef::Resource { .. } => true,
        });
        let in_funcs = self.imports.iter().chain(&self.exports).all(|f| {
            f.params.iter().chain(&f.result).all(|t| ok(t, n)) && f.kind.resource().is_none_or(resource)
        });
        match in_types && in_funcs {
            true => Ok(()),
            false => Err("a Squire module descriptor refers to a type it does not have".into()),
        }
    }
}

/// The payload types of an enum's cases.
trait CaseTypes<'a> {
    fn flatten_types(self) -> impl Iterator<Item = &'a AbiType>;
}

impl<'a, I: Iterator<Item = &'a (String, Option<AbiType>)>> CaseTypes<'a> for I {
    fn flatten_types(self) -> impl Iterator<Item = &'a AbiType> {
        self.filter_map(|(_, t)| t.as_ref())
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
            Own(_) => 17,
            Borrow(_) => 18,
        };
        self.0.push(tag);
        match ty {
            List(t) | Option(t) => self.ty(t),
            Result(ok, err) => {
                self.opt_ty(ok.as_deref());
                self.opt_ty(err.as_deref());
            }
            Named(i) | Own(i) | Borrow(i) => self.u32(*i),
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
            17 => Own(self.u32()?),
            18 => Borrow(self.u32()?),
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
}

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
        let checked = checker.check_program(&block);
        checker.allow_host = false;
        checked.map_err(|e| match what {
            "" => format!("type error: {e}"),
            what => format!("type error in {what}: {e}\n{text}"),
        })?;
        blocks.push(block);
    }
    for (_, name) in desc.exported_resources() {
        let ok = checker.type_info(name).is_some_and(|info| info.class);
        if !ok {
            return Err(format!(
                "the world exports the resource {name}, so the file needs a class or resource {name}"
            ));
        }
    }
    for func in &desc.exports {
        let want = Scheme::mono(desc.fn_type(func));
        let name = func.squire_name(desc);
        let defined = checker.globals().get(name.as_str());
        let ok = defined.is_some_and(|g| {
            g.kind == Kind::Fn
                && checker.zonk(&g.scheme.ty) == want.ty
                && g.scheme.params.is_empty()
                && g.static_fn == matches!(func.kind, FuncKind::Constructor(_) | FuncKind::Static(_))
        });
        if !ok {
            let found = match defined {
                Some(g) => format!(", not {}", g.scheme),
                None => String::new(),
            };
            let what = match func.kind {
                FuncKind::Method(_) => format!("a method fn {name}(self, ...)"),
                FuncKind::Constructor(_) | FuncKind::Static(_) => format!("a static function fn {name}(...)"),
                _ => format!("a function {name}"),
            };
            return Err(format!(
                "the world exports {name}, so the file needs {what} : {want}{found}"
            ));
        }
        // What the world moves in, the function takes (`own`); what it
        // lends, it borrows.
        let owns = &defined.expect("checked").owns;
        for (i, param) in func.params.iter().enumerate() {
            let ty = desc.squire_type(param);
            let moves = !matches!(param, AbiType::Borrow(_)) && checker.affine(&ty);
            let own = owns.get(i).copied().unwrap_or(false);
            if moves != own {
                let n = i + 1;
                return Err(match moves {
                    true => format!("the world gives {name} its parameter {n} for good: mark it own"),
                    false => format!("the world lends {name} its parameter {n}: it cannot be own"),
                });
            }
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
        let exports = desc
            .exports
            .iter()
            .map(|f| (Rc::from(f.squire_name(desc).as_str()), lent_imported(desc, f)))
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
        let (name, lent) = self.exports.get(index).ok_or("no such export")?.clone();
        let f = self
            .interp
            .globals
            .get(&name)
            .cloned()
            .ok_or_else(|| format!("{name} has no value"))?;
        self.interp.start();
        // Imported resources lent to the call: their handles drop after.
        let temps: Vec<Value> = args
            .iter()
            .zip(&lent)
            .filter(|(_, lent)| **lent)
            .map(|(arg, _)| arg.clone())
            .collect();
        let called = self
            .interp
            .call(&f, args)
            .and_then(|value| self.interp.drop_all(temps).map(|()| value));
        let value = match called {
            Ok(value) => value,
            Err(Flow::Error(e)) => return Err(format!("{name}: {}", e.report(true))),
            Err(_) => return Err(format!("{name}: break or continue outside a loop")),
        };
        // Globals the call gave new values drop what they held.
        self.interp.finish().map_err(|e| format!("{name}: {e}"))?;
        Ok(value)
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
                result: None,
                kind: FuncKind::Free,
            }],
            exports: vec![
                Func {
                    interface: Some("todos".into()),
                    name: "add".into(),
                    params: vec![AbiType::String],
                    result: Some(item.clone()),
                    kind: FuncKind::Free,
                },
                Func {
                    interface: Some("todos".into()),
                    name: "all".into(),
                    params: vec![],
                    result: Some(AbiType::List(Box::new(item))),
                    kind: FuncKind::Free,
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
