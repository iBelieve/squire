//! Fixes: the edits that do what an error asks, for `squire fix`, and for
//! tools that read `squire check --json`.
//!
//! Only some errors have one: those where what to write follows from the
//! error, and leaves what the program does as it was. An error with a
//! choice in it (copy the list, or take it with `own`) has none, nor does
//! one that is likely to have found a mistake, which its fix would hide: a
//! dropped `Result` or `s.trim()`, or arguments that look swapped.
//!
//! [`of`] works from an error as `squire check` prints it (its place and its
//! message) and the text of its file, split into tokens. So the checker
//! knows nothing of fixes, and one that finds other code than it expects
//! gives none.

use crate::diag::{Diagnostic, Kind};
use crate::front;
use crate::lexer::{Piece, Pos, Tok, lex};
use std::ops::Range;
use std::rc::Rc;

/// What to write instead of the text from `start` to `end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub start: Pos,
    /// Where the text that goes ends: `start`, if none does.
    pub end: Pos,
    pub text: String,
}

/// The edits that fix one error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fix {
    /// What they do, like `name it _x`.
    pub title: String,
    /// In order, none touching another.
    pub edits: Vec<Edit>,
}

/// The fix for `error`, in the file that holds `text`, if it has one. The
/// error's line is the file's own ([`crate::package::Source::place`]).
pub fn of(error: &Diagnostic, text: &str) -> Option<Fix> {
    if error.kind != Kind::Type {
        return None;
    }
    let at = Pos::new(error.line, error.col);
    let message = error.message.as_str();
    let (title, edits) = match error.code {
        "unused-name" => unused_name(&Code::at(text, at)?, between(message, "", " is never used")?)?,
        "var-never-changes" => {
            let code = Code::at(text, at)?;
            code.is(code.here, &Tok::Var).then_some(())?;
            (
                "make it a let".into(),
                vec![(code.range(code.here), "let".into())],
            )
        }
        "use-const" => {
            let code = Code::at(text, at)?;
            // After its `pub`, if it has one.
            let at = if code.is(code.here, &Tok::Pub) {
                code.here + 1
            } else {
                code.here
            };
            code.is(at, &Tok::Let).then_some(())?;
            ("make it a const".into(), vec![(code.range(at), "const".into())])
        }
        "unused-value" => unused_value(&Code::at(text, at)?, message)?,
        "argument-names" => argument_name(&Code::at(text, at)?, message)?,
        "needs-await" => needs_await(&Code::at(text, at)?, message)?,
        "undefined" => match message.contains("; to use a module's, add ") {
            true => add_use(text, message)?,
            false => case_dot(&Code::at(text, at)?, message)?,
        },
        "module-use" if message.contains("add `use ") => add_use(text, message)?,
        "module-use" => remove_use(text, error.line, message)?,
        _ => return None,
    };
    let edits = edits.into_iter().map(|(range, new)| Edit {
        start: pos_of(text, range.start),
        end: pos_of(text, range.end),
        text: new,
    });
    let fix = Fix {
        title,
        edits: edits.collect(),
    };
    // Whatever a file holds, a fix leaves one that parses (a module, if not
    // a file on its own).
    let (fixed, _) = apply(text, std::slice::from_ref(&fix));
    front::parses(&fixed).then_some(fix)
}

/// `text` with the edits of `fixes` made, and which of the fixes those are.
/// One that touches what an earlier one changes is left out: it may be
/// wrong by then, so check the new text for what is still to fix.
pub fn apply(text: &str, fixes: &[Fix]) -> (String, Vec<usize>) {
    let mut made: Vec<(Range<usize>, &str)> = Vec::new();
    let mut which = Vec::new();
    for (i, fix) in fixes.iter().enumerate() {
        let edits: Option<Vec<_>> = fix
            .edits
            .iter()
            .map(|e| Some((offset(text, e.start)?..offset(text, e.end)?, e.text.as_str())))
            .collect();
        let Some(edits) = edits else { continue };
        let touches = |a: &Range<usize>| made.iter().any(|(b, _)| a.start <= b.end && b.start <= a.end);
        if !edits.iter().any(|(range, _)| touches(range)) {
            made.extend(edits);
            which.push(i);
        }
    }
    made.sort_by_key(|(range, _)| range.start);
    let mut out = String::new();
    let mut done = 0;
    for (range, new) in made {
        out.push_str(&text[done..range.start]);
        out.push_str(new);
        done = range.end;
    }
    out.push_str(&text[done..]);
    (out, which)
}

/// What a fix does, and its edits: a range of bytes, and what goes there.
type Edits = (String, Vec<(Range<usize>, String)>);

/// Where in `text` a place is, in bytes.
fn offset(text: &str, pos: Pos) -> Option<usize> {
    let mut start = 0;
    for _ in 1..pos.line {
        start += text[start..].find('\n')? + 1;
    }
    let line = text[start..].split('\n').next().unwrap_or_default();
    let col = (pos.col as usize).checked_sub(1)?;
    let ends = line.char_indices().map(|(at, _)| at).chain([line.len()]);
    ends.skip(col).map(|at| start + at).next()
}

/// The place of a byte of `text`.
fn pos_of(text: &str, at: usize) -> Pos {
    let before = &text[..at];
    let line = before.rfind('\n').map_or(0, |n| n + 1);
    Pos::new(
        before.matches('\n').count() as u32 + 1,
        before[line..].chars().count() as u32 + 1,
    )
}

/// The part of `text` after the first `before` and up to the next `after`.
fn between<'a>(text: &'a str, before: &str, after: &str) -> Option<&'a str> {
    let rest = text.split_once(before).map(|(_, rest)| rest)?;
    rest.split_once(after).map(|(part, _)| part)
}

/// A file's tokens, or those of the code in one of its strings, and the one
/// an error is at.
struct Code {
    tokens: Vec<(Tok, Range<usize>)>,
    here: usize,
}

impl Code {
    /// The tokens of `code`, which starts at byte `base` of the file.
    fn tokens(code: &str, base: usize) -> Option<Vec<(Tok, Range<usize>)>> {
        let tokens = lex(code).ok()?;
        let ends = tokens.iter().skip(1).map(|t| t.pos).chain([code.len()]);
        let ranges = tokens.iter().zip(ends).map(|(token, next)| {
            // Up to the next token, less the space between (which can have
            // a comment in it, so names and words say their own length).
            let len = match &token.tok {
                Tok::Ident(name) => name.len(),
                Tok::Str(_) | Tok::Interp(_) | Tok::Char(_) | Tok::Int(_) | Tok::Float(_) => {
                    code[token.pos..next].trim_end().len()
                }
                Tok::Newline | Tok::Eof => 0,
                word => word.to_string().len(),
            };
            base + token.pos..base + token.pos + len
        });
        Some(tokens.iter().map(|t| t.tok.clone()).zip(ranges).collect())
    }

    /// The code with a token that starts at `pos`, in a string or not.
    fn at(text: &str, pos: Pos) -> Option<Code> {
        let at = offset(text, pos)?;
        // Code, and where in the file it starts: the file, or then the code
        // in a string.
        let mut code: Rc<str> = text.into();
        let mut base = 0;
        loop {
            let tokens = Code::tokens(&code, base)?;
            if let Some(here) = tokens.iter().position(|(_, range)| range.start == at) {
                return Some(Code { tokens, here });
            }
            // In the last string that starts before it, then.
            let (string, _) = tokens.iter().rfind(|(_, range)| range.start < at)?;
            let Tok::Interp(pieces) = string else { return None };
            let mut inner = pieces.iter().filter_map(|piece| match piece {
                Piece::Code(inner, start) => Some((inner.clone(), base + offset(&code, *start)?)),
                Piece::Text(_) => None,
            });
            (code, base) = inner.rfind(|(_, start)| *start <= at)?;
        }
    }

    fn tok(&self, i: usize) -> Option<&Tok> {
        self.tokens.get(i).map(|(tok, _)| tok)
    }

    fn is(&self, i: usize, tok: &Tok) -> bool {
        self.tok(i) == Some(tok)
    }

    fn is_name(&self, i: usize, name: &str) -> bool {
        matches!(self.tok(i), Some(Tok::Ident(n)) if **n == *name)
    }

    fn range(&self, i: usize) -> Range<usize> {
        self.tokens[i].1.clone()
    }

    /// Nothing, at the start of token `i`: where to put something in.
    fn before(&self, i: usize) -> Range<usize> {
        self.range(i).start..self.range(i).start
    }

    /// The token before `i`, past line ends.
    fn previous(&self, i: usize) -> Option<usize> {
        (0..i).rev().find(|&i| !self.is(i, &Tok::Newline))
    }

    /// The bracket that opens what the one at `close` closes.
    fn open(&self, close: usize) -> Option<usize> {
        let mut depth = 0;
        (0..=close).rev().find(|&i| {
            depth += closes(&self.tokens[i].0) as i32 - opens(&self.tokens[i].0) as i32;
            depth == 0
        })
    }

    /// The first token from `from` on that `ends` holds for and that is in
    /// no brackets opened since, or the bracket that closes those around it.
    fn end(&self, from: usize, ends: impl Fn(&Tok) -> bool) -> Option<usize> {
        let mut depth = 0;
        (from..self.tokens.len()).find(|&i| {
            let tok = &self.tokens[i].0;
            if depth == 0 && (ends(tok) || closes(tok)) {
                return true;
            }
            depth += opens(tok) as i32 - closes(tok) as i32;
            false
        })
    }

    /// Whether what is before the newline at token `i` goes on after it: an
    /// operator, or the `and` between the conditions of an `if` or a `while`.
    fn goes_on(&self, i: usize) -> bool {
        let before = (0..i).rev().find(|&i| !self.is(i, &Tok::Newline));
        self.is(i, &Tok::Newline) && before.is_some_and(|i| !self.ends_value(i) || self.is_name(i, "and"))
    }

    /// Where the value that ends with token `end` starts, or the call of the
    /// function or method named there: at `a` for the `f` of `a.b(1)?.f()`.
    fn start(&self, mut end: usize) -> Option<usize> {
        loop {
            // A call's or an index's brackets come right after what they
            // are of.
            loop {
                match self.tok(end) {
                    Some(Tok::Question) => end = self.previous(end)?,
                    Some(Tok::RParen | Tok::RBracket) => {
                        let open = self.open(end)?;
                        match open.checked_sub(1).filter(|&of| self.ends_value(of)) {
                            Some(of) => end = of,
                            None => return Some(open),
                        }
                    }
                    Some(Tok::RBrace) => return None,
                    _ => break,
                }
            }
            let Some(dot) = self.previous(end).filter(|&dot| self.is(dot, &Tok::Dot)) else {
                return Some(end);
            };
            match self.previous(dot).filter(|&value| self.ends_value(value)) {
                Some(value) => end = value,
                // A case: `.Some(x).f()`.
                None => return Some(dot),
            }
        }
    }

    /// Where the braces around token `i` open, the innermost first.
    fn braces(&self, i: usize) -> impl Iterator<Item = usize> {
        let mut depth = 0;
        (0..i).rev().filter(move |&i| {
            let tok = &self.tokens[i].0;
            depth += closes(tok) as i32 - opens(tok) as i32;
            let around = depth < 0;
            depth = depth.max(0);
            around && self.is(i, &Tok::LBrace)
        })
    }

    /// Whether the tokens in `range` name `name`, in a string's code too (not
    /// as a field or a method).
    fn names(&self, range: Range<usize>, name: &str) -> bool {
        range.into_iter().any(|i| match &self.tokens[i].0 {
            Tok::Ident(n) => **n == *name && !(i > 0 && self.is(i - 1, &Tok::Dot)),
            Tok::Interp(pieces) => pieces.iter().any(|piece| match piece {
                Piece::Code(code, _) => Code::tokens(code, 0).is_some_and(|tokens| {
                    let code = Code { tokens, here: 0 };
                    code.names(0..code.tokens.len(), name)
                }),
                Piece::Text(_) => false,
            }),
            _ => false,
        })
    }

    /// Whether a value can end with token `i`, so that a `.` or a `(` after
    /// it is about that value.
    fn ends_value(&self, i: usize) -> bool {
        matches!(
            self.tok(i),
            Some(
                Tok::Ident(_)
                    | Tok::RParen
                    | Tok::RBracket
                    | Tok::RBrace
                    | Tok::Question
                    | Tok::Str(_)
                    | Tok::Interp(_)
                    | Tok::Char(_)
                    | Tok::Int(_)
                    | Tok::Float(_)
                    | Tok::True
                    | Tok::False
            )
        )
    }
}

fn opens(tok: &Tok) -> bool {
    matches!(tok, Tok::LParen | Tok::LBracket | Tok::LBrace)
}

fn closes(tok: &Tok) -> bool {
    matches!(tok, Tok::RParen | Tok::RBracket | Tok::RBrace)
}

/// `x` becomes `_x` where it is defined.
fn unused_name(code: &Code, name: &str) -> Option<Edits> {
    // The error is at the start of what defines it: a `let` or a `for`, a
    // function (for a parameter), or the pattern of an arm or an `if let`.
    let mut from = code.here + code.is(code.here, &Tok::Pub) as usize;
    let mut names = Vec::new();
    // The tokens where the name means this one.
    let scope;
    if code.is(from, &Tok::Fn) {
        let open = (from..code.tokens.len()).find(|&i| code.is(i, &Tok::LParen))?;
        let close = code.end(open + 1, |_| false)?;
        // Not a name in a default.
        let starts = |i: usize| matches!(code.tokens[i - 1].0, Tok::LParen | Tok::Comma | Tok::Own);
        names.extend((open + 1..close).filter(|&i| code.is_name(i, name) && starts(i)));
        names.truncate(1);
        // The WIT of what a file provides has its parameters' names, and
        // none there starts with a _.
        let provides = |open: usize| {
            let line = (0..open).rev().take_while(|&i| !code.is(i, &Tok::Newline));
            line.into_iter().any(|i| code.is(i, &Tok::Provide))
        };
        if matches!(code.tok(from + 1), Some(Tok::Ident(_))) && code.braces(from).any(provides) {
            return None;
        }
        let body = (close..code.tokens.len()).find(|&i| code.is(i, &Tok::LBrace))?;
        scope = open..code.end(body + 1, |_| false)?;
    } else {
        let var = code.is(from, &Tok::Var);
        from += matches!(code.tok(from)?, Tok::Let | Tok::Var | Tok::For) as usize;
        let to = code.end(from, |tok| matches!(tok, Tok::Assign | Tok::FatArrow | Tok::In))?;
        // The patterns around a `|` each name it.
        let field = |i: usize| i > from && code.is(i + 1, &Tok::Colon);
        names.extend((from..to).filter(|&i| code.is_name(i, name) && !field(i)));
        let is_let = matches!(code.tok(code.here)?, Tok::Let | Tok::Var | Tok::Pub);
        scope = if is_let {
            // Its block.
            let open = code.braces(from).next();
            open.map_or(0, |i| i + 1)..code.end(to + 1, |tok| *tok == Tok::Eof)?
        } else {
            // An arm, or a loop or an if with its blocks.
            let ends = |tok: &Tok| matches!(tok, Tok::Comma | Tok::Newline | Tok::Semi | Tok::Eof);
            let mut end = code.end(to + 1, ends)?;
            while code.goes_on(end) {
                end = code.end(end + 1, ends)?;
            }
            from..end
        };
        // A var that is only assigned has its name in other places too.
        if var && code.names(to..scope.end, name) {
            return None;
        }
    }
    // Another _x there would be defined twice, or hidden.
    if code.names(scope, &format!("_{name}")) {
        return None;
    }
    let edits: Vec<_> = names
        .into_iter()
        .map(|at| {
            // A field's name in a pattern says which field: `P { x }`.
            let mut depth = 0;
            let bracket = (from..at).rev().find(|&i| {
                let tok = &code.tokens[i].0;
                depth += closes(tok) as i32 - opens(tok) as i32;
                depth < 0
            });
            let field = bracket.is_some_and(|i| code.is(i, &Tok::LBrace)) && !code.is(at - 1, &Tok::Colon);
            let new = match field {
                true => format!("{name}: _{name}"),
                false => format!("_{name}"),
            };
            (code.range(at), new)
        })
        .collect();
    (!edits.is_empty()).then(|| (format!("name it _{name}"), edits))
}

/// `let _ =` goes before a call whose value nothing takes.
fn unused_value(code: &Code, message: &str) -> Option<Edits> {
    let (ty, call) = between(message, "the ", " gives is not used")?.rsplit_once(' ')?;
    let here = code.here;
    if ty.contains("Result<") {
        return None;
    }
    // The error is at the statement's start, or at the name or the `?` of
    // its last call.
    let is_first = |i: usize| {
        let before = i.checked_sub(1).map(|i| &code.tokens[i].0);
        before.is_none_or(|tok| matches!(tok, Tok::Newline | Tok::Semi | Tok::LBrace | Tok::RBrace))
    };
    let start = match is_first(here) {
        true => here,
        false => code.start(here).filter(|&start| is_first(start))?,
    };
    // Only what is called for what it does. `x == 1` and `s.trim()` are more
    // likely mistakes, and what a function of the program does is not known
    // here.
    let end = code.end(start, |tok| matches!(tok, Tok::Newline | Tok::Semi | Tok::Eof))?;
    let passes_on = code.is(end - 1, &Tok::Question) && code.start(end - 1) == Some(start);
    let changes = call
        .trim_start_matches('.')
        .strip_suffix("(...)")
        .is_some_and(|name| matches!(name, "remove" | "insert" | "pop" | "at_once"));
    if !(passes_on || changes || code.is(start, &Tok::Await)) {
        return None;
    }
    Some((
        "drop the value with let _ =".into(),
        vec![(code.before(start), "let _ = ".into())],
    ))
}

/// An argument gets its name, or loses the one it cannot have.
fn argument_name(code: &Code, message: &str) -> Option<Edits> {
    let here = code.here;
    if let Some(name) = between(message, "leave out ", ":") {
        let named = code.is_name(here, name) && code.is(here + 1, &Tok::Colon);
        let end = code.tokens.get(here + 2).filter(|_| named)?.1.start;
        let range = code.range(here).start..end;
        return Some((format!("leave out {name}:"), vec![(range, String::new())]));
    }
    let name = between(message, ", as ", ": ...").or_else(|| between(message, "so name it: ", ": ..."))?;
    // The error is at the argument's operator, if it has one: go back to
    // the bracket of the call, or to the comma after the argument before.
    let mut start = here;
    loop {
        let before = code.previous(start)?;
        match code.tok(before)? {
            Tok::Comma => break,
            // A call's, not one around a part of the argument.
            Tok::LParen if before.checked_sub(1).is_some_and(|of| code.ends_value(of)) => break,
            Tok::LParen => start = before,
            tok if opens(tok) => return None,
            tok if closes(tok) => start = code.open(before)?,
            Tok::Semi | Tok::Assign | Tok::FatArrow | Tok::Colon => return None,
            _ => start = before,
        }
    }
    // `copy(to, from)`: one that has the name of the other parameter, or
    // another argument that has this one's, may be swapped.
    let is_end = |tok: &Tok| matches!(tok, Tok::Comma);
    let named = |start: usize, name: &str| {
        let end = code.end(start, is_end)?;
        code.previous(end).filter(|&last| code.is_name(last, name))
    };
    let twin = between(message, &format!("({name} and "), " are of one type");
    if twin.is_some_and(|twin| named(start, twin).is_some()) {
        return None;
    }
    let mut end = code.end(start, is_end)?;
    while code.is(end, &Tok::Comma) {
        if named(end + 1, name).is_some() {
            return None;
        }
        end = code.end(end + 1, is_end)?;
    }
    Some((
        format!("name it {name}:"),
        vec![(code.before(start), format!("{name}: "))],
    ))
}

/// `await` goes before a call, or after a loop's `for`; or out.
fn needs_await(code: &Code, message: &str) -> Option<Edits> {
    let here = code.here;
    // Its author knows whether what it is passed may suspend.
    if message.contains("unless its parameter's type is sync fn") {
        return None;
    }
    if message.contains("remove the `await`") {
        // A loop's error is at its start: `for await x in`, or `in await`.
        let at = match code.is(here, &Tok::For) && !code.is(here + 1, &Tok::Await) {
            true => code.end(here, |tok| *tok == Tok::In)? + 1,
            false => here + code.is(here, &Tok::For) as usize,
        };
        let end = code
            .tokens
            .get(at + 1)
            .filter(|_| code.is(at, &Tok::Await))?
            .1
            .start;
        return Some((
            "remove the await".into(),
            vec![(code.range(at).start..end, String::new())],
        ));
    }
    let start = if message.contains("for await ") {
        (code.is(here, &Tok::For) && !code.is(here + 1, &Tok::Await)).then_some(here + 1)?
    } else {
        let call = matches!(code.tok(here), Some(Tok::Ident(_))) && code.is(here + 1, &Tok::LParen);
        code.start(here).filter(|_| call)?
    };
    Some(("add await".into(), vec![(code.before(start), "await ".into())]))
}

/// An enum's case gets its dot, or its enum's name.
fn case_dot(code: &Code, message: &str) -> Option<Edits> {
    let here = code.here;
    if let Some((_, rest)) = message.split_once(": the case of ") {
        let name = between(rest, " is .", ",")?;
        return code
            .is_name(here, name)
            .then(|| (format!("write .{name}"), vec![(code.before(here), ".".into())]));
    }
    let (owner, name) = message
        .split_once("nothing here says which enum ")
        .and_then(|(_, rest)| rest.split_once(" is a case of: write "))
        .and_then(|(_, new)| new.split_once('.'))?;
    // Not if several have it, nor one the file does not know.
    let known = !name.contains(' ') && code.names(0..code.tokens.len(), owner);
    let is_case = known && code.is(here, &Tok::Dot) && code.is_name(here + 1, name);
    is_case.then(|| {
        (
            format!("write {owner}.{name}"),
            vec![(code.before(here), owner.into())],
        )
    })
}

/// The `use` line a message names goes after the file's others, if it names
/// just one.
fn add_use(text: &str, message: &str) -> Option<Edits> {
    let (_, lines) = message.split_once("add `use ")?;
    let (path, rest) = lines.split_once('`')?;
    if rest.contains('`') {
        return None;
    }
    let tokens = Code::tokens(text, 0)?;
    let code = Code { tokens, here: 0 };
    let starts = |i: usize| {
        i.checked_sub(1)
            .is_none_or(|before| code.is(before, &Tok::Newline))
    };
    let last = (0..code.tokens.len()).rfind(|&i| {
        let i = i + code.is(i, &Tok::Pub) as usize;
        code.is(i, &Tok::Use) && starts(i - code.is(i.wrapping_sub(1), &Tok::Pub) as usize)
    });
    let line_after = |at: usize| text[at..].find('\n').map(|n| at + n + 1);
    let line = format!("use {path}\n");
    let (at, new) = match last {
        Some(last) => {
            let end = code.end(last, |tok| matches!(tok, Tok::Newline | Tok::Eof))?;
            match line_after(code.range(end).start) {
                Some(at) => (at, line),
                None => (text.len(), format!("\n{line}")),
            }
        }
        // Before the first code, and after the line that names what the file is.
        None => {
            let first = (0..code.tokens.len()).find(|&i| !code.is(i, &Tok::Newline))?;
            match code.is_name(first, "world") || code.is_name(first, "package") {
                true => (line_after(code.range(first).start)?, line),
                false => (code.range(first).start, format!("{line}\n")),
            }
        }
    };
    Some((format!("add use {path}"), vec![(at..at, new)]))
}

/// What a file never uses goes out of its `use` line, or the line does.
fn remove_use(text: &str, line: u32, message: &str) -> Option<Edits> {
    let name = between(message, "the file takes ", " from ")
        .filter(|_| message.contains("never uses it"))
        .or_else(|| between(message, "but never calls it (", ".name("))?;
    let start = offset(text, Pos::line(line))?;
    let after = text[start..].find('\n').map_or(text.len(), |n| start + n);
    let tokens = Code::tokens(text, 0)?;
    let code = Code { tokens, here: 0 };
    let end_of = |here| code.end(here, |tok| matches!(tok, Tok::Newline | Tok::Semi | Tok::Eof));
    // The error may be at a name on a later line of its `use`. Its line could
    // have several.
    let mut uses = (0..code.tokens.len()).filter(|&i| {
        code.is(i, &Tok::Use)
            && code.range(i).start < after
            && end_of(i).is_some_and(|end| code.range(end).start >= start)
    });
    let (Some(here), None) = (uses.next(), uses.next()) else {
        return None;
    };
    if here > 0 && code.is(here - 1, &Tok::Pub) {
        return None;
    }
    let end = end_of(here)?;
    // A test may call an interface that the rest of the file does not.
    if message.contains("never calls it") && code.names(end..code.tokens.len(), name) {
        return None;
    }
    let list = (here..end).find(|&i| code.is(i, &Tok::LBrace));
    let whole_line = || {
        let start = code.range(here).start;
        // More on its line stays.
        if code.is(end, &Tok::Semi) && !matches!(code.tok(end + 1), Some(Tok::Newline | Tok::Eof)) {
            let next = code.range(end + 1).start;
            return vec![(start..next, String::new())];
        }
        let after = code.range(end).start;
        let after = text[after..].find('\n').map_or(text.len(), |n| after + n + 1);
        vec![(start..after, String::new())]
    };
    let edits = match list {
        None => whole_line(),
        Some(open) => {
            let close = code.end(open + 1, |_| false)?;
            // Each thing it names: its first token, and the one after it.
            let listed: Vec<usize> = (open + 1..close)
                .filter(|&i| !code.is(i, &Tok::Newline))
                .collect();
            let items = listed.split(|&i| code.is(i, &Tok::Comma));
            let items = items.filter_map(|item| Some(*item.first()?..item.last()? + 1));
            let items: Vec<Range<usize>> = items.collect();
            // The last name is the one the file knows it by.
            let at = items.iter().position(|item| code.is_name(item.end - 1, name))?;
            let bytes = |item: &Range<usize>| code.range(item.start).start..code.range(item.end - 1).end;
            match items.len() {
                1 => whole_line(),
                2 => {
                    let kept = text[bytes(&items[1 - at])].to_string();
                    vec![(code.range(open).start..code.range(close).end, kept)]
                }
                _ => {
                    let range = match items.get(at + 1) {
                        Some(next) => bytes(&items[at]).start..bytes(next).start,
                        None => bytes(&items[at - 1]).end..bytes(&items[at]).end,
                    };
                    vec![(range, String::new())]
                }
            }
        }
    };
    Some((format!("take {name} out of the use line"), edits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::check_program;
    use crate::package::Source;

    /// `code` with the fixes of its errors made, until none is left that has
    /// one, and the codes of the errors that stay.
    fn fixed(code: &str) -> (String, Vec<&'static str>) {
        let types = "enum Hue { Red, Blue(Int), Both { a: Int, b: Int } }\nrecord P { x: Int, y: Int }\n\
                     fn copy(from: Str, to: Str, times: Int = 1) -> Int { print(from + to); times }\n\
                     fn wait(x: Str) -> Str { await yield_now(); x }\n";
        let mut text = format!("{types}{code}\n");
        for _ in 0..20 {
            let source = Source::from(&text);
            let found = check_program(&source);
            let fixes: Vec<Fix> = found.iter().filter_map(|d| source.fix(d)).collect();
            if fixes.is_empty() {
                let text = text.strip_prefix(types).expect("only `code` changes").trim_end();
                return (text.into(), found.iter().map(|d| d.code).collect());
            }
            text = apply(&text, &fixes).0;
        }
        panic!("it never ends: {text}")
    }

    /// Each `before` becomes its `after`, which has no errors.
    fn all_fixed(cases: &[(&str, &str)]) {
        for (before, after) in cases {
            assert_eq!(fixed(before), (after.to_string(), vec![]), "{before}");
        }
    }

    /// Each has errors with no fix, and stays as it is.
    fn left(cases: &[(&str, &str)]) {
        for (code, error) in cases {
            assert_eq!(fixed(code), (code.to_string(), vec![*error]), "{code}");
        }
    }

    #[test]
    fn unused_names_get_their_underscore() {
        all_fixed(&[
            (
                "fn f(a: Int, own b: List<Int>) -> Int { 1 }",
                "fn f(_a: Int, own _b: List<Int>) -> Int { 1 }",
            ),
            (
                "fn f() -> Int { let x: Int = 3; let (a, b) = (1, 2); a }",
                "fn f() -> Int { let _x: Int = 3; let (a, _b) = (1, 2); a }",
            ),
            (
                "fn f(p: P) -> Int { let P { x, y } = p; x }",
                "fn f(p: P) -> Int { let P { x, y: _y } = p; x }",
            ),
            (
                "fn f(p: P) -> Int { let P { x: y, y: x } = p; y }",
                "fn f(p: P) -> Int { let P { x: y, y: _x } = p; y }",
            ),
            (
                "fn f(ps: List<P>) { for P { x, y } in ps { print(x) } }",
                "fn f(ps: List<P>) { for P { x, y: _y } in ps { print(x) } }",
            ),
            (
                "fn f(h: Hue) -> Int { match h { .Red => 1, .Blue(n) | .Both { a: n, .. } => 2 } }",
                "fn f(h: Hue) -> Int { match h { .Red => 1, .Blue(_n) | .Both { a: _n, .. } => 2 } }",
            ),
            (
                "fn f(h: Hue) -> Int { if let .Both { a, b } = h { b } else { 2 } }",
                "fn f(h: Hue) -> Int { if let .Both { a: _a, b } = h { b } else { 2 } }",
            ),
            (
                "fn f(h: Hue) -> Int { match h { .Red => 1, .Blue(_n) => 2, .Both { a: n, .. } => 3 } }",
                "fn f(h: Hue) -> Int { match h { .Red => 1, .Blue(_n) => 2, .Both { a: _n, .. } => 3 } }",
            ),
            (
                "fn f(xs: List<Int>) -> List<Int> { xs.iter().map(fn(x) { 1 }).to_list() }",
                "fn f(xs: List<Int>) -> List<Int> { xs.iter().map(fn(_x) { 1 }).to_list() }",
            ),
        ]);
        // The assignment would need the new name too, and a function that
        // nothing calls has no reason to stay.
        left(&[
            ("fn f() { var x = 1; x = 2 }", "unused-name"),
            ("fn f() { fn g() {} }", "unused-name"),
            // There is a _x that it would replace or hide.
            ("fn f() -> Int { let _x = 5; let x = 1; _x }", "unused-name"),
            ("fn f(_x: Int, x: Int) -> Int { 1 }", "unused-name"),
            (
                "fn f(_x: Int) { for x in [1] { print(\"{_x}\") } }",
                "unused-name",
            ),
            (
                "fn f(o: Option<Int>, _n: Int) -> Int { if let Some(n) = o and\n    _n > 3 { 1 } else { 0 } }",
                "unused-name",
            ),
        ]);
    }

    #[test]
    fn a_var_that_never_changes_becomes_a_let() {
        all_fixed(&[("fn f() -> Int { var x = 1; x }", "fn f() -> Int { let x = 1; x }")]);
    }

    #[test]
    fn dropped_values_say_so_unless_they_hold_an_error() {
        all_fixed(&[
            (
                "fn f(m: Map<Int, Int>) {\n    // Why.\n    m.copy()\n        .remove(1)\n    print(1)\n}",
                "fn f(m: Map<Int, Int>) {\n    // Why.\n    let _ = m.copy()\n        .remove(1)\n    print(1)\n}",
            ),
            (
                "fn f() { await wait(\"a\"); print(1) }",
                "fn f() { let _ = await wait(\"a\"); print(1) }",
            ),
        ]);
        // Where the checker finds it only once it knows the type, the error
        // is at the last call.
        all_fixed(&[
            (
                "fn f(own a: List<Int>, b: Bool) -> Int {\n    var xs = a\n    if b { xs.pop() }\n    xs.len()\n}",
                "fn f(own a: List<Int>, b: Bool) -> Int {\n    var xs = a\n    if b { let _ = xs.pop() }\n    xs.len()\n}",
            ),
            (
                "fn f() -> Result<Nil, Str> { g(1).map_err(fn(e) { e })?; Ok(nil) }\nfn g(x: Int) -> Result<Int, Str> { Ok(x) }",
                "fn f() -> Result<Nil, Str> { let _ = g(1).map_err(fn(e) { e })?; Ok(nil) }\nfn g(x: Int) -> Result<Int, Str> { Ok(x) }",
            ),
        ]);
        left(&[
            (
                "fn f() { g(); print(1) }\nfn g() -> Result<Int, Str> { Ok(1) }",
                "unused-value",
            ),
            // More likely a mistake than a value to drop.
            ("fn f(x: Int) { x == 1; print(1) }", "unused-value"),
            ("fn f(s: Str) { s.trim(); print(s) }", "unused-value"),
            ("fn f() { g(); print(1) }\nfn g() -> Int { 1 }", "unused-value"),
        ]);
    }

    #[test]
    fn arguments_get_their_names() {
        all_fixed(&[
            (
                "fn f(s: Str) -> Int { copy(\"a\" + s, (\"b\" + \"c\") + s, 2) }",
                "fn f(s: Str) -> Int { copy(from: \"a\" + s, to: (\"b\" + \"c\") + s, times: 2) }",
            ),
            (
                "fn f(s: Str) -> Str { \"é {copy(s, \"{copy(s, s)}\")}\" }",
                "fn f(s: Str) -> Str { \"é {copy(from: s, to: \"{copy(from: s, to: s)}\")}\" }",
            ),
            (
                "fn f(g: fn(Int) -> Int) -> Int { await g(x: 1) }",
                "fn f(g: fn(Int) -> Int) -> Int { await g(1) }",
            ),
        ]);
        left(&[
            ("fn f() -> Int { copy(to: \"a\", \"b\") }", "argument-names"),
            // Swapped, by their names.
            (
                "fn f(from: Str, to: Str) -> Int { copy(to, from) }",
                "argument-names",
            ),
            (
                "fn f(x: Str, from: Str) -> Int { copy(x, from) }",
                "argument-names",
            ),
        ]);
    }

    #[test]
    fn await_goes_where_code_can_wait() {
        all_fixed(&[
            (
                "fn f(xs: List<Str>) -> Int { 1 + wait(\"a\").byte_len() * [wait(xs[0])].len() }",
                "fn f(xs: List<Str>) -> Int { 1 + await wait(\"a\").byte_len() * [await wait(xs[0])].len() }",
            ),
            (
                "fn f() { print(\"{wait(\"a\")}\") }",
                "fn f() { print(\"{await wait(\"a\")}\") }",
            ),
            (
                "fn f(xs: List<Str>) { for x in xs.iter().map(fn(x) { wait(x) }) { print(x) } }",
                "fn f(xs: List<Str>) { for await x in xs.iter().map(fn(x) { await wait(x) }) { print(x) } }",
            ),
            ("fn f() { await print(1) }", "fn f() { print(1) }"),
            (
                "fn f(xs: List<Str>) { for await x in xs { print(x) } }",
                "fn f(xs: List<Str>) { for x in xs { print(x) } }",
            ),
            (
                "fn f(xs: List<Str>) { for x in await xs { print(x) } }",
                "fn f(xs: List<Str>) { for x in xs { print(x) } }",
            ),
        ]);
        // It may be meant for a `sync fn`.
        left(&[("fn f(g: fn()) { g() }", "needs-await")]);
    }

    #[test]
    fn cases_get_their_dot() {
        all_fixed(&[
            ("fn f() -> Hue { Blue(1) }", "fn f() -> Hue { .Blue(1) }"),
            (
                "fn f() -> Hue { let h = Red; h }",
                "fn f() -> Hue { let h = Hue.Red; h }",
            ),
        ]);
        left(&[
            // Which of the two is not known.
            (
                "enum Lamp { Red, Off }\nfn f(l: Lamp) -> Bool { let x = .Red; x == l }",
                "undefined",
            ),
            ("fn f() { let x = .Nope; print(1); let _ = x }", "undefined"),
        ]);
    }

    #[test]
    fn use_lines_come_and_go() {
        let a = "pub fn f() -> Int { 1 }\npub fn g() -> Int { 2 }\npub fn h() -> Int { 3 }\npub fn i() -> Int { 4 }\n";
        let fixed = |main: &str| {
            let mut text = main.to_string();
            loop {
                let files = [
                    ("package.sqd", "package: \"squire:p@0.1.0\""),
                    ("main.sq", &text),
                    ("a.sq", a),
                ];
                let source = Source::of_files("p", &files).unwrap();
                let found = check_program(&source);
                let fixes: Vec<Fix> = found.iter().filter_map(|d| source.fix(d)).collect();
                if fixes.is_empty() {
                    assert_eq!(found, [], "{text}");
                    return text;
                }
                text = apply(&text, &fixes).0;
            }
        };
        for (before, after) in [
            ("// P.\nuse @/a/f\nprint(1)", "// P.\nprint(1)"),
            ("use @/a/{f, g}\nprint(g())", "use @/a/g\nprint(g())"),
            (
                "use @/a/{f, g, h}\nprint(g() + h())",
                "use @/a/{g, h}\nprint(g() + h())",
            ),
            (
                "use @/a/{\n    f,\n    g,\n    h as i,\n}\nprint(f() + g())",
                "use @/a/{\n    f,\n    g,\n}\nprint(f() + g())",
            ),
            ("use @/a/{f, g}\nprint(1)", "print(1)"),
            ("use @/a/f; print(1)\nprint(2)", "print(1)\nprint(2)"),
            ("// P.\nprint(f())", "// P.\nuse @/a/f\n\nprint(f())"),
            (
                "use @/a/f // One.\n\nprint(f() + g())",
                "use @/a/f // One.\nuse @/a/g\n\nprint(f() + g())",
            ),
        ] {
            assert_eq!(fixed(before), after);
        }
    }

    #[test]
    fn a_fix_that_touches_another_waits() {
        let edit = |from, to, text: &str| Edit {
            start: Pos::new(2, from),
            end: Pos::new(2, to),
            text: text.into(),
        };
        let fix = |edits: &[Edit]| Fix {
            title: String::new(),
            edits: edits.to_vec(),
        };
        let fixes = [
            fix(&[edit(4, 5, "X"), edit(1, 1, ">")]),
            fix(&[edit(2, 3, "Y"), edit(5, 6, "Z")]),
            fix(&[edit(6, 7, "<")]),
            // No such place.
            fix(&[edit(9, 9, "!")]),
        ];
        assert_eq!(
            apply("é\néabcde\né", &fixes),
            ("é\n>éabXd<\né".into(), vec![0, 2])
        );
    }
}
