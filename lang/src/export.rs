//! A service's exports, defined in Squire: the file starts with a
//! `package` line, marks the types in its contract `export`, and defines
//! each interface it offers, with its code, in an `export interface`
//! block. The build generates the WIT package from them ([`wit`]), so
//! components in any language can import it.
//!
//! ```text
//! package squire:todo@0.1.0
//!
//! /// One thing to do.
//! export record Item { id: U32, text: Str, done: Bool }
//!
//! /// A to-do list, kept in memory.
//! export interface Todos {
//!     /// Add `text` to the list.
//!     fn add(text: Str) -> Result<Item, Str> { ... }
//! }
//! ```
//!
//! [`rewrite`] takes the exports out of the file before the parser sees
//! it, as code the language already knows: `export` goes, an interface
//! becomes a type of its name (`record Todos {}`) and its functions
//! static functions of that type (`fn Todos.add`), so the file calls them
//! as its clients do, `Todos.add(text)`. Line numbers stay the same.

use crate::ast::{Block, FnDef, StmtKind, TypeBody, TypeDef, TypeExpr};
use crate::lexer::{Tok, lex};
use crate::module::Package;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::rc::Rc;

/// What a service file exports, and the doc comments on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Exports {
    /// The interfaces, in the file's order.
    pub interfaces: Vec<Interface>,
    /// The exported types' names, in the file's order.
    pub types: Vec<String>,
    /// Each `///` comment's text, by the line of what it documents.
    docs: HashMap<u32, String>,
    /// The line of each exported record's field and enum's case.
    members: HashMap<(String, String), u32>,
    /// The line of each exported type and interface.
    lines: HashMap<String, u32>,
}

/// An exported interface: its Squire name (`Todos`) and its functions'
/// names (`add`), in the file's order, with their lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Interface {
    pub name: String,
    pub fns: Vec<(String, u32)>,
}

/// The `///` comment just above line `line` of `source`, without the
/// slashes.
fn doc_above(lines: &[&str], line: u32) -> Option<String> {
    let mut doc = Vec::new();
    let mut at = line as usize - 1;
    while at > 0 {
        let text = lines[at - 1].trim();
        let Some(rest) = text.strip_prefix("///") else {
            break;
        };
        doc.push(rest.strip_prefix(' ').unwrap_or(rest).trim_end());
        at -= 1;
    }
    doc.reverse();
    (!doc.is_empty()).then(|| doc.join("\n"))
}

/// Take a service file's exports out of `body` (the file, its header
/// lines blanked): see the module's documentation.
pub fn rewrite(body: &str) -> Result<(String, Exports), String> {
    let tokens = lex(body).map_err(|e| format!("syntax error: {e}"))?;
    let lines: Vec<&str> = body.lines().collect();
    let mut exports = Exports::default();
    // Byte ranges of `body` to replace, in order.
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let err = |line: u32, message: &str| Err(format!("syntax error: line {line}: {message}"));
    let doc = |exports: &mut Exports, line: u32| {
        if let Some(text) = doc_above(&lines, line) {
            exports.docs.insert(line, text);
        }
    };
    let mut depth = 0;
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].tok {
            Tok::LBrace => depth += 1,
            Tok::RBrace => depth -= 1,
            Tok::Export if depth != 0 => {
                return err(
                    tokens[i].line,
                    "export goes before a top-level record, enum or interface",
                );
            }
            Tok::Export => {
                let line = tokens[i].line;
                let name = match tokens.get(i + 2).map(|t| &t.tok) {
                    Some(Tok::Ident(name)) => name.to_string(),
                    _ => {
                        return err(
                            line,
                            "export what? export record Name, export enum Name or export interface Name",
                        );
                    }
                };
                if exports.lines.insert(name.clone(), line).is_some() {
                    return err(line, &format!("{name} is exported twice"));
                }
                doc(&mut exports, line);
                match &tokens[i + 1].tok {
                    Tok::Record | Tok::Enum => {
                        let record = tokens[i + 1].tok == Tok::Record;
                        edits.push((tokens[i].pos, tokens[i + 1].pos, String::new()));
                        exports.types.push(name.clone());
                        // Its fields' or cases' lines, for their docs.
                        let mut j = i + 3;
                        if tokens.get(j).map(|t| &t.tok) != Some(&Tok::LBrace) {
                            i += 1;
                            continue;
                        }
                        let mut inner = 0;
                        j += 1;
                        while j < tokens.len() {
                            match &tokens[j].tok {
                                Tok::LBrace | Tok::LParen => inner += 1,
                                Tok::RParen => inner -= 1,
                                Tok::RBrace if inner == 0 => break,
                                Tok::RBrace => inner -= 1,
                                Tok::Ident(member) if inner == 0 => {
                                    let next = tokens.get(j + 1).map(|t| &t.tok);
                                    let is_member = match record {
                                        true => next == Some(&Tok::Colon),
                                        false => matches!(
                                            tokens[j - 1].tok,
                                            Tok::LBrace | Tok::Comma | Tok::Newline
                                        ),
                                    };
                                    if is_member {
                                        exports
                                            .members
                                            .insert((name.clone(), member.to_string()), tokens[j].line);
                                        doc(&mut exports, tokens[j].line);
                                    }
                                }
                                _ => {}
                            }
                            j += 1;
                        }
                    }
                    Tok::Class | Tok::Resource => {
                        return err(
                            line,
                            "exporting a class or resource (a WIT resource) is not supported yet: export records and enums",
                        );
                    }
                    Tok::Ident(word) if &**word == "interface" => {
                        if !name.starts_with(|c: char| c.is_ascii_uppercase()) {
                            return err(
                                line,
                                &format!(
                                    "an interface is a type, so Capitalized: {}",
                                    crate::module::type_name(&name)
                                ),
                            );
                        }
                        let open = i + 3;
                        if tokens.get(open).map(|t| &t.tok) != Some(&Tok::LBrace) {
                            return err(line, &format!("expected {{ after export interface {name}"));
                        }
                        // `export interface Todos {` -> `record Todos {}`,
                        // keeping any line breaks in it.
                        let span = &body[tokens[i].pos..=tokens[open].pos];
                        let breaks = "\n".repeat(span.matches('\n').count());
                        edits.push((
                            tokens[i].pos,
                            tokens[open].pos + 1,
                            format!("record {name} {{}}{breaks}"),
                        ));
                        let mut interface = Interface {
                            name: name.clone(),
                            fns: Vec::new(),
                        };
                        let mut j = open + 1;
                        let mut inner = 0;
                        loop {
                            let Some(token) = tokens.get(j) else {
                                return err(line, &format!("export interface {name} has no closing }}"));
                            };
                            // Only what starts a line in the block itself
                            // matters: a function, or a mistake.
                            let starts =
                                matches!(tokens[j - 1].tok, Tok::Newline | Tok::Semi) || j == open + 1;
                            match &token.tok {
                                Tok::Newline => {}
                                Tok::RBrace if inner == 0 => {
                                    edits.push((token.pos, token.pos + 1, " ".into()));
                                    break;
                                }
                                Tok::LBrace | Tok::LParen | Tok::LBracket => inner += 1,
                                Tok::RBrace | Tok::RParen | Tok::RBracket => inner -= 1,
                                _ if inner != 0 || !starts => {}
                                Tok::Fn => match tokens.get(j + 1).map(|t| &t.tok) {
                                    Some(Tok::Ident(f))
                                        if tokens.get(j + 2).map(|t| &t.tok) != Some(&Tok::Dot) =>
                                    {
                                        if interface.fns.iter().any(|(g, _)| g == &**f) {
                                            return err(
                                                token.line,
                                                &format!("{name} has two functions named {f}"),
                                            );
                                        }
                                        interface.fns.push((f.to_string(), token.line));
                                        doc(&mut exports, token.line);
                                        edits.push((
                                            tokens[j + 1].pos,
                                            tokens[j + 1].pos,
                                            format!("{name}."),
                                        ));
                                    }
                                    _ => {
                                        return err(
                                            token.line,
                                            &format!(
                                                "a function of an interface is named plainly, like fn add(...), and called {name}.add(...)"
                                            ),
                                        );
                                    }
                                },
                                _ => {
                                    return err(
                                        token.line,
                                        &format!(
                                            "an interface holds only functions, like fn add(text: Str) -> Item {{ ... }}: put other code outside export interface {name}"
                                        ),
                                    );
                                }
                            }
                            j += 1;
                        }
                        exports.interfaces.push(interface);
                        // Past its closing brace.
                        i = j + 1;
                        continue;
                    }
                    _ => {
                        return err(
                            line,
                            "export what? export record Name, export enum Name or export interface Name",
                        );
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    let mut out = body.to_string();
    for (start, end, text) in edits.into_iter().rev() {
        out.replace_range(start..end, &text);
    }
    Ok((out, exports))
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

/// The file's exports, read from its parsed code (with [`rewrite`]'s
/// changes) for [`wit`].
struct Contract<'a> {
    exports: &'a Exports,
    types: HashMap<&'a str, &'a TypeDef>,
    fns: HashMap<&'a str, &'a FnDef>,
    /// Every type the file defines, exported or not.
    defined: BTreeSet<&'a str>,
}

impl<'a> Contract<'a> {
    fn new(exports: &'a Exports, program: &'a Block) -> Contract<'a> {
        let mut types = HashMap::new();
        let mut fns = HashMap::new();
        let mut defined = BTreeSet::new();
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Type(def) => {
                    defined.insert(&*def.name);
                    if exports.types.iter().any(|t| *t == *def.name) {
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
        Contract {
            exports,
            types,
            fns,
            defined,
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
            TypeExpr::Fn(params, ret) => {
                params.iter().for_each(|p| self.named(p, out));
                if let Some(ret) = ret {
                    self.named(ret, out);
                }
            }
            TypeExpr::Tuple(parts) => parts.iter().for_each(|p| self.named(p, out)),
        }
    }

    /// The types each exported type's fields or cases hold.
    fn holds(&self, def: &TypeDef) -> Vec<String> {
        let mut out = Vec::new();
        match &def.body {
            TypeBody::Record(fields) => fields.iter().for_each(|(_, t)| self.named(t, &mut out)),
            TypeBody::Enum(cases) => cases.iter().flatten_types().for_each(|t| self.named(t, &mut out)),
            TypeBody::Class(_) | TypeBody::Resource(_) => {}
        }
        out
    }

    /// `ty` in WIT, for what `context` says.
    fn wit_type(&self, ty: &TypeExpr, context: &str) -> Result<String, String> {
        let wrong = |why: &str| Err(format!("{context}: {why}"));
        match ty {
            TypeExpr::Fn(..) => wrong("a function value cannot cross a component boundary"),
            TypeExpr::Tuple(_) => wrong("a tuple cannot cross a component boundary yet: use a record"),
            TypeExpr::Named(name, args) => {
                let arg = |i: usize| -> Result<String, String> {
                    match args.get(i) {
                        Some(TypeExpr::Named(n, a)) if &**n == "Nil" && a.is_empty() => Ok("_".into()),
                        Some(t) => self.wit_type(t, context),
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
                        let item = self.wit_type(&args[0], context)?;
                        format!("list<{item}>")
                    }
                    ("Option", 1) => {
                        let item = self.wit_type(&args[0], context)?;
                        format!("option<{item}>")
                    }
                    ("Result", 2) => match (arg(0)?.as_str(), arg(1)?.as_str()) {
                        ("_", "_") => "result".into(),
                        (ok, "_") => format!("result<{ok}>"),
                        (ok, err) => format!("result<{ok}, {err}>"),
                    },
                    (name, 0) if self.types.contains_key(name) => wit_name(name)?,
                    (name, 0) if self.defined.contains(name) => {
                        return wrong(&format!(
                            "{name} is part of the contract, so the file must export it: export record {name} (or export enum {name})"
                        ));
                    }
                    (name, _) => return wrong(&format!("{name} is not a type a component can pass")),
                })
            }
        }
    }

    /// The doc comment at `line`, as WIT lines indented by `indent`.
    fn doc(&self, out: &mut String, line: Option<u32>, indent: &str) {
        if let Some(text) = line.and_then(|l| self.exports.docs.get(&l)) {
            for line in text.lines() {
                match line.is_empty() {
                    true => _ = writeln!(out, "{indent}///"),
                    false => _ = writeln!(out, "{indent}/// {line}"),
                }
            }
        }
    }

    /// An exported type's WIT definition.
    fn type_def(&self, out: &mut String, name: &str, indent: &str) -> Result<(), String> {
        let def = self.types[name];
        self.doc(out, self.exports.lines.get(name).copied(), indent);
        let member = |m: &str| {
            self.exports
                .members
                .get(&(name.to_string(), m.to_string()))
                .copied()
        };
        let inner = format!("{indent}  ");
        match &def.body {
            TypeBody::Record(fields) => {
                if fields.is_empty() {
                    return Err(format!("export record {name}: a WIT record needs a field"));
                }
                _ = writeln!(out, "{indent}record {} {{", wit_name(name)?);
                for (field, ty) in fields {
                    self.doc(out, member(field), &inner);
                    let ty = self.wit_type(ty, &format!("{name}.{field}"))?;
                    _ = writeln!(out, "{inner}{}: {ty},", wit_name(field)?);
                }
            }
            TypeBody::Enum(cases) => {
                let plain = cases.iter().all(|(_, t)| t.is_none());
                let kind = if plain { "enum" } else { "variant" };
                _ = writeln!(out, "{indent}{kind} {} {{", wit_name(name)?);
                for (case, ty) in cases {
                    self.doc(out, member(case), &inner);
                    match ty {
                        Some(ty) => {
                            let ty = self.wit_type(ty, &format!("{name}.{case}"))?;
                            _ = writeln!(out, "{inner}{}({ty}),", wit_name(case)?);
                        }
                        None => _ = writeln!(out, "{inner}{},", wit_name(case)?),
                    }
                }
            }
            TypeBody::Class(_) | TypeBody::Resource(_) => {
                return Err(format!(
                    "{name}: exporting a class or resource is not supported yet"
                ));
            }
        }
        _ = writeln!(out, "{indent}}}");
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
        let at = |why: String| format!("line {line}: {full}: {why}");
        if !def.generics.is_empty() {
            return Err(at("an exported function cannot be generic".into()));
        }
        let mut params = Vec::new();
        for p in &def.params {
            if p.own {
                return Err(at("an exported function takes no resources yet".into()));
            }
            let Some(ty) = &p.ty else {
                return Err(at(format!(
                    "give {} its type: the contract says what each parameter is",
                    p.name
                )));
            };
            let ty = self.wit_type(ty, &format!("line {line}: {full}'s {}", p.name))?;
            params.push(format!("{}: {ty}", wit_name(&p.name)?));
        }
        let result = match &def.ret {
            None => String::new(),
            Some(TypeExpr::Named(n, a)) if &**n == "Nil" && a.is_empty() => String::new(),
            Some(ty) => format!(
                " -> {}",
                self.wit_type(ty, &format!("line {line}: {full}'s result"))?
            ),
        };
        self.doc(out, Some(line), "  ");
        let kind = if suspends { "async func" } else { "func" };
        _ = writeln!(
            out,
            "  {}: {kind}({}){result};",
            wit_name(name)?,
            params.join(", ")
        );
        Ok(())
    }
}

/// Iterate the types an enum's cases hold.
trait CaseTypes<'a> {
    fn flatten_types(self) -> impl Iterator<Item = &'a TypeExpr>;
}

impl<'a, I: Iterator<Item = &'a (Rc<str>, Option<TypeExpr>)>> CaseTypes<'a> for I {
    fn flatten_types(self) -> impl Iterator<Item = &'a TypeExpr> {
        self.filter_map(|(_, t)| t.as_ref())
    }
}

/// The WIT package of a service's exports: `package` is its line,
/// `program` the file parsed after [`rewrite`], `suspends` whether the
/// function of this global name (`Todos.add`) can suspend, and `source`
/// the file's path, for the header. A type used by one interface goes in
/// it; one used by several, in an interface `types` they `use`.
pub fn wit(
    package: &Package,
    exports: &Exports,
    program: &Block,
    suspends: &dyn Fn(&str) -> bool,
    source: &str,
) -> Result<String, String> {
    if exports.interfaces.is_empty() {
        return Err(format!(
            "line {}: package {package} exports no interface: define one, like export interface Todos {{ fn add(text: Str) -> Item {{ ... }} }}",
            package.line
        ));
    }
    let contract = Contract::new(exports, program);
    // Each exported type and the interfaces that use it, directly or by
    // way of another type.
    let mut users: HashMap<String, BTreeSet<usize>> = HashMap::new();
    for (index, iface) in exports.interfaces.iter().enumerate() {
        let mut pending = Vec::new();
        for (f, _) in &iface.fns {
            if let Some(def) = contract.fns.get(format!("{}.{f}", iface.name).as_str()) {
                for p in &def.params {
                    if let Some(t) = &p.ty {
                        contract.named(t, &mut pending);
                    }
                }
                if let Some(t) = &def.ret {
                    contract.named(t, &mut pending);
                }
            }
        }
        while let Some(ty) = pending.pop() {
            if users.entry(ty.clone()).or_default().insert(index) {
                pending.extend(contract.holds(contract.types[ty.as_str()]));
            }
        }
    }
    for ty in &exports.types {
        if !users.contains_key(ty) {
            return Err(format!(
                "line {}: {ty} is exported but no interface's functions use it: take out export",
                exports.lines[ty]
            ));
        }
    }
    let shared: Vec<&String> = exports.types.iter().filter(|t| users[*t].len() > 1).collect();
    let mut out = format!(
        "{GENERATED} {source} by squire-mkimage (squire-mkimage wit). Do not edit:\n// change {source} and run it again.\npackage {package};\n"
    );
    if !shared.is_empty() {
        if exports.interfaces.iter().any(|i| i.name == "Types") {
            return Err(
                "an interface named Types takes the name the shared types go in: name it something else"
                    .into(),
            );
        }
        out.push_str("\n/// The types more than one interface uses.\ninterface types {\n");
        for (i, ty) in shared.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            contract.type_def(&mut out, ty, "  ")?;
        }
        out.push_str("}\n");
    }
    for (index, iface) in exports.interfaces.iter().enumerate() {
        out.push('\n');
        contract.doc(&mut out, exports.lines.get(&iface.name).copied(), "");
        _ = writeln!(out, "interface {} {{", wit_name(&iface.name)?);
        let uses: Vec<String> = shared
            .iter()
            .filter(|t| users[**t].contains(&index))
            .map(|t| wit_name(t))
            .collect::<Result<_, _>>()?;
        let mut first = true;
        if !uses.is_empty() {
            _ = writeln!(out, "  use types.{{{}}};", uses.join(", "));
            first = false;
        }
        for ty in &exports.types {
            if users[ty].len() == 1 && users[ty].contains(&index) {
                if !first {
                    out.push('\n');
                }
                contract.type_def(&mut out, ty, "  ")?;
                first = false;
            }
        }
        if iface.fns.is_empty() {
            return Err(format!("export interface {} has no functions", iface.name));
        }
        // WIT names an interface's types and functions alike.
        for (f, line) in &iface.fns {
            let clash = exports
                .types
                .iter()
                .find(|t| users[*t].contains(&index) && wit_name(t).ok() == wit_name(f).ok());
            if let Some(ty) = clash {
                return Err(format!(
                    "line {line}: {}.{f} and the type {ty} would have the same WIT name, {}: rename one",
                    iface.name,
                    wit_name(f)?
                ));
            }
        }
        for (f, line) in &iface.fns {
            if !first {
                out.push('\n');
            }
            first = false;
            contract.func(
                &mut out,
                &iface.name,
                f,
                *line,
                suspends(&format!("{}.{f}", iface.name)),
            )?;
        }
        out.push_str("}\n");
    }
    Ok(out)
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
