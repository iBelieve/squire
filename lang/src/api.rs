//! What a file or a package offers other code: its signatures, with their
//! doc comments, and without the code behind them. `squire api` prints it,
//! so that a person or an agent can use a package without reading it all.
//!
//! What that is depends on what is asked about:
//!
//! - a library: what its `lib.sq` offers, wherever it is defined;
//! - a package that builds to a component: the interfaces it provides, and
//!   what each of its modules marks `pub`, for its other files;
//! - one module of a package: what it marks `pub`;
//! - a file on its own: the interfaces it provides, or if it provides none,
//!   all it defines, as nothing in it is marked;
//! - an interface, `squire:net/Egress`: its types and functions as a file that
//!   uses it calls them ([`crate::wit::api`]);
//! - a WIT package, `squire:net`: the `use` line of each interface it has.
//!
//! Signatures are the source's own text, up to a function's body, so they
//! have all that is written there: names, defaults, `own`, bounds. With the
//! checker that checked the code, each function also says what nobody writes
//! down: whether it is pure (`lang/parser/purity.sq`), and whether it suspends.

use crate::ast::{Block, Stmt, StmtKind, TraitDef, TypeBody};
use crate::check::{Checker, Purity};
use crate::diag::json_str;
use crate::export::{Interface, Kind};
use crate::lexer::{Pos, Tok, lex};
use crate::module::{Header, Use};
use crate::package::{AllFaked, Source, Wrong};
use crate::types::Ty;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// What a file or a package offers.
#[derive(Debug)]
pub struct Api {
    /// `library`, `component`, `module`, `file`, `interface` or `package`.
    pub kind: &'static str,
    /// Its name and version, if it has them: `squire:http@0.1.0`.
    pub package: Option<String>,
    /// The comment its file starts with.
    pub about: String,
    /// The world it is of, if it names one.
    pub world: Option<String>,
    /// Each interface it uses, as a `use` line of its own.
    pub uses: Vec<String>,
    pub items: Vec<Item>,
}

/// Something that other code can use.
#[derive(Debug)]
pub struct Item {
    /// `fn`, `let`, `var`, `record`, `class`, `resource`, `enum`, `type`, `trait`,
    /// `impl`, `provide`, `interface` or `use`.
    pub kind: &'static str,
    /// Its name, as other code writes it: `Url.parse`.
    pub name: String,
    /// The text of its doc comment.
    pub doc: String,
    /// What the source says of it, without the code of its functions. For a
    /// block, its first line.
    pub signature: String,
    /// Where it is.
    pub file: String,
    pub line: u32,
    /// What the checker found, of a function.
    pub facts: Option<Facts>,
    /// What is in a `provide` or `interface` block.
    pub items: Vec<Item>,
}

/// What a function does that its source does not say.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Facts {
    /// `pure`, `not pure` or `pure if its arguments are`; none for a
    /// function of an `interface`, whose code is somewhere else.
    pub purity: Option<&'static str>,
    /// Whether a call of it needs `await`, or, if it makes an Iter, a loop
    /// over that.
    pub suspends: bool,
    pub makes_iter: bool,
}

impl Facts {
    /// What is worth a comment after the signature: not that a function is
    /// impure, which most are.
    fn comment(&self) -> String {
        // An `interface` says itself what suspends: `async fn`.
        let Some(purity) = self.purity else {
            return String::new();
        };
        let mut notes = Vec::new();
        if purity != Purity::NOT {
            notes.push(purity);
        }
        match (self.suspends, self.makes_iter) {
            (true, false) => notes.push("suspends"),
            (true, true) => notes.push("its items suspend"),
            _ => {}
        }
        match notes.is_empty() {
            true => String::new(),
            false => format!(" // {}", notes.join(", ")),
        }
    }
}

/// What `source` offers, or only its file `module`, by its path. With the
/// `checker` that checked it, functions have their [`Facts`].
pub fn of(source: &Source, module: Option<&str>, checker: Option<&Checker>) -> Result<Api, Wrong> {
    let (read, code) = source.read(&HashSet::new())?;
    let mut writer = Writer {
        source,
        lines: read.text.lines().collect(),
        checker,
    };
    // The root's own path, unless another file is asked about.
    let path = module.unwrap_or(source.path());
    let (kind, items) = match module {
        Some(path) => ("module", writer.module(&code, path)),
        None if source.is_library() => ("library", writer.library(&code, &read.faked)),
        None => {
            let blocks = read.exports.iter().flat_map(|exports| &exports.interfaces);
            let mut items: Vec<Item> = blocks.map(|block| writer.block(&code, block)).collect();
            let alone = source.manifest().is_none();
            if alone && items.is_empty() {
                items = writer.all(&code);
            }
            for path in source.own_files().skip(1) {
                items.extend(writer.module(&code, path));
            }
            (if alone { "file" } else { "component" }, items)
        }
    };
    let package = match (&read.header, source.manifest()) {
        (_, Some(manifest)) => Some(manifest.package.to_string()),
        (Header::Package(package, _), None) => Some(package.to_string()),
        _ => None,
    };
    // A module's `use` lines are for its code: they are the package's.
    let whole = module.is_none();
    Ok(Api {
        kind,
        package,
        about: writer.about(path),
        world: match &read.header {
            Header::World(world) if whole => Some(world.clone()),
            _ => None,
        },
        uses: (read.header.uses().iter())
            .filter(|_| whole)
            .flat_map(use_lines)
            .collect(),
        items,
    })
}

/// A `use` line for each interface of `one`.
pub(crate) fn use_lines(one: &Use) -> impl Iterator<Item = String> {
    one.interfaces.iter().map(|(name, alias)| {
        let mut line = String::from(match (one.optional, one.every) {
            (true, _) => "use optional ",
            (_, true) => "use every ",
            _ => "use ",
        });
        line.push_str(&interface(one, name, alias.as_deref()));
        if let Some(id) = &one.external_id {
            line.push_str(&format!(" for {}", json_str(id)));
        }
        line
    })
}

/// `squire:todo/Todos@0.1 as Tasks`.
fn interface(one: &Use, name: &str, alias: Option<&str>) -> String {
    let mut text = one.path(name);
    if let Some(version) = &one.version {
        text.push_str(&format!("@{version}"));
    }
    if let Some(alias) = alias {
        text.push_str(&format!(" as {alias}"));
    }
    text
}

/// Makes the [`Item`]s of a source.
struct Writer<'a> {
    source: &'a Source,
    /// Every file's text, by line.
    lines: Vec<&'a str>,
    checker: Option<&'a Checker>,
}

impl Writer<'_> {
    /// What a library's root offers: each type with its methods and impls.
    fn library(&mut self, code: &Block, read: &AllFaked) -> Vec<Item> {
        let root = self.source.path();
        let own = code.stmts.iter().filter(|s| s.public);
        let own = own.filter(|s| self.source.place_line(s.pos.line).0 == root);
        let own = own.filter_map(|s| Some((own_name(s)?.into(), defined(s)?.clone())));
        let mut offered = read.passed_on.clone();
        offered.extend(own.filter(|(_, global)| owner(global).is_none()));

        let shown: HashSet<&str> = offered.iter().map(|(_, global)| &**global).collect();
        let theirs: HashSet<&str> = code.stmts.iter().filter_map(|s| Some(&**defined(s)?)).collect();
        let hidden = |name: &str| theirs.contains(name) && !shown.contains(name);
        let mut items = Vec::new();
        for (name, global) in &offered {
            for stmt in &code.stmts {
                match &stmt.kind {
                    StmtKind::Impl(def) => {
                        // Next to its type, or to its trait if the type is
                        // not the library's.
                        let beside = match shown.contains(&*def.target) {
                            true => &def.target,
                            false => &def.trait_name,
                        };
                        if beside != global || hidden(&def.target) || hidden(&def.trait_name) {
                            continue;
                        }
                    }
                    _ => {
                        let Some(defined) = defined(stmt).filter(|_| stmt.public) else {
                            continue;
                        };
                        if defined != global && owner(defined) != Some(global) {
                            continue;
                        }
                    }
                }
                if let Some(mut item) = self.item(stmt) {
                    // As the library calls it, if not as its module does.
                    let own = crate::package::own_name(global);
                    if own != &**name {
                        let note = match defined(stmt) {
                            Some(_) => {
                                item.name = format!("{name}{}", &item.name[own.len()..]);
                                format!("Here it is called `{}`.", item.name)
                            }
                            None => format!("Here `{own}` is called `{name}`."),
                        };
                        item.doc = match item.doc.is_empty() {
                            true => note,
                            false => format!("{}\n\n{note}", item.doc),
                        };
                    }
                    items.push(item);
                }
            }
        }
        items
    }

    /// What the file `path` marks `pub`, and the impls of or for that.
    fn module(&mut self, code: &Block, path: &str) -> Vec<Item> {
        let private: HashSet<&str> = (code.stmts.iter())
            .filter(|s| !s.public)
            .filter_map(|s| Some(&**defined(s)?))
            .collect();
        let mut stmts: Vec<&Stmt> = (code.stmts.iter())
            .filter(|s| self.source.place_line(s.pos.line).0 == path)
            .filter(|s| match &s.kind {
                StmtKind::Impl(def) => !private.contains(&*def.target) && !private.contains(&*def.trait_name),
                _ => s.public,
            })
            .collect();
        // A program has every module's lets before the rest.
        stmts.sort_by_key(|s| s.pos);
        stmts.into_iter().filter_map(|s| self.item(s)).collect()
    }

    /// All that a file on its own defines.
    fn all(&mut self, code: &Block) -> Vec<Item> {
        let mut items = Vec::new();
        for stmt in &code.stmts {
            match &stmt.kind {
                StmtKind::Unpack(pattern, _) => {
                    let names = pattern.names();
                    items.extend(names.into_iter().map(|name| self.unpacked(stmt, name)));
                }
                _ => items.extend(self.item(stmt)),
            }
        }
        items
    }

    /// A `provide` or `interface` block.
    fn block(&mut self, code: &Block, block: &Interface) -> Item {
        let (kind, name) = match &block.kind {
            Kind::Contract => ("interface", block.name.clone()),
            Kind::Provide => ("provide", block.name.clone()),
            Kind::Serves(one) => {
                let (name, alias) = &one.interfaces[0];
                ("provide", interface(one, name, alias.as_deref()))
            }
        };
        let stmts: HashMap<&str, &Stmt> = (code.stmts.iter())
            .filter_map(|s| Some((&**defined(s)?, s)))
            .collect();
        let fns = block.fns.iter().map(|(f, _)| format!("{}.{f}", block.name));
        let methods = block.methods.iter().map(|(of, f, _)| format!("{of}.{f}"));
        let names = block.types.iter().map(|(name, _)| name.clone());
        let names = names.chain(fns).chain(methods);
        let mut inside: Vec<&Stmt> = names.filter_map(|name| stmts.get(&*name).copied()).collect();
        inside.sort_by_key(|s| s.pos);
        let (file, line) = self.source.place_line(block.line);
        Item {
            kind,
            signature: format!("{kind} {name}"),
            name: block.name.clone(),
            doc: self.doc(block.line),
            file: file.into(),
            line,
            facts: None,
            items: inside
                .into_iter()
                .filter_map(|stmt| {
                    let mut item = self.item(stmt)?;
                    // A contract has no code, so it says all that is known.
                    if block.kind == Kind::Contract && item.kind == "fn" {
                        let suspends = block
                            .waits
                            .iter()
                            .any(|name| **name == **defined(stmt).expect("named"));
                        if suspends {
                            item.signature.insert_str(0, "async ");
                        }
                        item.facts = item.facts.map(|facts| Facts {
                            purity: None,
                            suspends,
                            ..facts
                        });
                    }
                    Some(item)
                })
                .collect(),
        }
    }

    /// What `stmt` defines, unless it defines nothing with a name.
    fn item(&mut self, stmt: &Stmt) -> Option<Item> {
        let (kind, text) = match &stmt.kind {
            StmtKind::Fn(def) if def.layout || def.is_check() => return None,
            StmtKind::Fn(def) => ("fn", self.dedented(def.pos, signature(&def.source))),
            StmtKind::Type(def) => {
                let kind = match def.body {
                    TypeBody::Record(_) => "record",
                    TypeBody::Class(_) => "class",
                    TypeBody::Resource(_) => "resource",
                    TypeBody::Enum(_) => "enum",
                    TypeBody::Refined(_) => "type",
                };
                (kind, self.dedented(def.pos, &def.source))
            }
            StmtKind::Trait(def) => ("trait", self.dedented(def.pos, &without_defaults(def))),
            StmtKind::Impl(def) => ("impl", self.dedented(def.pos, header(&def.source))),
            StmtKind::Let(name, _, _, mutable) if &**name != "_" => {
                let kind = match (stmt.comptime, mutable.0) {
                    (true, _) => "const",
                    (false, true) => "var",
                    (false, false) => "let",
                };
                (kind, self.variable(stmt, name))
            }
            _ => return None,
        };
        let name = match &stmt.kind {
            // As it is written, without `impl`: it has no name.
            StmtKind::Impl(_) => text.trim_start_matches("impl").trim_start().to_string(),
            _ => own_name(stmt)?.to_string(),
        };
        let (file, line) = self.source.place_line(stmt.pos.line);
        Some(Item {
            kind,
            name,
            doc: self.doc(stmt.pos.line),
            // A variable's text is its whole line.
            signature: match stmt.public && !text.starts_with("pub ") {
                true => format!("pub {text}"),
                false => text,
            },
            file: file.into(),
            line,
            facts: match &stmt.kind {
                StmtKind::Fn(def) => self.facts(def.name.as_ref()?),
                _ => None,
            },
            items: Vec::new(),
        })
    }

    /// The variable `name`, which `stmt` takes out of a tuple or a record.
    fn unpacked(&self, stmt: &Stmt, name: &Rc<str>) -> Item {
        let (file, line) = self.source.place_line(stmt.pos.line);
        Item {
            kind: "let",
            name: name.to_string(),
            doc: self.doc(stmt.pos.line),
            signature: self.typed(format!("let {name}"), name),
            file: file.into(),
            line,
            facts: None,
            items: Vec::new(),
        }
    }

    fn facts(&mut self, name: &Rc<str>) -> Option<Facts> {
        let checker = self.checker?;
        let scheme = &checker.globals().get(name)?.scheme;
        // The programs that use a library implement its traits too, so what
        // a trait's methods do is not known here.
        let mut bounds = scheme.bounds.iter().flat_map(|traits| traits.iter());
        let open = self.source.is_library() && bounds.any(|name| checker.traits().contains_key(name));
        let purity = match checker.purity(name) {
            Purity::Pure if open => Purity::IfPassed,
            purity => purity,
        };
        Some(Facts {
            purity: Some(purity.brief()),
            suspends: scheme.suspends(),
            makes_iter: matches!(&scheme.ty, Ty::Fn(_, ret, _) if matches!(**ret, Ty::Iter(..))),
        })
    }

    /// The line that defines the variable `name`. If its value takes more
    /// lines, its type says enough.
    fn variable(&self, stmt: &Stmt, name: &Rc<str>) -> String {
        let (first, last) = (stmt.pos.line as usize - 1, stmt.end as usize);
        if first + 1 == last {
            return self.lines[first].trim().into();
        }
        let text = self.lines[first..last].join("\n");
        let text = text.trim_start();
        let tokens = lex(text).unwrap_or_default();
        let equals = tokens.iter().find(|t| t.tok == Tok::Assign);
        let start = text[..equals.map_or(text.len(), |t| t.pos)].trim_end();
        match tokens.iter().any(|t| t.tok == Tok::Colon && t.pos < start.len()) {
            true => self.dedented(stmt.pos, start),
            false => self.typed(start.into(), name),
        }
    }

    /// `start`, which defines the variable `name`, with its type if that is
    /// known.
    fn typed(&self, start: String, name: &Rc<str>) -> String {
        match self.checker.and_then(|c| c.globals().get(name)) {
            Some(global) => format!("{start}: {}", as_written(&global.scheme.to_string())),
            None => start,
        }
    }

    /// `text`, which starts at `pos`, with its later lines as far left as if
    /// its first one had no indentation.
    fn dedented(&self, pos: Pos, text: &str) -> String {
        let first = self.lines[pos.line as usize - 1];
        let by = first.len() - first.trim_start().len();
        let mut lines = text.lines();
        let mut out = lines.next().unwrap_or_default().to_string();
        for line in lines {
            let blank = line.len() - line.trim_start().len();
            out.push('\n');
            out.push_str(&line[blank.min(by)..]);
        }
        out
    }

    /// The doc comment that ends above `line`.
    fn doc(&self, line: u32) -> String {
        let above = self.lines[..line as usize - 1].iter().rev();
        let mut doc: Vec<&str> = above.map_while(|l| l.trim_start().strip_prefix("///")).collect();
        doc.reverse();
        uncommented(&doc)
    }

    /// The comment that the file `path` starts with.
    fn about(&self, path: &str) -> String {
        let of_file = |line: &usize| self.source.place_line(*line as u32 + 1).0 == path;
        let start = (0..self.lines.len()).find(of_file).unwrap_or_default();
        let lines = self.lines[start..].iter();
        let about: Vec<&str> = lines
            .take_while(|l| !l.starts_with("///"))
            .map_while(|l| l.strip_prefix("//"))
            .collect();
        uncommented(&about)
    }
}

/// The text of comment lines, given without their slashes.
fn uncommented(lines: &[&str]) -> String {
    let lines: Vec<&str> = lines.iter().map(|l| l.strip_prefix(' ').unwrap_or(l)).collect();
    lines.join("\n")
}

/// The name in the whole program of what `stmt` defines: `url/Url.parse`.
fn defined(stmt: &Stmt) -> Option<&Rc<str>> {
    match &stmt.kind {
        StmtKind::Fn(def) => def.name.as_ref(),
        StmtKind::Type(def) => Some(&def.name),
        StmtKind::Trait(def) => Some(&def.name),
        StmtKind::Let(name, ..) => Some(name),
        _ => None,
    }
}

/// The name of what `stmt` defines, as its file has it: `Url.parse`.
fn own_name(stmt: &Stmt) -> Option<&str> {
    defined(stmt).map(|name| crate::package::own_name(name))
}

/// The type `ty`, whose names are those of the whole program, with the names
/// that its files have: `List<Url>` for `List<url/Url>`.
fn as_written(ty: &str) -> String {
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '/');
    let words = ty.split_inclusive(|c| !in_name(c));
    words.map(crate::package::own_name).collect()
}

/// The type that the function `name` is one of.
fn owner(name: &str) -> Option<&str> {
    Some(name.rsplit_once('.')?.0)
}

/// A function's source without its body, for one that has a body: the last
/// thing in braces.
fn signature(source: &str) -> &str {
    let tokens = lex(source).unwrap_or_default();
    let mut depth = 0;
    let code = tokens
        .iter()
        .rev()
        .filter(|t| !matches!(t.tok, Tok::Newline | Tok::Eof));
    for token in code {
        match token.tok {
            Tok::RBrace => depth += 1,
            Tok::LBrace => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            // Without a body, that is the last token.
            let body = token.tok == Tok::LBrace;
            return if body {
                source[..token.pos].trim_end()
            } else {
                source
            };
        }
    }
    source
}

/// An impl's source, up to its methods.
fn header(source: &str) -> &str {
    let tokens = lex(source).unwrap_or_default();
    let start = tokens.iter().find(|t| t.tok == Tok::LBrace);
    source[..start.map_or(source.len(), |t| t.pos)].trim_end()
}

/// A trait's source, with `{ ... }` for the code of its default methods.
fn without_defaults(def: &TraitDef) -> String {
    let (mut out, mut rest) = (String::new(), &*def.source);
    for method in def.methods.iter().filter(|m| m.default) {
        let whole = &*method.def.source;
        let Some((before, after)) = rest.split_once(whole) else {
            continue;
        };
        out.push_str(&format!("{before}{} {{ ... }}", signature(whole)));
        rest = after;
    }
    out + rest
}

impl Api {
    /// It as Squire code without the functions' bodies, for people and
    /// agents to read.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let alone = self.kind == "file";
        if let Some(package) = self.package.as_ref().filter(|_| !alone) {
            out.push_str(&match self.kind {
                "module" => format!("// a module of {package}\n"),
                "interface" => format!("// an interface of {package}\n"),
                kind => format!("// {kind} {package}\n"),
            });
        }
        if !self.about.is_empty() {
            if !out.is_empty() {
                out.push_str("//\n");
            }
            out.push_str(&commented("//", &self.about, ""));
        }
        // As a file on its own says it.
        if let Some(package) = self.package.as_ref().filter(|_| alone) {
            out.push_str(&format!("package {package}\n"));
        }
        let world = self.world.iter().map(|world| format!("world {world}"));
        for line in world.chain(self.uses.iter().cloned()) {
            out.push_str(&format!("{line}\n"));
        }
        let mut file = None;
        for item in &self.items {
            if !out.is_empty() {
                out.push('\n');
            }
            // Which file it is in, where there is more than one.
            if matches!(self.kind, "library" | "component") && file != Some(&item.file) {
                out.push_str(&format!("// {}\n\n", item.file));
                file = Some(&item.file);
            }
            item.write(&mut out, "");
        }
        out
    }

    /// It as one JSON object, for tools: `name` is what was asked about,
    /// and `errors` how many the code has (with any, no function says
    /// whether it is pure or suspends).
    pub fn json(&self, name: &str, errors: usize) -> String {
        let optional = |text: &Option<String>| text.as_deref().map_or("null".into(), json_str);
        let uses: Vec<String> = self.uses.iter().map(|line| json_str(line)).collect();
        format!(
            "{{\"file\":{},\"kind\":\"{}\",\"package\":{},\"about\":{},\"errors\":{errors},\"world\":{},\"uses\":[{}],\"items\":{}}}",
            json_str(name),
            self.kind,
            optional(&self.package),
            json_str(&self.about),
            optional(&self.world),
            uses.join(","),
            items_json(&self.items)
        )
    }
}

impl Item {
    fn write(&self, out: &mut String, indent: &str) {
        if !self.doc.is_empty() {
            out.push_str(&commented("///", &self.doc, indent));
        }
        for (i, line) in self.signature.lines().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            if !line.is_empty() {
                out.push_str(indent);
                out.push_str(line);
            }
        }
        out.push_str(&self.facts.map(|f| f.comment()).unwrap_or_default());
        if matches!(self.kind, "provide" | "interface") {
            out.push_str(" {\n");
            for (i, item) in self.items.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                item.write(out, &format!("{indent}    "));
            }
            out.push_str(&format!("{indent}}}"));
        }
        out.push('\n');
    }

    fn json(&self) -> String {
        let mut out = format!(
            "{{\"kind\":\"{}\",\"name\":{},\"signature\":{},\"doc\":{},\"file\":{},\"line\":{}",
            self.kind,
            json_str(&self.name),
            json_str(&self.signature),
            json_str(&self.doc),
            json_str(&self.file),
            self.line
        );
        if let Some(facts) = &self.facts {
            let purity = facts.purity.map_or("null".into(), json_str);
            out.push_str(&format!(",\"purity\":{purity},\"suspends\":{}", facts.suspends));
        }
        if matches!(self.kind, "provide" | "interface") {
            out.push_str(&format!(",\"items\":{}", items_json(&self.items)));
        }
        out + "}"
    }
}

fn items_json(items: &[Item]) -> String {
    let items: Vec<String> = items.iter().map(Item::json).collect();
    format!("[{}]", items.join(","))
}

/// `text` as comment lines.
pub(crate) fn commented(slashes: &str, text: &str, indent: &str) -> String {
    let line = |line: &str| match line.is_empty() {
        true => format!("{indent}{slashes}\n"),
        false => format!("{indent}{slashes} {line}\n"),
    };
    text.split('\n').map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::checked_program;
    use std::path::Path;

    fn text(source: &Source, module: Option<&str>) -> String {
        let checked = checked_program(source, false).unwrap_or_else(|e| panic!("{e:?}"));
        let api = of(source, module, Some(&checked.checker));
        api.unwrap_or_else(|e| panic!("{}", e.message())).text()
    }

    #[test]
    fn a_file_shows_all_it_defines_without_the_code() {
        let source = r#"// Shapes.

/// Something with an area.
trait Area {
    /// In square meters.
    fn area(self) -> Float
    fn is_large(self) -> Bool {
        if self.area() > 10.0 { true } else { false }
    }
    fn is_flat(self) -> Bool { self.area() == 0.0 }
}

/// A square.
record Square {
    /// In meters.
    side: Float = 1.0,
}

impl Area for Square {
    fn area(self) -> Float { self.side * self.side }
}

/// How `s` is written, with a { in it.
fn shown(s: Square, before: Str = "{{") -> Str { "{before}{s.side}" }

fn say(
    s: Square,
    // Not a doc comment: { }.
    after: Str = "}}",
) {
    print("{shown(s)}{after}")
}
const small = 2
const sizes = [
    1.0,
    2.0,
]
const pair: (
    Int,
    Str,
) = (1, "=")
let (left, right) = (1, "r")
fn each(sizes: List<Float>, f: fn(Float) -> Float) -> Float { await f(sizes[0]) }
fn later() -> Int {
    await yield_now()
    small
}
fn all() -> Iter<Int> {
    await yield_now()
    yield 1
}

test "a square" { assert_eq(shown(Square { side: each(sizes, fn(x) { x }) }), "{{1.0") }
"#;
        let want = r#"// Shapes.

/// Something with an area.
trait Area {
    /// In square meters.
    fn area(self) -> Float
    fn is_large(self) -> Bool { ... }
    fn is_flat(self) -> Bool { ... }
}

/// A square.
record Square {
    /// In meters.
    side: Float = 1.0,
}

impl Area for Square

/// How `s` is written, with a { in it.
fn shown(s: Square, before: Str = "{{") -> Str // pure

fn say(
    s: Square,
    // Not a doc comment: { }.
    after: Str = "}}",
)

const small = 2

const sizes: List<Float>

const pair: (
    Int,
    Str,
)

let left: Int

let right: Str

fn each(sizes: List<Float>, f: fn(Float) -> Float) -> Float // pure if its arguments are

fn later() -> Int // suspends

fn all() -> Iter<Int> // its items suspend
"#;
        assert_eq!(text(&source.into(), None), want);
    }

    #[test]
    fn contracts_and_rules_are_part_of_what_is_offered() {
        let source = r#"/// Where a server listens.
type Port = U16 where self > 0

record Span {
    from: Int,
    to: Int,
} where from <= to

class Tank {
    var level: Int
    invariant level >= 0
}

fn half(n: Int) -> Int
    requires n % 2 == 0
    ensures result * 2 == n
{
    n / 2
}
"#;
        let want = r#"/// Where a server listens.
type Port = U16 where self > 0

record Span {
    from: Int,
    to: Int,
} where from <= to

class Tank {
    var level: Int
    invariant level >= 0
}

fn half(n: Int) -> Int
    requires n % 2 == 0
    ensures result * 2 == n // pure
"#;
        assert_eq!(text(&source.into(), None), want);
    }

    fn geometry() -> Source {
        let packages = Path::new(env!("CARGO_MANIFEST_DIR")).join("packages");
        Source::load(&packages.join("geometry")).unwrap()
    }

    /// The names of `items`, but for those in blocks.
    fn names(items: &[Item]) -> Vec<&str> {
        items.iter().map(|item| item.name.as_str()).collect()
    }

    #[test]
    fn a_library_offers_what_its_root_does() {
        let api = of(&geometry(), None, None).unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(
            (api.kind, api.package.as_deref()),
            ("library", Some("test:geometry@0.1.0"))
        );
        assert_eq!(
            names(&api.items),
            [
                "Point",
                "Point.at",
                "Point.norm",
                "Point.plus",
                "Point.parse",
                "Corner",
                "Stored",
                "middle",
                "origin"
            ]
        );
        let middle = &api.items[7];
        assert_eq!(
            (middle.signature.as_str(), middle.doc.as_str(), middle.facts),
            (
                "pub fn half_way(a: Point, b: Point) -> Point symmetric(a, b)",
                "Here it is called `middle`.",
                None
            )
        );
        assert!(middle.file.ends_with("geometry/point.sq") && middle.line == 16);
    }

    #[test]
    fn a_module_offers_what_it_marks_pub() {
        let source = geometry();
        let path = source.own_files().find(|p| p.ends_with("point.sq")).unwrap();
        let shown = text(&source, Some(path));
        assert!(shown.starts_with("// a module of test:geometry@0.1.0\n\npub record Point"));
        assert!(shown.contains("symmetric(a, b) // pure\n"), "{shown}");
        assert!(!shown.contains("Point.parse"), "{shown}");
    }

    #[test]
    fn a_library_s_users_decide_what_its_traits_do() {
        let disk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/disk");
        let shown = text(&Source::load(&disk).unwrap(), None);
        for line in [
            "pub fn crc32(data: Bytes) -> U32 // pure",
            "pub fn partitions<D: Disk>(disk: D) -> Result<List<Partition>, Str> // pure if its arguments are",
            "impl<D> Disk for Part<D>",
        ] {
            assert!(shown.lines().any(|l| l == line), "{line} is not in {shown}");
        }
    }

    #[test]
    fn a_service_offers_its_blocks() {
        let source = r#"package acme:notes@0.1.0
use optional squire:clock/{WallClock, Timer}
use squire:todo/Todos@0.1 as Tasks
use squire:hw/Device for "virtio:rng"

/// Notes others keep.
interface Archive {
    /// Keep it.
    fn keep(text: Str)
    resource Box
    fn Box.add(self, text: Str) -> Result<Nil, Str>
}

fn helper() -> Int { 1 }

/// Notes.
provide Notes {
    /// One.
    record Note { text: Str }
    fn all() -> List<Note> {
        let _ = helper()
        []
    }
}
"#;
        let want = r#"package acme:notes@0.1.0
use optional squire:clock/WallClock
use optional squire:clock/Timer
use squire:todo/Todos@0.1 as Tasks
use squire:hw/Device for "virtio:rng"

/// Notes others keep.
interface Archive {
    /// Keep it.
    fn keep(text: Str)

    resource Box

    fn Box.add(self, text: Str) -> Result<Nil, Str>
}

/// Notes.
provide Notes {
    /// One.
    record Note { text: Str }

    fn all() -> List<Note>
}
"#;
        let api = of(&source.into(), None, None).unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(api.text(), want);
    }

    #[test]
    fn a_contract_says_what_suspends_and_nothing_is_known_of_its_code() {
        let source = r#"package acme:notes@0.1.0

interface Archive {
    fn keep(text: Str)
    async fn wait(text: Str)
}
"#;
        let source = Source::from(source);
        let wit = Path::new(env!("CARGO_MANIFEST_DIR")).join("../wit");
        let checked = crate::wit::checked_file(&source, &wit, false).unwrap();
        let checked = checked.unwrap_or_else(|e| panic!("{e:?}"));
        let api = of(&source, None, Some(&checked.checker)).unwrap_or_else(|e| panic!("{}", e.message()));
        let want = "package acme:notes@0.1.0\n\ninterface Archive {\n    fn keep(text: Str)\n\n    async fn wait(text: Str)\n}\n";
        assert_eq!(api.text(), want);
        let suspends = api.items[0].items.iter().map(|item| item.facts.unwrap().suspends);
        assert_eq!(suspends.collect::<Vec<_>>(), [false, true]);
        assert!(api.json("a.sq", 0).contains(r#""purity":null,"suspends":true"#));
    }

    #[test]
    fn a_library_s_names_are_those_its_users_write() {
        let dir = std::env::temp_dir().join(format!("squire-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in [
            ("package.sqd", "package: \"acme:links@0.1.0\"\n"),
            ("lib.sq", "pub use @/m/{Url as Link, Loud, table}\n"),
            (
                "m.sq",
                "pub record Url { n: Int }\npub fn Url.parse(n: Int) -> Url { Url { n: n } }\npub trait Loud { fn loud(self) -> Int }\nimpl Loud for Url { fn loud(self) -> Int { self.n } }\npub const table = [\n    Url { n: 1 },\n]\n",
            ),
        ] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let source = Source::load(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let shown = text(&source, None);
        for part in [
            "/// Here it is called `Link`.\npub record Url { n: Int }\n",
            "/// Here it is called `Link.parse`.\npub fn Url.parse(n: Int) -> Url // pure\n",
            "/// Here `Url` is called `Link`.\nimpl Loud for Url\n",
            "\npub const table: List<Url>\n",
        ] {
            assert!(shown.contains(part), "{part} is not in {shown}");
        }
        let api = of(&source, None, None).unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(
            names(&api.items),
            ["Link", "Link.parse", "Loud for Url", "Loud", "table"]
        );
    }

    #[test]
    fn it_prints_as_json() {
        let source = Source::from("/// One \"more\".\nfn f(n: Int) -> Int { n + 1 }\n");
        let checked = checked_program(&source, false).unwrap_or_else(|e| panic!("{e:?}"));
        let api = of(&source, None, Some(&checked.checker)).unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(
            api.json("a.sq", 0),
            r#"{"file":"a.sq","kind":"file","package":null,"about":"","errors":0,"world":null,"uses":[],"items":[{"kind":"fn","name":"f","signature":"fn f(n: Int) -> Int","doc":"One \"more\".","file":"","line":2,"purity":"pure","suspends":false}]}"#
        );
    }
}
