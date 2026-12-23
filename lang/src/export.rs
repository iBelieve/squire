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
//! /// Code can go with a record or an enum, in either kind of block that
//! /// defines one: it runs in the component that calls it.
//! interface Pages {
//!     record Page { title: Str, text: Str }
//!     fn Page.lines(self) -> List<Str> { self.text.lines() }
//!
//!     fn get(name: Str) -> Page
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
//! The build generates the WIT package of the `interface` and `provide
//! Name` blocks ([`wit`]), so components in any language can import it,
//! and the component exports the `provide` blocks. A type a contract
//! uses lives in its block; one outside every block is the file's own.
//!
//! [`rewrite`] takes the blocks out of the file before the parser sees
//! it, as code the language already knows: a block becomes a type of its
//! name (`record Todos {}`), its types top-level types, and its functions
//! static functions of that type (`fn Todos.add`), so the file calls them
//! as its clients do, `Todos.add(text)`. A class or resource in a
//! `provide` block, or a resource in an `interface`, is a WIT resource, its
//! functions (`fn List.add`, which keep their names) the resource's: `new`
//! its constructor, one with `self` a method, any other a static function;
//! a resource's own `drop` is not the contract's. A signature in an
//! `interface` gets a body that is never run, so the checker reads its
//! types, and a resource there gets no fields: whoever serves it has them.
//!
//! WIT gives records and enums no functions, so those of a contract's are
//! no part of what crosses: the generated WIT has their Squire code, in the
//! type's documentation ([`FUNCTIONS`]), and a Squire file that uses the
//! contract gets it with the type. So they can use what is in the contract's
//! types and the prelude, and nothing else of the file ([`stands_alone`]).
//! Line numbers stay the same.

use crate::ast::{
    Args, At, Block, CaseName, Constant, Expr, FnDef, Holds, Maker, StmtKind, TypeBody, TypeDef, TypeExpr,
};
use crate::lexer::{Tok, Token, lex};
use crate::module::{Package, Use, field_name, type_name};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::rc::Rc;

/// What a package file defines and serves, and the doc comments on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Exports {
    /// The blocks, in the file's order.
    pub interfaces: Vec<Interface>,
    /// The types defined in blocks, in the file's order, each with the
    /// index of its block in `interfaces`.
    pub types: Vec<(String, usize)>,
    /// Each `///` comment's text, by what it documents: a block
    /// (`Todos`), a function (`Todos.add`), a type (`Item`), a field or
    /// case (`Item.id`) or a case's field (`Shape.Rect.width`).
    docs: HashMap<String, String>,
    /// The line of each block's type and each block.
    lines: HashMap<String, u32>,
    /// The functions that contracts say are async: `Todos.add`.
    waits: HashSet<String>,
    /// Where the rewrite changed the length of a line: see [`Shift`].
    pub shifts: Vec<Shift>,
}

/// A change [`rewrite`] made within one line, which moves what follows it
/// on the line: the line, the column where the changed text ends in the
/// file, and how many characters longer it made it (fewer than none if
/// shorter). In order.
pub type Shift = (u32, u32, i64);

/// The file's column for column `col` of line `line` of the rewritten
/// text: an error's place, as the person sees the file.
pub fn unshift(shifts: &[Shift], line: u32, col: u32) -> u32 {
    let col = i64::from(col);
    // How far right the rewrite moved the text before the change.
    let mut moved = 0;
    for &(_, end, longer) in shifts.iter().filter(|s| s.0 == line) {
        let end = i64::from(end);
        if col >= end + moved + longer {
            // After the change.
            moved += longer;
            continue;
        }
        if col >= end + moved {
            // In the text the rewrite put in: where the change ends.
            return end as u32;
        }
        break;
    }
    (col - moved).max(1) as u32
}

impl Exports {
    /// The names of the types defined in blocks: the file's, not the
    /// world's, though the world has them.
    pub fn type_names(&self) -> Vec<String> {
        self.types.iter().map(|(t, _)| t.clone()).collect()
    }

    /// The types defined in the block named `block`, with their lines.
    pub fn types_of(&self, block: &str) -> impl Iterator<Item = (&str, u32)> {
        let types = self.types.iter();
        types
            .filter(move |(_, i)| self.interfaces[*i].name == block)
            .map(|(t, _)| (t.as_str(), self.lines[t]))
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
    /// file's order: type, name (`Counter`, `add`) and line. `new` is the
    /// constructor, a function with `self` a method, any other a static
    /// function, and a resource's `drop` its own, not the contract's.
    pub methods: Vec<(String, String, u32)>,
    /// The functions of its records and enums, in the file's order.
    pub code: Vec<Carried>,
    pub line: u32,
}

/// A function of a contract's record or enum, whose code goes to whoever
/// uses the contract.
#[derive(Debug, Clone, PartialEq)]
pub struct Carried {
    /// The type and the function's name: `Page`, `lines`.
    pub ty: String,
    pub name: String,
    /// Its source, with its indentation taken off.
    pub source: String,
}

/// The line, in the WIT documentation of a record or variant, after which
/// all is the Squire code of its functions.
pub const FUNCTIONS: &str = "@functions";

/// The Squire code of its functions in `docs`, a WIT type's.
pub fn functions_in(docs: &str) -> Option<&str> {
    let (_, code) = docs
        .strip_prefix(FUNCTIONS)
        .map(|code| ("", code))
        .or_else(|| docs.split_once(&format!("\n{FUNCTIONS}\n")))?;
    Some(code)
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

/// `code`, which starts at the column after `indent`, with that much
/// indentation taken off its other lines.
fn unindented(code: &str, indent: usize) -> String {
    let lines = code.lines().map(|line| {
        let blank = line.len() - line.trim_start_matches(' ').len();
        &line[blank.min(indent)..]
    });
    // (The first line has none.)
    lines.collect::<Vec<_>>().join("\n")
}

/// The tokens of `body`, with the code in each interpolated string's
/// braces lexed in its place (at its lines), or none if it does not lex.
pub(crate) fn code_tokens(body: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    for token in lex(body).ok()? {
        match &token.tok {
            Tok::Interp(pieces) => {
                for piece in pieces.iter() {
                    if let crate::lexer::Piece::Code(code, at) = piece {
                        for mut inner in code_tokens(code)? {
                            if inner.line == 1 {
                                inner.col += at.col - 1;
                            }
                            inner.line += at.line - 1;
                            out.push(inner);
                        }
                    }
                }
            }
            _ => out.push(token),
        }
    }
    Some(out)
}

/// [`code_tokens`] without those of `test` and `fake` blocks, which are
/// not in what the file builds to: what the program itself calls.
pub(crate) fn program_tokens(body: &str) -> Option<Vec<Token>> {
    let tokens = code_tokens(body)?;
    let mut out = Vec::new();
    let mut depth = 0;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].tok {
            Tok::LBrace | Tok::LParen | Tok::LBracket => depth += 1,
            Tok::RBrace | Tok::RParen | Tok::RBracket => depth -= 1,
            Tok::Ident(word)
                if depth == 0
                    && matches!(
                        (&**word, tokens.get(i + 1).map(|t| &t.tok)),
                        ("test", Some(Tok::Str(_))) | ("fake", Some(Tok::Ident(_)))
                    )
                    && matches!(tokens.get(i + 2).map(|t| &t.tok), Some(Tok::LBrace)) =>
            {
                i = closing(&tokens, i + 2).map_or(tokens.len(), |end| end + 1);
                continue;
            }
            _ => {}
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    Some(out)
}

/// The index of the token that closes the bracket opening at `open`.
fn closing(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (j, t) in tokens.iter().enumerate().skip(open) {
        match t.tok {
            Tok::LBrace | Tok::LParen | Tok::LBracket => depth += 1,
            Tok::RBrace | Tok::RParen | Tok::RBracket => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// The index of the token that ends a function's signature, whose
/// parameters close at `params_end`: past the result type, its body's `{`,
/// the line's end, or the block's `close`.
fn signature_end(tokens: &[Token], params_end: usize, close: usize) -> usize {
    let mut k = params_end + 1;
    while k < close {
        match tokens[k].tok {
            Tok::LParen | Tok::LBracket => k = closing(tokens, k).unwrap_or(close),
            // `symmetric(a, b)` and `requires Clock` can have lines of their own.
            Tok::Newline if matches!(&tokens[k + 1].tok, Tok::Ident(word) if matches!(&**word, "symmetric" | "requires")) =>
                {}
            Tok::LBrace | Tok::Newline | Tok::Semi => break,
            _ => {}
        }
        k += 1;
    }
    k.min(close)
}

/// Where the signature whose end is token `k` ([`signature_end`]) stops
/// in `body`: after its last token, before any comment.
fn after_signature(body: &str, tokens: &[Token], k: usize) -> usize {
    let last = tokens[k - 1].pos;
    let text = &body[last..tokens[k].pos];
    let code = &text[..text.find("//").unwrap_or(text.len())];
    last + code.trim_end().len()
}

/// The names of the cases of the enums in `tokens`.
fn case_names(tokens: &[Token]) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    for (i, _) in tokens.iter().enumerate().filter(|(_, t)| t.tok == Tok::Enum) {
        let Some(open) = (i..tokens.len()).find(|&k| tokens[k].tok == Tok::LBrace) else {
            continue;
        };
        let mut k = open + 1;
        while k < closing(tokens, open).unwrap_or(tokens.len()) {
            match &tokens[k].tok {
                Tok::LBrace | Tok::LParen | Tok::LBracket => k = closing(tokens, k).unwrap_or(tokens.len()),
                Tok::Ident(name) => _ = names.insert(&**name),
                _ => {}
            }
            k += 1;
        }
    }
    names
}

/// What goes at the end of a contract's signature (its parameters from
/// `open` to `end`, all of it to `k`), so that the checker reads its types:
/// a body, never run, that calls the function itself, as `call`. With what
/// it changes in the file's text: where, and to what.
fn stand_in(
    body: &str,
    tokens: &[Token],
    open: usize,
    end: usize,
    k: usize,
    call: &str,
) -> Vec<(usize, usize, String)> {
    let mut args = Vec::new();
    let mut depth = 0;
    for p in open + 1..end {
        match tokens[p].tok {
            Tok::LBrace | Tok::LParen | Tok::LBracket => depth += 1,
            Tok::RBrace | Tok::RParen | Tok::RBracket => depth -= 1,
            _ => {}
        }
        // Not a field of a record that is a default.
        if depth == 0
            && let (Tok::Ident(a), Some(Tok::Colon)) = (&tokens[p].tok, tokens.get(p + 1).map(|t| &t.tok))
            && &**a != "self"
            && matches!(
                tokens[p - 1].tok,
                Tok::LParen | Tok::Comma | Tok::Newline | Tok::Own
            )
        {
            args.push(format!("{a}: {a}"));
        }
    }
    let mut edits = Vec::new();
    // With no result, it returns Nil, not what the call of itself would
    // make it.
    if tokens.get(end + 1).is_none_or(|t| t.tok != Tok::Arrow) {
        let at = tokens[end].pos + 1;
        edits.push((at, at, " -> Nil".to_string()));
    }
    let at = after_signature(body, tokens, k);
    edits.push((at, at, format!(" {{ {call}({}) }}", args.join(", "))));
    edits
}

/// Take a package file's blocks out of `body` (the file, its header
/// lines blanked): see the module's documentation.
pub fn rewrite(body: &str) -> Result<(String, Exports), String> {
    let tokens = lex(body).map_err(|e| format!("syntax error: {e}"))?;
    let lines: Vec<&str> = body.lines().collect();
    let mut exports = Exports::default();
    // Byte ranges of `body` to replace, in order.
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let err = |line: u32, message: &str| Err(format!("syntax error: line {line}: {message}"));
    // A comment documents the first thing on the line below it.
    let mut claimed = std::collections::HashSet::new();
    let mut doc = |exports: &mut Exports, key: String, line: u32| {
        if claimed.insert(line)
            && let Some(text) = doc_above(&lines, line)
        {
            exports.docs.insert(key, text);
        }
    };
    // The functions of `interface` blocks, which nothing here serves.
    let mut contracts: Vec<(String, String)> = Vec::new();
    // Their resources, each with its block's name, and the blocks' lines.
    let mut contract_resources: Vec<(String, String)> = Vec::new();
    let mut contract_lines = Vec::new();
    let mut depth = 0;
    let mut i = 0;
    while i < tokens.len() {
        let provide = match tokens[i].tok {
            Tok::LBrace | Tok::LParen | Tok::LBracket => {
                depth += 1;
                i += 1;
                continue;
            }
            Tok::RBrace | Tok::RParen | Tok::RBracket => {
                depth -= 1;
                i += 1;
                continue;
            }
            Tok::Provide => true,
            Tok::Interface => false,
            _ => {
                i += 1;
                continue;
            }
        };
        let line = tokens[i].line;
        let (a, word) = if provide {
            ("a", "provide")
        } else {
            ("an", "interface")
        };
        if depth != 0 {
            return err(
                line,
                &format!("{a} {word} block goes at the top level of the file"),
            );
        }
        // The block's name, or a path, up to its `{` on the same line.
        let Some(open) = tokens[i..]
            .iter()
            .position(|t| matches!(t.tok, Tok::LBrace | Tok::Newline))
            .map(|p| i + p)
            .filter(|&o| tokens[o].tok == Tok::LBrace)
        else {
            return err(line, &format!("expected {{ on the line of {word}"));
        };
        let head = body[tokens[i].pos + word.len()..tokens[open].pos].trim();
        let kind = match head.contains(':') {
            true if provide => {
                let at = line as usize;
                let path = crate::module::parse_path(head, at, &|why| {
                    format!(
                        "syntax error: line {at}: {why}: provide names a contract of another package as Squire code calls it, like `provide squire:hw/Rng {{`"
                    )
                })?;
                if path.interfaces.len() != 1 || path.interfaces[0].1.is_some() || path.external_id.is_some()
                {
                    return err(
                        line,
                        "a provide block serves one interface, with no `as` or `for`",
                    );
                }
                Kind::Serves(path)
            }
            true => {
                return err(
                    line,
                    "an interface block defines a contract, so it has a name, like interface Rng {: to serve a contract of another package, write provide squire:hw/Rng {",
                );
            }
            false if provide => Kind::Provide,
            false => Kind::Contract,
        };
        let name = match &kind {
            Kind::Serves(path) => crate::module::type_name(&path.interfaces[0].0),
            _ => {
                if open != i + 2 || !matches!(tokens[i + 1].tok, Tok::Ident(_)) {
                    return err(line, &format!("expected {word} Name {{"));
                }
                if !head.starts_with(|c: char| c.is_ascii_uppercase()) {
                    return err(
                        line,
                        &format!(
                            "{a} {word} block is named as a type, so Capitalized: {}",
                            crate::module::type_name(head)
                        ),
                    );
                }
                head.to_string()
            }
        };
        if exports.interfaces.iter().any(|b| b.name == name) {
            return err(line, &format!("the file has two blocks named {name}"));
        }
        exports.lines.insert(name.clone(), line);
        doc(&mut exports, name.clone(), line);
        let Some(close) = closing(&tokens, open) else {
            return err(line, &format!("{word} {head} has no closing }}"));
        };
        // `provide Todos {` -> `record Todos {}`, keeping any line breaks
        // in it, and the closing brace goes.
        let span = &body[tokens[i].pos..=tokens[open].pos];
        let breaks = "\n".repeat(span.matches('\n').count());
        let marker = edits.len();
        edits.push((
            tokens[i].pos,
            tokens[open].pos + 1,
            format!("record {name} {{}};{breaks}"),
        ));
        let index = exports.interfaces.len();
        let mut block = Interface {
            name: name.clone(),
            kind,
            fns: Vec::new(),
            methods: Vec::new(),
            code: Vec::new(),
            line,
        };
        let mut j = open + 1;
        while j < close {
            let token = &tokens[j];
            match &token.tok {
                Tok::Newline | Tok::Semi => {
                    j += 1;
                    continue;
                }
                Tok::Ident(word) if &**word == "async" && tokens[j + 1].tok == Tok::Fn => {
                    if !matches!(block.kind, Kind::Contract) {
                        return err(
                            token.line,
                            "whether a function here can wait follows from its code: write fn, without async (only an interface block, which has no code, says it)",
                        );
                    }
                    let named = |t: &Token| match &t.tok {
                        Tok::Ident(name) => name.to_string(),
                        _ => String::new(),
                    };
                    let mut full = named(&tokens[j + 2]);
                    if tokens[j + 3].tok == Tok::Dot {
                        full = format!("{full}.{}", named(&tokens[j + 4]));
                    } else {
                        full = format!("{name}.{full}");
                    }
                    let plain = |t: &[Token]| {
                        matches!(t[0].tok, Tok::Record | Tok::Enum)
                            && full.split_once('.').is_some_and(|(ty, _)| named(&t[1]) == ty)
                    };
                    if tokens[open..close].windows(2).any(plain) {
                        return err(
                            token.line,
                            &format!(
                                "whether {full} can wait follows from its code: write fn, without async"
                            ),
                        );
                    }
                    exports.waits.insert(full);
                    // As long, so that columns stay.
                    edits.push((token.pos, token.pos + word.len(), " ".repeat(word.len())));
                    j += 1;
                    continue;
                }
                Tok::Fn
                    if matches!(
                        (
                            tokens.get(j + 1).map(|t| &t.tok),
                            tokens.get(j + 2).map(|t| &t.tok),
                            tokens.get(j + 3).map(|t| &t.tok),
                        ),
                        (Some(Tok::Ident(ty)), Some(Tok::Dot), Some(Tok::Ident(_)))
                            if ty.starts_with(|c: char| c.is_ascii_uppercase())
                    ) =>
                {
                    // `fn Counter.add(...)`: a function of a class or
                    // resource of the block, a WIT resource's.
                    let (Tok::Ident(ty), Tok::Ident(f)) = (&tokens[j + 1].tok, &tokens[j + 3].tok) else {
                        unreachable!("matched above")
                    };
                    let twice = block.methods.iter().any(|(t, g, _)| t == &**ty && g == &**f)
                        || block.code.iter().any(|c| c.ty == **ty && c.name == **f);
                    if twice {
                        return err(token.line, &format!("{name} has two functions named {ty}.{f}"));
                    }
                    let is_plain = tokens[open..close].windows(2).any(|w| {
                        matches!(w[0].tok, Tok::Record | Tok::Enum)
                            && matches!(&w[1].tok, Tok::Ident(name) if name == ty)
                    });
                    if is_plain {
                        doc(&mut exports, format!("{ty}.{f}"), token.line);
                        let brace = (j + 4..close)
                            .find(|&k| tokens[k].tok == Tok::LParen)
                            .and_then(|k| closing(&tokens, k))
                            .map(|k| signature_end(&tokens, k, close))
                            .filter(|&k| k < close && tokens[k].tok == Tok::LBrace);
                        let Some(brace) = brace else {
                            return err(
                                token.line,
                                &format!(
                                    "{ty}.{f} has no body: {ty} is no resource, so its functions run in whoever calls them, and their code is part of the contract"
                                ),
                            );
                        };
                        let end = closing(&tokens, brace).unwrap_or(close);
                        block.code.push(Carried {
                            ty: ty.to_string(),
                            name: f.to_string(),
                            source: unindented(&body[token.pos..=tokens[end].pos], token.col as usize - 1),
                        });
                        j = end + 1;
                        continue;
                    }
                    block.methods.push((ty.to_string(), f.to_string(), token.line));
                    doc(&mut exports, format!("{ty}.{f}"), token.line);
                    let Some(params_open) = (j + 4..close).find(|&k| tokens[k].tok == Tok::LParen) else {
                        return err(token.line, "expected the parameters");
                    };
                    let Some(params_end) = closing(&tokens, params_open) else {
                        return err(token.line, "the parameters have no closing )");
                    };
                    let k = signature_end(&tokens, params_end, close);
                    let has_body = k < close && tokens[k].tok == Tok::LBrace;
                    match (&block.kind, has_body) {
                        (Kind::Contract, true) => {
                            return err(
                                token.line,
                                &format!(
                                    "an interface is a contract, so {ty}.{f} has no body here: to define and serve it, write provide {name} {{ ... }}"
                                ),
                            );
                        }
                        (Kind::Contract, false) => {
                            if &**f == "drop" {
                                return err(
                                    token.line,
                                    &format!(
                                        "{ty}.drop is not the contract's: a {ty} drops when its handle goes, and whoever serves it says what that does"
                                    ),
                                );
                            }
                            let first = match tokens[params_open + 1].tok {
                                Tok::Own => params_open + 2,
                                _ => params_open + 1,
                            };
                            let method = matches!(&tokens[first].tok, Tok::Ident(p) if &**p == "self");
                            let call = match method {
                                true => format!("self.{f}"),
                                false => format!("{ty}.{f}"),
                            };
                            edits.extend(stand_in(body, &tokens, params_open, params_end, k, &call));
                            j = k;
                        }
                        (_, false) => {
                            return err(
                                token.line,
                                &format!("{ty}.{f} has no body: a provide block serves its functions"),
                            );
                        }
                        (_, true) => j = closing(&tokens, k).unwrap_or(close) + 1,
                    }
                    continue;
                }
                Tok::Fn => {
                    let (Some(Tok::Ident(f)), Some(Tok::LParen | Tok::Lt)) = (
                        tokens.get(j + 1).map(|t| &t.tok),
                        tokens.get(j + 2).map(|t| &t.tok),
                    ) else {
                        return err(
                            token.line,
                            &format!(
                                "a function of {name} is named plainly, like fn add(...), and called {name}.add(...)"
                            ),
                        );
                    };
                    if block.fns.iter().any(|(g, _)| g == &**f) {
                        return err(token.line, &format!("{name} has two functions named {f}"));
                    }
                    block.fns.push((f.to_string(), token.line));
                    doc(&mut exports, format!("{name}.{f}"), token.line);
                    edits.push((tokens[j + 1].pos, tokens[j + 1].pos, format!("{name}.")));
                    let Some(params_open) = (j + 2..close).find(|&k| tokens[k].tok == Tok::LParen) else {
                        return err(token.line, "expected the parameters");
                    };
                    let Some(params_end) = closing(&tokens, params_open) else {
                        return err(token.line, "the parameters have no closing )");
                    };
                    let k = signature_end(&tokens, params_end, close);
                    let has_body = k < close && tokens[k].tok == Tok::LBrace;
                    match (&block.kind, has_body) {
                        (Kind::Contract, true) => {
                            return err(
                                token.line,
                                &format!(
                                    "an interface is a contract, so {f} has no body here: to define and serve it, write provide {name} {{ ... }}"
                                ),
                            );
                        }
                        (Kind::Contract, false) => {
                            let call = format!("{name}.{f}");
                            edits.extend(stand_in(body, &tokens, params_open, params_end, k, &call));
                            contracts.push((name.clone(), f.to_string()));
                            j = k;
                        }
                        (_, false) => {
                            return err(
                                token.line,
                                &format!(
                                    "{name}.{f} has no body: a provide block serves its functions, so each has its code (a contract alone is interface {name} {{ ... }})"
                                ),
                            );
                        }
                        (_, true) => j = closing(&tokens, k).unwrap_or(close) + 1,
                    }
                    continue;
                }
                Tok::Record | Tok::Enum if matches!(block.kind, Kind::Serves(_)) => {
                    return err(
                        token.line,
                        &format!(
                            "{name}'s types come with its contract: a provide block for another package's interface holds only functions, and the classes and resources it hands out"
                        ),
                    );
                }
                Tok::Record | Tok::Enum => {
                    let record = token.tok == Tok::Record;
                    let Some(Tok::Ident(ty)) = tokens.get(j + 1).map(|t| &t.tok) else {
                        return err(token.line, "expected the type's name");
                    };
                    let ty = ty.to_string();
                    exports.types.push((ty.clone(), index));
                    exports.lines.insert(ty.clone(), token.line);
                    doc(&mut exports, ty.clone(), token.line);
                    // Its fields' or cases' lines, for their docs.
                    let Some(type_open) = (j + 2..close).find(|&k| tokens[k].tok == Tok::LBrace) else {
                        return err(token.line, &format!("expected {{ after {ty}"));
                    };
                    let type_close = closing(&tokens, type_open).unwrap_or(close);
                    let mut inner = 0;
                    // The case whose named fields it is in.
                    let mut case = None;
                    for k in type_open + 1..type_close {
                        match &tokens[k].tok {
                            Tok::LBrace | Tok::LParen => inner += 1,
                            Tok::RBrace | Tok::RParen => inner -= 1,
                            Tok::Ident(member) if inner == 0 => {
                                let next = tokens.get(k + 1).map(|t| &t.tok);
                                let is_member = match record {
                                    true => next == Some(&Tok::Colon),
                                    false => {
                                        matches!(tokens[k - 1].tok, Tok::LBrace | Tok::Comma | Tok::Newline)
                                    }
                                };
                                if is_member {
                                    doc(&mut exports, format!("{ty}.{member}"), tokens[k].line);
                                    case = (next == Some(&Tok::LBrace)).then_some(member);
                                }
                            }
                            Tok::Ident(field)
                                if inner == 1
                                    && let Some(case) = case
                                    && tokens.get(k + 1).is_some_and(|t| t.tok == Tok::Colon) =>
                            {
                                doc(&mut exports, format!("{ty}.{case}.{field}"), tokens[k].line);
                            }
                            _ => {}
                        }
                    }
                    j = type_close + 1;
                    continue;
                }
                Tok::Class | Tok::Resource => {
                    let Some(Tok::Ident(ty)) = tokens.get(j + 1).map(|t| &t.tok) else {
                        return err(token.line, "expected the type's name");
                    };
                    let ty = ty.to_string();
                    exports.types.push((ty.clone(), index));
                    exports.lines.insert(ty.clone(), token.line);
                    doc(&mut exports, ty.clone(), token.line);
                    if matches!(block.kind, Kind::Contract) {
                        if token.tok == Tok::Class {
                            return err(
                                token.line,
                                &format!(
                                    "an interface hands out a {ty} as a handle, so write resource {ty}: whoever serves it can make it a class"
                                ),
                            );
                        }
                        if !matches!(tokens[j + 2].tok, Tok::Newline | Tok::Semi | Tok::RBrace) {
                            return err(
                                token.line,
                                &format!(
                                    "an interface is a contract, so its resource is only a name, resource {ty}, and its functions, like fn {ty}.close(self): its fields are for whoever serves it"
                                ),
                            );
                        }
                        let end = tokens[j + 1].pos + ty.len();
                        edits.push((end, end, " {}".into()));
                        contract_resources.push((ty, name.clone()));
                        j += 2;
                        continue;
                    }
                    // Its fields are its own: a WIT resource has none.
                    let Some(type_open) = (j + 2..close).find(|&k| tokens[k].tok == Tok::LBrace) else {
                        return err(token.line, &format!("expected {{ after {ty}"));
                    };
                    j = closing(&tokens, type_open).unwrap_or(close) + 1;
                    continue;
                }
                _ => {
                    return err(
                        token.line,
                        &format!(
                            "{word} {head} holds only its types and functions, like fn add(text: Str) -> Item: put other code outside it"
                        ),
                    );
                }
            }
        }
        edits.push((tokens[close].pos, tokens[close].pos + 1, " ".into()));
        let mut its_types = exports
            .types
            .iter()
            .filter(|(_, b)| *b == index)
            .map(|(t, _)| t)
            .peekable();
        let serves = matches!(block.kind, Kind::Serves(_));
        // Another package's interface can hand out a resource with no
        // functions, or one with the interface's own name, which is then
        // the type its functions are static functions of.
        let only_resources = serves && its_types.peek().is_some();
        if serves && its_types.any(|t| *t == name) {
            edits[marker].2 = breaks;
        }
        if block.fns.is_empty() && block.methods.is_empty() && block.served() && !only_resources {
            return err(line, &format!("provide {head} has no functions to serve"));
        }
        if matches!(block.kind, Kind::Contract) {
            contract_lines.push(line..=tokens[close].line);
        }
        exports.interfaces.push(block);
        i = close + 1;
    }
    // A contract's function has no code here, so the file cannot call it.
    if !(contracts.is_empty() && contract_resources.is_empty())
        && let Some(all) = code_tokens(body)
    {
        // Nor has it any of a contract's resources: only contracts name
        // them. (A case may have the name too: `wit` checks the types of
        // what the file serves.)
        let cases = case_names(&tokens);
        for t in &all {
            if let Tok::Ident(ty) = &t.tok
                && !cases.contains(&**ty)
                && let Some((_, iface)) = contract_resources.iter().find(|(r, _)| **r == **ty)
                && !contract_lines.iter().any(|lines| lines.contains(&t.line))
            {
                return err(
                    t.line,
                    &format!(
                        "{ty} is a resource of a contract only (interface {iface}): nothing here serves it, so only an interface block can name it"
                    ),
                );
            }
        }
        for w in all.windows(3) {
            if let (Tok::Ident(ty), Tok::Dot, Tok::Ident(f)) = (&w[0].tok, &w[1].tok, &w[2].tok)
                && contracts.iter().any(|(c, g)| **c == **ty && **g == **f)
            {
                return err(
                    w[0].line,
                    &format!(
                        "{ty}.{f} is a contract only (interface {ty}): nothing here serves it, so the file cannot call it"
                    ),
                );
            }
        }
    }
    let mut out = body.to_string();
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    for (start, end, text) in &edits {
        let old = &body[*start..*end];
        let longer = text.chars().count() as i64 - old.chars().count() as i64;
        if old.contains('\n') || text.contains('\n') || longer == 0 {
            continue;
        }
        let line_start = body[..*start].rfind('\n').map_or(0, |i| i + 1);
        exports.shifts.push((
            body[..*start].matches('\n').count() as u32 + 1,
            body[line_start..*end].chars().count() as u32 + 1,
            longer,
        ));
    }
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
                    if exports.types.iter().any(|(t, _)| *t == *def.name) {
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
                    TypeBody::Class(_) | TypeBody::Resource(_) => false,
                }
            }
            TypeExpr::Fn(..) => false,
            TypeExpr::Tuple(parts) => parts.iter().any(|p| self.has_stream(p, seen)),
        }
    }

    /// The types each exported type's fields or cases hold.
    fn holds(&self, def: &TypeDef) -> Vec<String> {
        let mut out = Vec::new();
        match &def.body {
            TypeBody::Record(fields) => fields.iter().for_each(|(_, t)| self.named(t, &mut out)),
            TypeBody::Enum(cases) => cases
                .iter()
                .flat_map(|(_, holds)| holds.types())
                .for_each(|t| self.named(t, &mut out)),
            TypeBody::Class(_) | TypeBody::Resource(_) => {}
        }
        out
    }

    /// `ty` in WIT, for what `context` says.
    fn wit_type(&self, ty: &TypeExpr, context: &str) -> Result<String, String> {
        let wrong = |why: &str| Err(format!("{context}: {why}"));
        match ty {
            TypeExpr::Fn(..) => wrong("a function value cannot cross a component boundary"),
            TypeExpr::Tuple(parts) => {
                let parts: Vec<String> = parts
                    .iter()
                    .map(|t| self.wit_type(t, context))
                    .collect::<Result<_, _>>()?;
                Ok(format!("tuple<{}>", parts.join(", ")))
            }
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
                    (name, 0) if self.types.contains_key(name) => wit_name(name)?,
                    (name, 0) if self.defined.contains(name) => {
                        return wrong(&format!(
                            "{name} is the file's own type, outside every block: a type a contract uses goes inside its interface or provide block"
                        ));
                    }
                    (name, _) => return wrong(&format!("{name} is not a type a component can pass")),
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

    /// The code of the functions of the record or enum `ty`, as more of its
    /// documentation.
    fn functions(&self, out: &mut String, ty: &str, indent: &str) {
        let blocks = self.exports.interfaces.iter();
        let mut code = blocks.flat_map(|b| &b.code).filter(|c| c.ty == ty).peekable();
        if code.peek().is_none() {
            return;
        }
        if self.exports.docs.contains_key(ty) {
            _ = writeln!(out, "{indent}///");
        }
        _ = writeln!(out, "{indent}/// {FUNCTIONS}");
        for (i, one) in code.enumerate() {
            let docs = self.exports.docs.get(&format!("{ty}.{}", one.name));
            let docs = docs.into_iter().flat_map(|d| d.lines());
            let docs = docs.map(|line| format!("// {line}").trim_end().to_string());
            let blank = (i > 0).then(String::new);
            for line in blank
                .into_iter()
                .chain(docs)
                .chain(one.source.lines().map(String::from))
            {
                _ = writeln!(out, "{}", format!("{indent}/// {line}").trim_end());
            }
        }
    }

    /// The `fields` of `of` (a record, or a case with named fields) in WIT.
    fn fields(
        &self,
        out: &mut String,
        of: &str,
        fields: &[(Rc<str>, TypeExpr)],
        indent: &str,
    ) -> Result<(), String> {
        for (field, ty) in fields {
            let member = format!("{of}.{field}");
            self.doc(out, &member, indent);
            let ty = self.wit_type(ty, &member)?;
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
        self.functions(out, name, indent);
        let member = |m: &str| format!("{name}.{m}");
        let inner = format!("{indent}  ");
        // The records of an enum's cases with named fields, after it.
        let mut records = String::new();
        match &def.body {
            TypeBody::Record(fields) => {
                if fields.is_empty() {
                    return Err(format!("record {name}: a WIT record needs a field"));
                }
                _ = writeln!(out, "{indent}record {} {{", wit_name(name)?);
                self.fields(out, name, fields, &inner)?;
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
                                wit_name(name)?,
                                wit_name(case)?
                            );
                            _ = writeln!(records, "{indent}record {} {{", wit_name(&record)?);
                            self.fields(&mut records, &member(case), fields, &inner)?;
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
                _ = writeln!(out, "{indent}{kind} {} {{", wit_name(name)?);
                for (case, holds) in cases {
                    self.doc(out, &member(case), &inner);
                    match holds {
                        Holds::One(ty) => {
                            let ty = self.wit_type(ty, &format!("{name}.{case}"))?;
                            _ = writeln!(out, "{inner}{}({ty}),", wit_name(case)?);
                        }
                        Holds::Fields(_) => {
                            let record = wit_name(&format!("{name}{case}"))?;
                            _ = writeln!(out, "{inner}{}({record}),", wit_name(case)?);
                        }
                        Holds::Nothing => _ = writeln!(out, "{inner}{},", wit_name(case)?),
                    }
                }
            }
            TypeBody::Class(_) | TypeBody::Resource(_) => {
                let resource = matches!(def.body, TypeBody::Resource(_));
                _ = writeln!(out, "{indent}resource {} {{", wit_name(name)?);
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
            TypeExpr::Named(name, args) if args.is_empty() => self
                .types
                .get(&**name)
                .filter(|def| matches!(def.body, TypeBody::Class(_) | TypeBody::Resource(_)))
                .and_then(|_| wit_name(name).ok()),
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
        self.reaches(ty)
            .iter()
            .any(|name| matches!(self.types[name.as_str()].body, TypeBody::Resource(_)))
    }

    /// The first resource the exported type `name` is or holds that is a
    /// contract's only, and its block's name.
    fn unserved(&self, name: &str) -> Option<(String, &str)> {
        let ty = TypeExpr::Named(name.into(), Vec::new());
        self.reaches(&ty).into_iter().find_map(|name| {
            let (_, block) = self.exports.types.iter().find(|(t, _)| *t == name)?;
            let block = &self.exports.interfaces[*block];
            let resource = matches!(self.types[name.as_str()].body, TypeBody::Resource(_));
            (resource && !block.served()).then_some((name, block.name.as_str()))
        })
    }

    /// A function's WIT parameters (but `self`) and result (` -> ...`, or
    /// nothing). A class or resource it lends is a `borrow`; one it takes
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
            // What the function lends is a borrow; a resource it takes,
            // or a list or option of them, it takes for good (`own`). A
            // class is shared, so it is only ever lent.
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
                    if !keeps && own != (stream || self.holds_resource(ty)) {
                        return Err(at(match own {
                            true => {
                                format!("{name} is own, so it holds resources of this package's contracts")
                            }
                            false if stream => {
                                format!("{name} is or holds a Stream, which a call gives away: mark it own")
                            }
                            false => format!(
                                "{name} holds resources, which a call cannot lend inside another value: mark it own"
                            ),
                        }));
                    }
                    self.wit_type(ty, &format!("line {line}: {full}'s {name}"))?
                }
            };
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
        Ok((params.join(", "), result))
    }

    /// The constant `value` as the contract's importers know it: with its
    /// names as they come back from WIT, and every field of its records, as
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
            Expr::List(items, _) => Expr::List(all(items)?, Rc::default()),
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
                        Maker::Record(record) => Maker::Record(name(record)?),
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

/// Fail unless the functions of the contracts' records and enums can do with
/// what every component that calls them has: the prelude, and the types that
/// theirs is made of, with their functions. `program` is the file, parsed
/// after [`rewrite`], and `read` parses it again.
pub fn stands_alone(
    exports: &Exports,
    program: &Block,
    read: &dyn Fn() -> Result<Block, String>,
) -> Result<(), String> {
    let contract = Contract::new(exports, program);
    let code = || exports.interfaces.iter().flat_map(|b| &b.code);
    let types: BTreeSet<&str> = code().map(|c| c.ty.as_str()).collect();
    for ty in types {
        let there = contract.reaches(&TypeExpr::Named(ty.into(), Vec::new()));
        let is_theirs = |name: &str| {
            code().any(|c| {
                there.contains(&c.ty)
                    && name.strip_prefix(&c.ty).and_then(|rest| rest.strip_prefix('.')) == Some(&*c.name)
            })
        };
        let mut alone = read()?;
        alone.stmts.retain_mut(|stmt| match &mut stmt.kind {
            StmtKind::Type(def) => {
                if let TypeBody::Class(_) | TypeBody::Resource(_) = def.body {
                    // Another component's: only a handle.
                    let def = Rc::get_mut(def).expect("just parsed");
                    def.body = TypeBody::Resource(Vec::new());
                }
                there.contains(&*def.name)
            }
            StmtKind::Fn(def) => def.name.as_deref().is_some_and(is_theirs),
            _ => false,
        });
        let mut checker = crate::check::Checker::default();
        checker
            .check_program(&crate::parser::prelude())
            .map_err(|e| format!("type error in the prelude: {e}"))?;
        checker.check_program(&alone).map_err(|e| {
            format!(
                "line {}: a function of {ty} runs in whoever calls it, with only the contract's types and the prelude: {}",
                e.line, e.message
            )
        })?;
    }
    Ok(())
}

/// The WIT package of a package file's `interface` and `provide Name`
/// blocks, if it has any: `package` is its line, `program` the file
/// parsed after [`rewrite`], `suspends` whether the function of this
/// global name (`Todos.add`) can suspend, and `source` the file's path,
/// for the header. Each block's types go in its interface, and another
/// interface that uses one has a `use` line for it.
pub fn wit(
    package: &Package,
    exports: &Exports,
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
    let contract = Contract::new(exports, program);
    let owner: HashMap<&str, usize> = exports.types.iter().map(|(t, o)| (t.as_str(), *o)).collect();
    let mut out = format!(
        "{GENERATED} {source} by squire-mkimage (squire-mkimage wit). Do not edit:\n// change {source} and run it again.\npackage {package};\n"
    );
    for (index, iface) in exports.interfaces.iter().enumerate() {
        if !iface.generated() {
            continue;
        }
        let own: Vec<&String> = exports
            .types
            .iter()
            .filter(|(_, o)| *o == index)
            .map(|(t, _)| t)
            .collect();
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
                    "line {line}: {ty}.{f}: a function of a type in {} {} is one of its own types",
                    if iface.served() { "provide" } else { "interface" },
                    iface.name,
                ));
            }
        }
        // The types its functions and its own types name.
        let mut needed = Vec::new();
        for (f, _) in &iface.fns {
            if let Some(def) = contract.fns.get(format!("{}.{f}", iface.name).as_str()) {
                for p in &def.params {
                    if let Some(t) = &p.ty {
                        contract.named(t, &mut needed);
                    }
                }
                if let Some(t) = &def.ret {
                    contract.named(t, &mut needed);
                }
            }
        }
        for (ty, f, _) in &iface.methods {
            if let Some(def) = contract.fns.get(format!("{ty}.{f}").as_str()) {
                for p in &def.params {
                    if let Some(t) = &p.ty {
                        contract.named(t, &mut needed);
                    }
                }
                if let Some(t) = &def.ret {
                    contract.named(t, &mut needed);
                }
            }
        }
        for ty in &own {
            needed.extend(contract.holds(contract.types[ty.as_str()]));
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
        // Another block's types, by that block.
        let mut uses: std::collections::BTreeMap<usize, BTreeSet<String>> = Default::default();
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
                uses.entry(o).or_default().insert(wit_name(ty)?);
            }
        }
        out.push('\n');
        contract.doc(&mut out, &iface.name, "");
        _ = writeln!(out, "interface {} {{", wit_name(&iface.name)?);
        let mut first = true;
        for (o, types) in &uses {
            let types: Vec<&str> = types.iter().map(String::as_str).collect();
            _ = writeln!(
                out,
                "  use {}.{{{}}};",
                wit_name(&exports.interfaces[*o].name)?,
                types.join(", ")
            );
            first = false;
        }
        // Whether the function `f` waits, so that it is async in WIT.
        let served = iface.served();
        let suspending = |f: &str| {
            let waits = match served {
                true => suspends(f),
                false => exports.waits.contains(f),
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
        // WIT names an interface's types and functions alike.
        let mut types: Vec<String> = own.iter().map(|t| wit_name(t)).collect::<Result<_, _>>()?;
        for ty in &own {
            if let TypeBody::Enum(cases) = &contract.types[ty.as_str()].body {
                for (case, _) in cases.iter().filter(|(_, h)| matches!(h, Holds::Fields(_))) {
                    types.push(wit_name(&format!("{ty}{case}"))?);
                }
            }
        }
        types.extend(uses.values().flatten().cloned());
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
    fn errors_keep_their_columns_in_provide_blocks() {
        let file = "provide Todos {\n    fn add(x: Int) -> Int { x + \"s\" }\n}\n";
        let (code, exports) = rewrite(file).unwrap();
        assert!(code.contains("fn Todos.add(x: Int)"), "{code}");
        let found = crate::diag::check_program(&code);
        assert_eq!(found.len(), 1, "{found:?}");
        let d = &found[0];
        let col = unshift(&exports.shifts, d.line, d.col);
        // The `+`, where it is in the file.
        assert_eq!((d.line, col), (2, 31));
        // In what the rewrite put in: where that is.
        assert_eq!(unshift(&exports.shifts, 2, 10), 8);
        assert_eq!(unshift(&exports.shifts, 2, 5), 5);
        // A change that makes the line shorter.
        let file = "provide   Todos   { fn add(x: Int) -> Int { x + \"s\" } }\n";
        let (code, exports) = rewrite(file).unwrap();
        let found = crate::diag::check_program(&code);
        assert_eq!(found.len(), 1, "{found:?}");
        let d = &found[0];
        assert_eq!(unshift(&exports.shifts, d.line, d.col), 47, "{code}");
    }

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
