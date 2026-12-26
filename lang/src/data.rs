//! Data files: `.sqd`, for configuration, and what they hold.
//!
//! ```text
//! // A comment.
//! description: "Files, versions and zones on the disk"
//!
//! provide Files
//! provide Zones { restricted: true }
//! ```
//!
//! A file is data only: nothing in it runs. It holds one record, whose
//! type, the file's schema, is an ordinary Squire one:
//!
//! ```text
//! record Service { description: Str = "", provide: List<Provide> = [] }
//! record Provide { name: Str, restricted: Bool = false }
//! ```
//!
//! Each line sets a field, and one that is left out has its default:
//!
//! - `field: value`, a setting. A value is written as in Squire: `12`,
//!   `-1.5`, `true`, `'a'`, `"text"`, `[1, 2]`, an enum's case, with what
//!   it holds (`.Fast`, `.Device("uart")`, `.Size { width: 3 }`), or a
//!   record, in braces and without its type's name: `size: { width: 3 }`.
//!   An `Option`'s value is written without `Some`, and a `Located<Int>`,
//!   which tells a program the value's line too, as an `Int`.
//! - `field value`, an item: a field that is a `List` has a line for each
//!   of its items, in order. If they are records, the value goes into the
//!   field called `name`, which the record has to have, and braces hold the
//!   others: `provide Files` is `provide { name: "Files" }`. A name after a
//!   field needs no quotes. `field: []` says that it has no items, as for a
//!   list that has no default, or another one.
//!
//! A line ends the field, or a comma does: `{ restricted: true, per_app:
//! true }`. A string holds no code, so `{` in one is written `{{`, as in
//! Squire. A raw string is Squire's too: `r"\d{4}"`.
//!
//! A Squire program reads one with `Service.from_sqd(text)`
//! ([`crate::sqd`]), and this module reads those the tools need.
//!
//! What reads a file knows its schema. So that other tools do too, the
//! files the system knows have names that say it ([`Schema::of_file`]);
//! any other can start with a line that names a record of a package:
//!
//! ```text
//! schema acme:backup/Settings
//! ```
//!
//! That is a label, not a choice: a reader that expects another record
//! refuses the file ([`read`]).

use crate::ast::{At, Block, Expr, Fields, FnDef, Holds, Maker, StmtKind, TypeBody, TypeDef, TypeExpr, UnOp};
use crate::diag::{DATA_FILE, Diagnostic, Kind};
use crate::lexer::{Pos, Tok, Token, lex};
use crate::rules::{self, Fixed};
use crate::types::Width;
use std::collections::HashMap;
use std::rc::Rc;

/// A data file's extension.
pub const EXTENSION: &str = "sqd";

/// The prelude's record of a value and its line.
const LOCATED: &str = "Located";

/// How deep a file's lists and braces may nest.
const MAX_NESTING: usize = 64;

/// The files the system knows, by name, and each one's schema: in the package
/// that reads it, if that is Squire.
const KNOWN: [(&str, &str, &str); 3] = [
    (
        "service.sqd",
        "Service",
        include_str!("../../tools/wiring/service.sq"),
    ),
    ("init.sqd", "Init", include_str!("../../tools/wiring/init.sq")),
    ("package.sqd", "Package", include_str!("../schemas/package.sq")),
];

/// What a file, or a part of it, holds.
#[derive(Debug)]
pub enum Value {
    Bool(bool),
    Int(i128),
    Float(f64),
    Char(char),
    Str(Rc<str>),
    /// An enum's case, and what it holds: a record, if that is named fields.
    Case(Rc<str>, Option<Box<At<Value>>>),
    /// An `Option`, `None` or not.
    Option(Option<Box<At<Value>>>),
    List(Vec<At<Value>>),
    /// A record's fields, all of them.
    Record(Vec<(Rc<str>, At<Value>)>),
}

/// How Rust code takes a value apart whose type it knows from the schema:
/// each panics on a value of another type.
impl Value {
    /// The field `name` of a record.
    pub fn field(&self, name: &str) -> &At<Value> {
        let Value::Record(fields) = self else {
            panic!("{self:?} is no record");
        };
        let found = fields.iter().find(|(f, _)| &**f == name);
        &found.unwrap_or_else(|| panic!("no field {name}")).1
    }

    pub fn list(&self) -> &[At<Value>] {
        match self {
            Value::List(items) => items,
            _ => panic!("{self:?} is no list"),
        }
    }

    pub fn str(&self) -> &str {
        match self {
            Value::Str(text) => text,
            _ => panic!("{self:?} is no Str"),
        }
    }

    pub fn bool(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            _ => panic!("{self:?} is no Bool"),
        }
    }
}

/// The record a file holds, and the types its fields are of.
pub struct Schema {
    /// What a file calls it: `acme:backup/Settings`; empty for one a
    /// file's name says.
    name: String,
    root: Rc<str>,
    types: HashMap<Rc<str>, Rc<TypeDef>>,
    /// The functions that check the rules of those that have some.
    rules: HashMap<Rc<str>, Rc<FnDef>>,
}

impl Schema {
    /// The schema of the files named like `name`, `service.sqd`, if the
    /// system knows them.
    pub fn of_file(name: &str) -> Option<Schema> {
        let (_, root, source) = KNOWN.iter().find(|(file, ..)| *file == name)?;
        let block = crate::parser::parse(&alone(source)).expect("the system's schemas parse");
        Some(Schema::new("", root, &block).expect("each has its record"))
    }

    /// The record `root` of `block`, which files call `name`.
    pub fn new(name: &str, root: &str, block: &Block) -> Result<Schema, String> {
        let types: HashMap<Rc<str>, Rc<TypeDef>> = block
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Type(def) => Some((def.name.clone(), def.clone())),
                _ => None,
            })
            .collect();
        let rules = types.keys().filter_map(|ty| {
            block.stmts.iter().find_map(|stmt| match &stmt.kind {
                StmtKind::Fn(def) if def.source == types[ty].source && def.checks(ty) => {
                    Some((ty.clone(), def.clone()))
                }
                _ => None,
            })
        });
        let rules = rules.collect();
        match types.get(root) {
            Some(def) if matches!(def.body, TypeBody::Record(_)) => Ok(Schema {
                name: name.into(),
                root: root.into(),
                types,
                rules,
            }),
            Some(_) => Err(format!("{name} is not a record")),
            None => Err(format!("there is no record {name}")),
        }
    }
}

/// The schema `source`, a module of a package, as a file of its own, which has
/// nobody to share its records with.
fn alone(source: &str) -> String {
    source.replace("pub record", "record")
}

/// The schema `text` names in its first line, if it does: a package, and
/// the record's path in it (`acme:backup` and `Settings`), and where.
pub fn schema_line(text: &str) -> Result<Option<(String, String, Pos)>, Diagnostic> {
    let blank = |line: &str| line.trim().is_empty() || line.trim_start().starts_with("//");
    let Some((i, line)) = text.lines().enumerate().find(|(_, line)| !blank(line)) else {
        return Ok(None);
    };
    let pos = Pos::line(i as u32 + 1);
    // `schema: x` and `schema "x"` are fields of the file's.
    let Some(name) = line.strip_prefix("schema ").map(str::trim_start) else {
        return Ok(None);
    };
    let name = name.split("//").next().unwrap_or(name).trim();
    // Nor is a raw string a name, though it starts with a letter.
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) || !name.contains(':') || name.contains('"') {
        return Ok(None);
    }
    match name.split_once('/') {
        Some((package, path)) if !path.is_empty() && !name.contains([' ', '@']) => {
            Ok(Some((package.into(), path.into(), pos)))
        }
        _ => Err(Diagnostic::coded(
            Kind::Syntax,
            DATA_FILE,
            pos,
            "a schema line names a record of a package, like `schema acme:backup/Settings`".into(),
        )),
    }
}

/// What the data file `text` holds, by `schema`; or everything wrong with
/// it (only the first thing, if it does not parse).
pub fn read(text: &str, schema: &Schema) -> Result<At<Value>, Vec<Diagnostic>> {
    let entries = parse(text).map_err(|e| vec![e])?;
    let mut reader = Reader {
        schema,
        errors: Vec::new(),
        nesting: 0,
    };
    if let Some((package, path, pos)) = schema_line(text).map_err(|e| vec![e])?
        && format!("{package}/{path}") != schema.name
    {
        let expected = match schema.name.as_str() {
            "" => format!("a {}, as its name says", schema.root),
            name => format!("a {name}"),
        };
        reader.error::<()>(
            pos,
            format!("this file says it is a {package}/{path}, and is read as {expected}"),
        );
    }
    let value = reader.record(&schema.root, Pos::line(1), None, &entries);
    match (value, reader.errors) {
        (Some(value), errors) if errors.is_empty() => Ok(value),
        (_, errors) => Err(errors),
    }
}

/// Whether `text` is a data file, whatever its schema.
pub fn check_syntax(text: &str) -> Result<(), Diagnostic> {
    schema_line(text)?;
    parse(text).map(drop)
}

/// A line of a file, before its schema says what it means.
#[derive(Debug)]
struct Entry {
    field: Rc<str>,
    pos: Pos,
    /// Whether it is a setting (`field: value`), not an item.
    setting: bool,
    value: Option<At<Raw>>,
    /// An item's braces.
    more: Option<Vec<Entry>>,
}

/// A value as written.
#[derive(Debug)]
enum Raw {
    Bool(bool),
    Int(i128),
    Float(f64),
    Char(char),
    Str(Rc<str>),
    /// A name without quotes.
    Name(Rc<str>),
    /// An enum's case, `.Fast`, and what it holds.
    Case(Rc<str>, Holding),
    List(Vec<At<Raw>>),
    Braces(Vec<Entry>),
}

/// What a case is written with.
#[derive(Debug)]
enum Holding {
    /// `.Fast`.
    Nothing,
    /// `.Device("uart")`.
    One(Box<At<Raw>>),
    /// `.Size { width: 3 }`.
    Fields(Pos, Vec<Entry>),
}

/// How a case is written, for an error.
fn case_written(case: &str, held: &Holding) -> String {
    match held {
        Holding::Nothing => format!(".{case}"),
        Holding::One(_) => format!(".{case}(...)"),
        Holding::Fields(..) => format!(".{case} {{ ... }}"),
    }
}

fn parse(text: &str) -> Result<Vec<Entry>, Diagnostic> {
    // The schema line is not Squire's tokens (`virtio-rng`): blanked.
    let line = schema_line(text)?.map(|(.., pos)| pos.line as usize);
    let code: Vec<&str> = text
        .lines()
        .enumerate()
        .map(|(i, l)| if Some(i + 1) == line { "" } else { l })
        .collect();
    let code = code.join("\n");
    let tokens = lex(&code).map_err(|e| syntax(e.at(), e.message))?;
    let mut parser = Parser {
        code: &code,
        tokens: &tokens,
        at: 0,
        nesting: 0,
    };
    parser.entries(&Tok::Eof)
}

fn syntax(pos: Pos, message: String) -> Diagnostic {
    Diagnostic::coded(Kind::Syntax, DATA_FILE, pos, message)
}

struct Parser<'a> {
    code: &'a str,
    tokens: &'a [Token],
    at: usize,
    nesting: usize,
}

impl Parser<'_> {
    fn peek(&self) -> &Tok {
        &self.tokens[self.at].tok
    }

    fn pos(&self) -> Pos {
        self.tokens[self.at].at()
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        let found = self.peek() == tok;
        if found && *tok != Tok::Eof {
            self.at += 1;
        }
        found
    }

    fn unexpected(&self, wanted: &str) -> Diagnostic {
        syntax(self.pos(), format!("expected {wanted}, found {}", self.peek()))
    }

    fn nest(&mut self) -> Result<(), Diagnostic> {
        self.nesting += 1;
        match self.nesting > MAX_NESTING {
            true => Err(syntax(self.pos(), "this is nested too deeply".into())),
            false => Ok(()),
        }
    }

    /// The name here, if there is one. Squire's keywords are names too:
    /// a file has no code for them to mean anything in.
    fn name(&mut self) -> Option<Rc<str>> {
        let start = self.tokens[self.at].pos;
        let rest = &self.code[start..];
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let name = &rest[..rest.find(|c| !word(c)).unwrap_or(rest.len())];
        // A raw string (`r"..."`) starts with a letter too.
        let raw = matches!(self.peek(), Tok::Str(_));
        if raw || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            return None;
        }
        self.at += 1;
        Some(name.into())
    }

    /// Lines up to `end`, which this eats.
    fn entries(&mut self, end: &Tok) -> Result<Vec<Entry>, Diagnostic> {
        self.nest()?;
        let mut entries = Vec::new();
        loop {
            while self.eat(&Tok::Newline) {}
            if self.eat(end) {
                break;
            }
            entries.push(self.entry()?);
            if !self.eat(&Tok::Comma) && *self.peek() != Tok::Newline && self.peek() != end {
                return Err(self.unexpected("the end of the line"));
            }
        }
        self.nesting -= 1;
        Ok(entries)
    }

    fn entry(&mut self) -> Result<Entry, Diagnostic> {
        let pos = self.pos();
        let Some(field) = self.name() else {
            return Err(self.unexpected("a field's name"));
        };
        let setting = self.eat(&Tok::Colon);
        let ends = matches!(self.peek(), Tok::Newline | Tok::Comma | Tok::RBrace | Tok::Eof);
        let value = match self.peek() {
            Tok::LBrace if !setting => None,
            _ if ends && !setting => None,
            _ => Some(self.value()?),
        };
        let more = match !setting && self.eat(&Tok::LBrace) {
            true => Some(self.entries(&Tok::RBrace)?),
            false => None,
        };
        Ok(Entry {
            field,
            pos,
            setting,
            value,
            more,
        })
    }

    fn value(&mut self) -> Result<At<Raw>, Diagnostic> {
        let pos = self.pos();
        let minus = self.eat(&Tok::Minus);
        let raw = match self.peek().clone() {
            Tok::Int(n) if minus => Raw::Int(-i128::from(n)),
            Tok::Float(x) if minus => Raw::Float(-x),
            _ if minus => return Err(self.unexpected("a number")),
            Tok::Int(n) => Raw::Int(n.into()),
            Tok::Float(x) => Raw::Float(x),
            Tok::Char(c) => Raw::Char(c),
            Tok::Str(text) => Raw::Str(text),
            Tok::True => Raw::Bool(true),
            Tok::False => Raw::Bool(false),
            Tok::Interp(_) => {
                return Err(syntax(
                    pos,
                    "a data file holds no code, not in its strings either: write {{ for a brace".into(),
                ));
            }
            Tok::LBrace => {
                self.at += 1;
                return Ok(At::new(pos, Raw::Braces(self.entries(&Tok::RBrace)?)));
            }
            Tok::LBracket => {
                self.at += 1;
                self.nest()?;
                let mut items = Vec::new();
                while !self.eat(&Tok::RBracket) {
                    // Newlines count again in braces, so one may follow.
                    if self.eat(&Tok::Newline) {
                        continue;
                    }
                    items.push(self.value()?);
                    if !self.eat(&Tok::Comma) && *self.peek() != Tok::RBracket {
                        return Err(self.unexpected("a comma or ]"));
                    }
                }
                self.nesting -= 1;
                return Ok(At::new(pos, Raw::List(items)));
            }
            Tok::Dot if let Some(Tok::Ident(case)) = self.tokens.get(self.at + 1).map(|t| t.tok.clone()) => {
                self.at += 2;
                let held = match self.peek() {
                    Tok::LParen => {
                        self.at += 1;
                        self.nest()?;
                        let held = self.value()?;
                        if !self.eat(&Tok::RParen) {
                            return Err(self.unexpected(")"));
                        }
                        self.nesting -= 1;
                        Holding::One(Box::new(held))
                    }
                    Tok::LBrace => {
                        let pos = self.pos();
                        self.at += 1;
                        Holding::Fields(pos, self.entries(&Tok::RBrace)?)
                    }
                    _ => Holding::Nothing,
                };
                return Ok(At::new(pos, Raw::Case(case, held)));
            }
            _ => match self.name() {
                Some(name) => return Ok(At::new(pos, Raw::Name(name))),
                None => return Err(self.unexpected("a value")),
            },
        };
        self.at += 1;
        Ok(At::new(pos, raw))
    }
}

/// Reads entries by a schema, noting each thing wrong. What it cannot
/// read is `None`, with an error noted.
struct Reader<'a> {
    schema: &'a Schema,
    errors: Vec<Diagnostic>,
    /// How many defaults the one being read is in.
    nesting: usize,
}

impl Reader<'_> {
    fn error<T>(&mut self, pos: Pos, message: String) -> Option<T> {
        self.errors
            .push(Diagnostic::coded(Kind::Type, DATA_FILE, pos, message));
        None
    }

    /// The record `name` of the schema, its fields set by `entries`, and
    /// its field `name` by `word`: the word of the item it is, and the value
    /// after it.
    fn record(
        &mut self,
        name: &Rc<str>,
        pos: Pos,
        word: Option<(&str, &At<Raw>)>,
        entries: &[Entry],
    ) -> Option<At<Value>> {
        let def = self.schema.types[name].clone();
        let TypeBody::Record(fields) = &def.body else {
            unreachable!("only records are read so");
        };
        let own = crate::package::own_name(name);
        if !def.generics.is_empty() {
            return self.error(
                pos,
                format!("{own} has type parameters, so a data file cannot hold one"),
            );
        }
        let value = self.fields(own, fields, &def.defaults, pos, word, entries)?;
        self.keeps_rules(name, value)
    }

    /// The `fields` of a `own`, a record or a case, as [`Reader::record`]
    /// reads a record's.
    fn fields(
        &mut self,
        own: &str,
        fields: &[(Rc<str>, TypeExpr)],
        defaults: &Fields,
        pos: Pos,
        word: Option<(&str, &At<Raw>)>,
        entries: &[Entry],
    ) -> Option<At<Value>> {
        let mut values: Vec<Option<At<Value>>> = fields.iter().map(|_| None).collect();
        // Those written, whether they could be read or not.
        let mut set = vec![false; fields.len()];
        if let Some((word, value)) = word {
            let Some(i) = fields.iter().position(|(f, _)| &**f == "name") else {
                let mut why = format!("a {own} has no field called name, so nothing can follow `{word}`");
                if let Some((field, _)) = fields.first() {
                    why += &format!(": write `{word} {{ {field}: ... }}`");
                }
                return self.error(value.pos, why);
            };
            set[i] = true;
            // A name here needs no quotes.
            values[i] = match (&value.node, Self::written(&fields[i].1)) {
                (Raw::Name(text), TypeExpr::Named(ty, _)) if &**ty == "Str" => {
                    Some(At::new(value.pos, Value::Str(text.clone())))
                }
                (_, ty) => self.value(value, ty, "name"),
            };
        }
        for entry in entries {
            let Some(i) = fields.iter().position(|(f, _)| *f == entry.field) else {
                let has: Vec<&str> = fields.iter().map(|(f, _)| &**f).collect();
                self.error::<()>(
                    entry.pos,
                    format!("a {own} has no field {}: it has {}", entry.field, has.join(", ")),
                );
                continue;
            };
            let (field, ty) = &fields[i];
            let item = match ty {
                TypeExpr::Named(list, args) if &**list == "List" => args.first(),
                _ => None,
            };
            match (item, entry.setting) {
                (Some(item), false) => {
                    let value = self.item(entry, item);
                    let list = values[i].get_or_insert_with(|| At::new(entry.pos, Value::List(Vec::new())));
                    if let (Value::List(items), Some(value)) = (&mut list.node, value) {
                        items.push(value);
                    }
                }
                (None, true) if set[i] => {
                    self.error::<()>(entry.pos, format!("{field} is set twice"));
                }
                (None, true) => {
                    let value = entry.value.as_ref().expect("a setting has a value");
                    values[i] = self.value(value, ty, field);
                }
                // `field: []`: no items.
                (Some(_), true) if matches!(&entry.value, Some(At { node: Raw::List(none), .. }) if none.is_empty()) =>
                {
                    values[i].get_or_insert_with(|| At::new(entry.pos, Value::List(Vec::new())));
                }
                (Some(_), true) => {
                    self.error::<()>(
                        entry.pos,
                        format!("{field} is a list, with a line for each of its items: `{field} ...`, without the colon"),
                    );
                }
                (None, false) => {
                    self.error::<()>(entry.pos, format!("{field} is one value: write `{field}: ...`"));
                }
            }
            set[i] = true;
        }
        let mut out = Vec::with_capacity(fields.len());
        let mut whole = true;
        for (((field, ty), value), set) in fields.iter().zip(values).zip(set) {
            let default = defaults.iter().find(|(f, _)| f == field);
            let value = match (value, default) {
                (Some(value), _) => Some(value),
                (None, _) if set => None,
                (None, Some((_, default))) => self.default(default, ty, pos),
                (None, None) => self.error(pos, format!("this {own} needs the field {field}")),
            };
            match value {
                Some(value) => out.push((field.clone(), value)),
                None => whole = false,
            }
        }
        match whole {
            true => Some(At::new(pos, Value::Record(out))),
            false => None,
        }
    }

    /// `value`, of the type `ty`, if it keeps the rules of that.
    fn keeps_rules(&mut self, ty: &Rc<str>, value: At<Value>) -> Option<At<Value>> {
        let schema = self.schema;
        for rule in schema.rules.get(ty).into_iter().flat_map(|def| rules::rules(def)) {
            let holds = fixed(&value.node).and_then(|value| rules::holds(&rule.condition, &value));
            let why = match holds {
                Some(true) => continue,
                Some(false) => format!("this is not so: {}", rule.title),
                None => format!(
                    "a data file cannot hold a {}: whether {} takes running code to tell",
                    crate::package::own_name(ty),
                    rule.title
                ),
            };
            return self.error(value.pos, why);
        }
        Some(value)
    }

    /// The type that `ty` is some of the values of, if it is made with a
    /// `where`, and its name.
    fn refined<'t>(&self, ty: &'t TypeExpr) -> Option<(&'t Rc<str>, TypeExpr)> {
        let TypeExpr::Named(name, _) = ty else {
            return None;
        };
        match &self.schema.types.get(name)?.body {
            TypeBody::Refined(base) => Some((name, base.clone())),
            _ => None,
        }
    }

    /// The type a file has a value of for a `ty`: what the prelude's `Located`
    /// holds, as each value here has its place anyway.
    fn written(ty: &TypeExpr) -> &TypeExpr {
        match ty {
            TypeExpr::Named(name, args) if &**name == LOCATED && args.len() == 1 => Self::written(&args[0]),
            _ => ty,
        }
    }

    /// The item an entry adds to a list of `ty`s.
    fn item(&mut self, entry: &Entry, ty: &TypeExpr) -> Option<At<Value>> {
        let ty = Self::written(ty);
        let field = &entry.field;
        if let Some(name) = self.record_type(ty) {
            let more = entry.more.as_deref().unwrap_or(&[]);
            return self.record(
                &name,
                entry.pos,
                entry.value.as_ref().map(|v| (&**field, v)),
                more,
            );
        }
        if entry.more.is_some() {
            return self.error(
                entry.pos,
                format!("each {field} is one value, with nothing in braces"),
            );
        }
        match (&entry.value, ty) {
            (None, _) => self.error(entry.pos, format!("this needs a value: `{field} ...`")),
            (
                Some(At {
                    pos,
                    node: Raw::Name(text),
                    ..
                }),
                TypeExpr::Named(ty, _),
            ) if &**ty == "Str" => Some(At::new(*pos, Value::Str(text.clone()))),
            (Some(value), ty) => self.value(value, ty, field),
        }
    }

    /// `ty`'s name, if it is one of the schema's records.
    fn record_type(&self, ty: &TypeExpr) -> Option<Rc<str>> {
        match ty {
            TypeExpr::Named(name, _) => match &self.schema.types.get(name)?.body {
                TypeBody::Record(_) => Some(name.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// What the case `case` of the enum `ty` holds, if that is one of the
    /// schema's and has it.
    fn case(&self, ty: &TypeExpr, case: &str) -> Option<Holds<TypeExpr>> {
        let TypeExpr::Named(name, _) = ty else {
            return None;
        };
        let TypeBody::Enum(cases) = &self.schema.types.get(name)?.body else {
            return None;
        };
        let (_, holds) = cases.iter().find(|(c, _)| **c == *case)?;
        Some(holds.clone())
    }

    /// `raw` as a `ty`, for `field`.
    fn value(&mut self, raw: &At<Raw>, ty: &TypeExpr, field: &str) -> Option<At<Value>> {
        let pos = raw.pos;
        let ty = Self::written(ty);
        if let Some((name, base)) = self.refined(ty) {
            let value = self.value(raw, &base, field)?;
            return self.keeps_rules(name, value);
        }
        if let Some(name) = self.record_type(ty) {
            return match &raw.node {
                Raw::Braces(entries) => self.record(&name, pos, None, entries),
                _ => self.wrong(
                    raw,
                    field,
                    &format!("a {}, in braces", crate::package::own_name(&name)),
                ),
            };
        }
        let TypeExpr::Named(name, args) = ty else {
            return self.error(pos, format!("a data file cannot hold {field}: it is not data"));
        };
        let value = match (&**name, args.as_slice(), &raw.node) {
            ("Bool", _, Raw::Bool(b)) => Value::Bool(*b),
            ("Bool", ..) => return self.wrong(raw, field, "true or false"),
            ("Float", _, Raw::Float(x)) => Value::Float(*x),
            ("Float", ..) => return self.wrong(raw, field, "a Float, like 1.5"),
            ("Char", _, Raw::Char(c)) => Value::Char(*c),
            ("Char", ..) => return self.wrong(raw, field, "a character, like 'a'"),
            ("Str", _, Raw::Str(text)) => Value::Str(text.clone()),
            ("Str", ..) => return self.wrong(raw, field, "a string, in quotes"),
            ("Option", _, Raw::Name(none)) if &**none == "None" => Value::Option(None),
            ("Option", [held], _) => Value::Option(Some(Box::new(self.value(raw, held, field)?))),
            ("List", [item], Raw::List(items)) => {
                let items: Vec<_> = items.iter().map(|i| self.value(i, item, field)).collect();
                Value::List(items.into_iter().collect::<Option<_>>()?)
            }
            ("List", ..) => return self.wrong(raw, field, "a list, in brackets"),
            (int, _, node) if let Some(width) = int_type(int) => match node {
                Raw::Int(n) if width.fits(*n) => Value::Int(*n),
                Raw::Int(n) => return self.error(pos, format!("{n} does not fit in {}", width.a_name())),
                // As in a program, an ASCII character is a byte.
                Raw::Char(c) if width == Width::U8 && c.is_ascii() => Value::Int(i128::from(u32::from(*c))),
                _ => return self.wrong(raw, field, &format!("{}, like 12", width.a_name())),
            },
            _ => {
                let Some(TypeBody::Enum(cases)) = self.schema.types.get(name).map(|def| def.body.clone())
                else {
                    return self.error(
                        pos,
                        format!("a data file cannot hold {field}: a {name} is not data"),
                    );
                };
                let known = match &raw.node {
                    Raw::Case(case, held) => cases.iter().find(|(c, _)| c == case).map(|c| (c, held)),
                    _ => None,
                };
                let held = match known {
                    Some(((_, Holds::Nothing), Holding::Nothing)) => None,
                    Some(((_, Holds::One(ty)), Holding::One(held))) => {
                        Some(Box::new(self.value(held, ty, field)?))
                    }
                    Some(((case, Holds::Fields(fields)), Holding::Fields(pos, entries))) => Some(Box::new(
                        self.fields(case, fields, &Vec::new(), *pos, None, entries)?,
                    )),
                    _ => {
                        let written = |(case, holds): &(Rc<str>, Holds<TypeExpr>)| match holds {
                            Holds::Nothing => format!(".{case}"),
                            Holds::One(_) => format!(".{case}(...)"),
                            Holds::Fields(_) => format!(".{case} {{ ... }}"),
                        };
                        let all: Vec<String> = cases.iter().map(written).collect();
                        return self.wrong(raw, field, &format!("one of {}", all.join(", ")));
                    }
                };
                let ((case, _), _) = known.expect("it was found");
                Value::Case(case.clone(), held)
            }
        };
        Some(At::new(pos, value))
    }

    fn wrong(&mut self, raw: &At<Raw>, field: &str, wanted: &str) -> Option<At<Value>> {
        let found = match &raw.node {
            Raw::Bool(b) => b.to_string(),
            Raw::Int(n) => n.to_string(),
            Raw::Float(x) => format!("{x:?}"),
            Raw::Char(_) => "a character".into(),
            Raw::Str(_) => "a string".into(),
            Raw::Name(name) => name.to_string(),
            Raw::Case(name, held) => case_written(name, held),
            Raw::List(_) => "a list".into(),
            Raw::Braces(_) => "braces".into(),
        };
        self.error(raw.pos, format!("{field} should be {wanted}, not {found}"))
    }

    /// The default `expr` of a field of type `ty`, as if it were written
    /// at `pos`.
    fn default(&mut self, expr: &Expr, ty: &TypeExpr, pos: Pos) -> Option<At<Value>> {
        if !std::ptr::eq(Self::written(ty), ty)
            && let (Expr::Record(_, fields, ..), TypeExpr::Named(_, args)) = (expr, ty)
            && let Some((_, value)) = fields.iter().find(|(f, _)| &**f == "value")
        {
            return self.default(value, &args[0], pos);
        }
        if let Some((name, base)) = self.refined(ty) {
            let value = self.default(expr, &base, pos)?;
            return self.keeps_rules(name, value);
        }
        let held = match ty {
            TypeExpr::Named(_, args) => args.first(),
            _ => None,
        };
        let is_named = |wanted: &str| matches!(ty, TypeExpr::Named(name, _) if **name == *wanted);
        let value = match expr {
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Int(n, _) => Value::Int(*n),
            Expr::Float(x) => Value::Float(*x),
            Expr::Unary(UnOp::Neg, x) if let Expr::Float(x) = x.node => Value::Float(-x),
            Expr::Char(c, _) => match ty {
                TypeExpr::Named(name, _) if &**name == "U8" => Value::Int(i128::from(u32::from(*c))),
                _ => Value::Char(*c),
            },
            Expr::Str(text) => Value::Str(text.clone()),
            Expr::List(items, _) if let Some(item) = held => {
                let items: Vec<_> = items.iter().map(|i| self.default(i, item, pos)).collect();
                Value::List(items.into_iter().collect::<Option<_>>()?)
            }
            Expr::Case(none) if is_named("Option") && &*none.name == "None" => Value::Option(None),
            Expr::Case(case) => Value::Case(case.name.clone(), None),
            Expr::Call(some, args, _)
                if let (Expr::Case(some), [arg], Some(held)) = (&some.node, args.given.as_slice(), held)
                    && &*some.name == "Some" =>
            {
                Value::Option(Some(Box::new(self.default(arg, held, pos)?)))
            }
            Expr::Call(case, args, _)
                if let (Expr::Case(case), [arg]) = (&case.node, args.given.as_slice())
                    && let Some(Holds::One(ty)) = self.case(ty, &case.name) =>
            {
                Value::Case(case.name.clone(), Some(Box::new(self.default(arg, &ty, pos)?)))
            }
            Expr::Record(Maker::Case(case), given, ..)
                if let Some(Holds::Fields(types)) = self.case(ty, &case.name) =>
            {
                let mut out = Vec::new();
                for (field, ty) in &types {
                    let Some((_, value)) = given.iter().find(|(f, _)| f == field) else {
                        return self.error(pos, format!("the schema's default {case} needs {field}"));
                    };
                    out.push((field.clone(), self.default(value, ty, pos)?));
                }
                let held = At::new(pos, Value::Record(out));
                Value::Case(case.name.clone(), Some(Box::new(held)))
            }
            Expr::Record(Maker::Record(name), fields, ..)
                if let Some(def) = self.schema.types.get(name).cloned() =>
            {
                let TypeBody::Record(types) = &def.body else {
                    unreachable!("only a record is made with braces");
                };
                // The checker refuses these, but it has not seen the schema.
                if self.nesting == MAX_NESTING {
                    return self.error(pos, format!("the schema's default {name} never ends"));
                }
                self.nesting += 1;
                let mut out = Vec::new();
                for (field, ty) in types {
                    let given = fields.iter().chain(&def.defaults).find(|(f, _)| f == field);
                    let Some((_, value)) = given else {
                        return self.error(pos, format!("the schema's default {name} needs {field}"));
                    };
                    out.push((field.clone(), self.default(value, ty, pos)?));
                }
                self.nesting -= 1;
                return self.keeps_rules(name, At::new(pos, Value::Record(out)));
            }
            _ => return self.error(pos, "the schema's default for this is not data".into()),
        };
        Some(At::new(pos, value))
    }
}

/// `value`, for a rule to be checked of it.
fn fixed(value: &Value) -> Option<Fixed> {
    Some(match value {
        Value::Bool(b) => Fixed::Bool(*b),
        Value::Int(n) => Fixed::Int(*n),
        Value::Float(x) => Fixed::Float(*x),
        Value::Char(c) => Fixed::Char(*c),
        Value::Str(text) => Fixed::Str(text.to_string()),
        Value::Record(fields) => {
            let known = fields
                .iter()
                .filter_map(|(f, v)| Some((f.clone(), fixed(&v.node)?)));
            Fixed::Record(known.collect())
        }
        Value::Case(..) | Value::Option(_) | Value::List(_) => return None,
    })
}

/// The integer type `name`.
fn int_type(name: &str) -> Option<Width> {
    Width::ALL.into_iter().find(|w| w.name() == name)
}

#[cfg(not(target_arch = "wasm32"))]
mod load {
    use super::*;
    use crate::package::{Manifest, Source, sources};
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    impl Schema {
        /// The schema of the file at `path`, which holds `text`: the one
        /// its name says, or else its first line, a public record of a
        /// package in the same repository. `None` if neither says one.
        pub fn find(path: &Path, text: &str) -> Result<Option<Schema>, Diagnostic> {
            let known = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(Schema::of_file);
            // One that is known decides, and `read` sees if the line agrees.
            let (None, Some((package, record, pos))) = (&known, schema_line(text)?) else {
                return Ok(known);
            };
            let name = format!("{package}/{record}");
            let error = |why: String| Diagnostic::coded(Kind::Type, DATA_FILE, pos, why);
            let path = std::path::absolute(path).map_err(|e| error(e.to_string()))?;
            let folder = path.parent().unwrap_or(&path);
            let packages = folder
                .ancestors()
                .find(|dir| dir.join(".git").exists())
                .unwrap_or(folder);
            let Some(folder) = package_named(&package, packages).map_err(error)? else {
                return Err(error(format!(
                    "there is no package {package} in {} to find this file's schema in",
                    packages.display()
                )));
            };
            let source = Source::load(&folder).map_err(error)?;
            let (_, block) = source.read(&HashSet::new()).map_err(|e| error(e.message()))?;
            let public = block
                .stmts
                .iter()
                .any(|stmt| stmt.public && matches!(&stmt.kind, StmtKind::Type(def) if *def.name == *record));
            if !public {
                return Err(error(format!(
                    "{} has no `pub record {record}`",
                    folder.display()
                )));
            }
            Schema::new(&name, &record, &block).map(Some).map_err(error)
        }
    }

    /// The folder of the package `name`, in `dir` or a folder in it.
    fn package_named(name: &str, dir: &Path) -> Result<Option<PathBuf>, String> {
        let skip = |path: &Path| {
            let own = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            own.starts_with('.') || matches!(own, "target" | "node_modules")
        };
        for folder in sources(dir, &skip)?.into_iter().filter(|p| p.is_dir()) {
            let manifest = folder.join(crate::package::MANIFEST);
            let text = std::fs::read_to_string(&manifest)
                .map_err(|e| format!("reading {}: {e}", manifest.display()))?;
            // One that is wrong is for whoever builds it to hear of.
            if Manifest::parse(&text).is_ok_and(|m| m.package.name == name) {
                return Ok(Some(folder));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TYPES: &str = "
        enum Level { Low, High, Custom(Int) }
        record Size { width: U8, height: U8 = 2 }
        record Skip { deep: Bool = false, name: Str }
        record Rule { pattern: Str }
        record Settings {
            folder: Str
            level: Level = .Low
            size: Size = Size { width: 1 }
            ratio: Float = -0.5
            letter: Char = 'x'
            note: Option<Str> = Some(\"none\")
            ports: List<List<Int>> = [[1]]
            skip: List<Skip> = []
            host: List<Str> = []
            rule: List<Rule> = []
        }";

    fn schema(types: &str) -> Schema {
        Schema::new(
            "acme:backup/Settings",
            "Settings",
            &crate::parser::parse(types).unwrap(),
        )
        .unwrap()
    }

    /// A value as text, without its positions.
    fn text(value: &Value) -> String {
        let list = |items: Vec<String>| items.join(", ");
        match value {
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(x) => format!("{x:?}"),
            Value::Char(c) => format!("{c:?}"),
            Value::Str(text) => format!("{text:?}"),
            Value::Case(name, None) => format!(".{name}"),
            Value::Case(name, Some(held)) => format!(".{name}({})", text(held)),
            Value::Option(None) => "None".into(),
            Value::Option(Some(held)) => format!("Some({})", text(held)),
            Value::List(items) => format!("[{}]", list(items.iter().map(|i| text(i)).collect())),
            Value::Record(fields) => {
                let fields = fields.iter().map(|(f, v)| format!("{f}: {}", text(v)));
                format!("{{{}}}", list(fields.collect()))
            }
        }
    }

    fn read_as(types: &str, file: &str) -> Result<String, String> {
        read(file, &schema(types)).map(|v| text(&v)).map_err(|errors| {
            let errors: Vec<String> = errors
                .iter()
                .map(|e| format!("{}:{}: {}", e.line, e.col, e.message))
                .collect();
            errors.join("\n")
        })
    }

    #[test]
    fn a_file_sets_its_schema_s_fields() {
        assert_eq!(
            read_as(TYPES, "folder: \"/a\"").unwrap(),
            "{folder: \"/a\", level: .Low, size: {width: 1, height: 2}, ratio: -0.5, letter: 'x', \
             note: Some(\"none\"), ports: [[1]], skip: [], host: [], rule: []}"
        );
        let file = "// Backups.\n\nschema acme:backup/Settings // these\n\n\
                    folder: \"/a {{b}}\"\nlevel: .High\nsize: {\n    width: 3, height: 4\n}\n\
                    ratio: 1.5; letter: 'y'\n";
        // Squire has no `;`, and a data file has none either.
        assert!(read_as(TYPES, file).is_err());
        let file = file.replace("; ", ", ")
            + "note: None\nskip \"*.tmp\"\nhost example\nskip \"*.o\" { deep: true }\nhost \"b.c\"\nrule { pattern: \"x\" }\n";
        assert_eq!(
            read_as(TYPES, &file).unwrap(),
            "{folder: \"/a {b}\", level: .High, size: {width: 3, height: 4}, ratio: 1.5, letter: 'y', \
             note: None, ports: [[1]], skip: [{deep: false, name: \"*.tmp\"}, \
             {deep: true, name: \"*.o\"}], host: [\"example\", \"b.c\"], rule: [{pattern: \"x\"}]}"
        );
        let ports = read_as(
            TYPES,
            "folder: \"\"\nports [\n  1,\n  -2,\n]\nports []\nnote: \"hi\"",
        )
        .unwrap();
        assert!(ports.contains("ports: [[1, -2], []]"), "{ports}");
        assert!(ports.contains("note: Some(\"hi\")"), "{ports}");
    }

    /// An ASCII character is a U8, as in a program.
    #[test]
    fn a_character_can_be_a_byte() {
        let types = "record Settings { by: U8 = ',', end: U8 = 0 }";
        assert_eq!(read_as(types, "end: '\\n'").unwrap(), "{by: 44, end: 10}");
        assert!(
            read_as(types, "end: 'é'")
                .unwrap_err()
                .contains("not a character")
        );
    }

    /// What is true of a type's values is true of those in a file.
    #[test]
    fn a_file_s_values_keep_their_types_rules() {
        let types = "
            type Port = U16 where self != 0
            fn even(n: Int) -> Bool { n % 2 == 0 }
            type Even = Int where even(self)
            record Span { lo: Int, hi: Int = 9 } where lo <= hi
            record Settings { port: Port = 80, more: List<Port> = [], span: Span = Span { lo: 1 }, even: Option<Even> = None }";
        assert_eq!(
            read_as(types, "more 1\nmore 2\nspan: { lo: 9 }").unwrap(),
            "{port: 80, more: [1, 2], span: {lo: 9, hi: 9}, even: None}"
        );
        let wrong = "port: 0\nmore 0\nspan: { lo: 10 }\neven: 2";
        assert_eq!(
            read_as(types, wrong).unwrap_err(),
            "1:7: this is not so: Port needs self != 0\n\
             2:6: this is not so: Port needs self != 0\n\
             3:7: this is not so: Span needs lo <= hi\n\
             4:7: a data file cannot hold a Even: whether Even needs even(self) takes running code to tell"
        );
    }

    /// Squire's keywords mean nothing in a file.
    #[test]
    fn any_field_s_name_works() {
        let types = "record Settings { schema: Str, items: List<Item> = [] }
                     record Item { name: Str, fine: Bool = true }";
        assert_eq!(
            read_as(types, "schema: \"x\"\nitems use { fine: false }\nitems match").unwrap(),
            "{schema: \"x\", items: [{name: \"use\", fine: false}, {name: \"match\", fine: true}]}"
        );
    }

    #[test]
    fn everything_wrong_is_reported() {
        let file = "level: Medium\nsize: { width: 256, depth: 1 }\nskip\nskip a { deep: 1 }\n\
                    host: \"x\"\nfolder \"/a\"\nratio: 1\nratio: 2.0\nhost a { b: 1 }\nhost\nnote: hi\ncolor: 1";
        assert_eq!(
            read_as(TYPES, file).unwrap_err(),
            "1:8: level should be one of .Low, .High, .Custom(...), not Medium\n\
             2:16: 256 does not fit in a U8\n\
             2:21: a Size has no field depth: it has width, height\n\
             3:1: this Skip needs the field name\n\
             4:16: deep should be true or false, not 1\n\
             5:1: host is a list, with a line for each of its items: `host ...`, without the colon\n\
             6:1: folder is one value: write `folder: ...`\n\
             7:8: ratio should be a Float, like 1.5, not 1\n\
             8:1: ratio is set twice\n\
             9:1: each host is one value, with nothing in braces\n\
             10:1: this needs a value: `host ...`\n\
             11:7: note should be a string, in quotes, not hi\n\
             12:1: a Settings has no field color: it has folder, level, size, ratio, letter, note, ports, skip, host, rule"
        );
        // What follows an item's word is its name, and nothing else.
        assert_eq!(
            read_as(TYPES, "folder: \"\"\nrule \"x\"\nskip a { name: \"b\" }").unwrap_err(),
            "2:6: a Rule has no field called name, so nothing can follow `rule`: write `rule { pattern: ... }`\n\
             3:10: name is set twice"
        );
        assert_eq!(
            read_as(TYPES, "").unwrap_err(),
            "1:1: this Settings needs the field folder"
        );
    }

    #[test]
    fn a_file_is_data() {
        for (file, error) in [
            ("folder: \"a{1 + 1}\"", "1:9: a data file holds no code"),
            ("folder: f()", "1:10: expected the end of the line, found"),
            ("folder: 1 + 1", "1:11: expected the end of the line, found"),
            ("folder:\n", "1:8: expected a value, found"),
            ("folder: -\"a\"", "1:10: expected a number, found"),
            ("size: { width: 1", "expected"),
            ("ports [1 2]", "1:10: expected a comma or ]"),
            ("1: 2", "1:1: expected a field's name"),
        ] {
            let found = read_as(TYPES, file).unwrap_err();
            assert!(found.contains(error), "{file}: {found}");
        }
        for deep in [
            "ports ".to_string() + &"[".repeat(10_000),
            "a {".repeat(10_000),
            "a: {".repeat(10_000),
        ] {
            let found = read_as(TYPES, &deep).unwrap_err();
            assert!(found.contains("nested too deeply"), "{found}");
        }
    }

    #[test]
    fn a_schema_line_has_to_agree() {
        assert_eq!(
            read_as(TYPES, "\nschema acme:notes/Settings\nfolder: \"\"").unwrap_err(),
            "2:1: this file says it is a acme:notes/Settings, and is read as a acme:backup/Settings"
        );
        let service = Schema::of_file("service.sqd").unwrap();
        let errors = read("schema acme:notes/Settings", &service).unwrap_err();
        assert!(
            errors[0]
                .message
                .ends_with("is read as a Service, as its name says")
        );
        for bad in ["schema a:b", "schema a:b/C@1", "schema a:b/C D"] {
            assert!(
                read_as(TYPES, bad)
                    .unwrap_err()
                    .contains("a schema line names a record of a package")
            );
        }
        // Only the first line is one.
        assert!(read_as(TYPES, "folder: \"\"\nschema a:b/C").is_err());
    }

    /// A schema can come from a package nobody has checked.
    #[test]
    fn schemas_that_are_no_use_say_so() {
        let wrong = |types: &str, file: &str| read_as(types, file).unwrap_err();
        assert!(wrong("record Settings { a: Settings = Settings {} }", "").contains("never ends"));
        assert!(wrong("record Settings { a: Int = f() }", "").contains("is not data"));
        assert!(wrong("record Settings { a: fn() -> Int }", "a: 1").contains("it is not data"));
        assert!(wrong("record Settings<T> { a: T }", "a: 1").contains("has type parameters"));
        let block = crate::parser::parse("enum E { A }").unwrap();
        assert!(Schema::new("x:y/E", "E", &block).is_err());
        assert!(Schema::new("x:y/F", "F", &block).is_err());
    }

    /// The system's schemas are right Squire, and what each file says that
    /// has one of their names.
    #[test]
    fn the_system_s_files_fit_their_schemas() {
        for (name, _, source) in KNOWN {
            assert_eq!(crate::diag::check_program(alone(source).as_str()), [], "{name}");
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = vec![
            root.join("system/init.sqd"),
            root.join("system/boot.sqd"),
            root.join("system/demos.sqd"),
        ];
        let tests = std::fs::read_dir(root.join("system/tests"))
            .unwrap()
            .map(|e| e.unwrap().path());
        files.extend(tests.filter(|f| f.extension().is_some_and(|e| e == "sqd")));
        for (dir, name) in [("services", "service.sqd"), ("lang/packages", "package.sqd")] {
            let folders = std::fs::read_dir(root.join(dir))
                .unwrap()
                .map(|e| e.unwrap().path());
            files.extend(folders.filter(|f| f.is_dir()).map(|f| f.join(name)));
        }
        assert!(files.len() > 16);
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let schema = Schema::find(&file, &text).unwrap().unwrap();
            assert!(read(&text, &schema).is_ok(), "{}", file.display());
        }
    }
}
