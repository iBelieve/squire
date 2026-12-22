//! Source text to tokens.
//!
//! Newlines end statements, so the lexer keeps them as tokens, except
//! inside parentheses and brackets, where a line can go on. Inside braces
//! (a block) they count again.
//!
//! A string with `{expr}` in it is interpolated: the lexer keeps each
//! piece of code as text, for the parser to parse.

use std::fmt;
use std::rc::Rc;

/// A token.
#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// An integer literal: its type comes from where it is used (`Int`
    /// unless something says otherwise), so it can be as big as a `U64`.
    Int(u64),
    Float(f64),
    /// A character literal: `'a'`, `'\n'`.
    Char(char),
    Str(Rc<str>),
    Ident(Rc<str>),
    /// A string with code in it: `"hello, {name}"`.
    Interp(Rc<[Piece]>),
    // Keywords.
    Let,
    Var,
    Record,
    Class,
    Resource,
    Own,
    Enum,
    Trait,
    Impl,
    /// `pub`: before what a module lets others use (`crate::package`).
    Pub,
    /// `use`: only in a file's first lines (`crate::module::header`),
    /// which take it out before the parser sees the file.
    Use,
    /// `provide` and `interface`: a top-level block of a package file
    /// (`crate::export`, which takes them out before the parser sees it).
    Provide,
    Interface,
    Match,
    Await,
    Fn,
    If,
    Else,
    While,
    For,
    In,
    Return,
    Yield,
    Break,
    Continue,
    True,
    False,
    Nil,
    // Punctuation.
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Semi,
    Dot,
    DotDot,
    Arrow,
    FatArrow,
    Question,
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    AmpAssign,
    PipeAssign,
    CaretAssign,
    ShlAssign,
    ShrAssign,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Amp,
    Pipe,
    Caret,
    Shl,
    Shr,
    Bang,
    AndAnd,
    OrOr,
    Newline,
    Eof,
}

impl fmt::Display for Tok {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Tok::Int(n) => return write!(f, "{n}"),
            Tok::Float(x) => return write!(f, "{x}"),
            Tok::Char(_) => "a character",
            Tok::Str(_) => "a string",
            Tok::Ident(name) => return write!(f, "{name}"),
            Tok::Interp(_) => "a string",
            Tok::Let => "let",
            Tok::Var => "var",
            Tok::Record => "record",
            Tok::Class => "class",
            Tok::Resource => "resource",
            Tok::Own => "own",
            Tok::Enum => "enum",
            Tok::Trait => "trait",
            Tok::Impl => "impl",
            Tok::Use => "use",
            Tok::Pub => "pub",
            Tok::Provide => "provide",
            Tok::Interface => "interface",
            Tok::Match => "match",
            Tok::Await => "await",
            Tok::Fn => "fn",
            Tok::If => "if",
            Tok::Else => "else",
            Tok::While => "while",
            Tok::For => "for",
            Tok::In => "in",
            Tok::Return => "return",
            Tok::Yield => "yield",
            Tok::Break => "break",
            Tok::Continue => "continue",
            Tok::True => "true",
            Tok::False => "false",
            Tok::Nil => "nil",
            Tok::LParen => "(",
            Tok::RParen => ")",
            Tok::LBracket => "[",
            Tok::RBracket => "]",
            Tok::LBrace => "{",
            Tok::RBrace => "}",
            Tok::Comma => ",",
            Tok::Colon => ":",
            Tok::Semi => ";",
            Tok::Dot => ".",
            Tok::DotDot => "..",
            Tok::Arrow => "->",
            Tok::FatArrow => "=>",
            Tok::Question => "?",
            Tok::Assign => "=",
            Tok::PlusAssign => "+=",
            Tok::MinusAssign => "-=",
            Tok::StarAssign => "*=",
            Tok::SlashAssign => "/=",
            Tok::AmpAssign => "&=",
            Tok::PipeAssign => "|=",
            Tok::CaretAssign => "^=",
            Tok::ShlAssign => "<<=",
            Tok::ShrAssign => ">>=",
            Tok::Eq => "==",
            Tok::Ne => "!=",
            Tok::Lt => "<",
            Tok::Le => "<=",
            Tok::Gt => ">",
            Tok::Ge => ">=",
            Tok::Plus => "+",
            Tok::Minus => "-",
            Tok::Star => "*",
            Tok::Slash => "/",
            Tok::Percent => "%",
            Tok::Amp => "&",
            Tok::Pipe => "|",
            Tok::Caret => "^",
            Tok::Shl => "<<",
            Tok::Shr => ">>",
            Tok::Bang => "!",
            Tok::AndAnd => "&&",
            Tok::OrOr => "||",
            Tok::Newline => "the end of the line",
            Tok::Eof => "the end of the input",
        };
        f.write_str(s)
    }
}

/// Where something is in the source: a line and a column, both from 1.
/// The column counts characters, not bytes. Positions order by line,
/// then column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub line: u32,
    pub col: u32,
}

impl Pos {
    pub const fn new(line: u32, col: u32) -> Pos {
        Pos { line, col }
    }

    /// The start of `line`: for what is about a whole line.
    pub const fn line(line: u32) -> Pos {
        Pos { line, col: 1 }
    }
}

impl Default for Pos {
    fn default() -> Pos {
        Pos::line(1)
    }
}

/// A piece of an interpolated string.
#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    Text(Rc<str>),
    /// Code between braces, and where it starts.
    Code(Rc<str>, Pos),
}

/// A token and where it starts: a byte offset, and a line and a column
/// (characters), from 1.
#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub pos: usize,
    pub line: u32,
    pub col: u32,
}

impl Token {
    /// Where it starts, as a line and a column.
    pub fn at(&self) -> Pos {
        Pos::new(self.line, self.col)
    }
}

/// Why source text is not a program.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntaxError {
    pub line: u32,
    /// The column, in characters, from 1.
    pub col: u32,
    pub message: String,
    /// Whether the source just stopped too soon: more lines could finish
    /// it (an open bracket, a trailing operator).
    pub incomplete: bool,
}

impl SyntaxError {
    /// Where it is.
    pub fn at(&self) -> Pos {
        Pos::new(self.line, self.col)
    }
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// The keyword `word`, if it is one.
pub fn keyword(word: &str) -> Option<Tok> {
    Some(match word {
        "let" => Tok::Let,
        "var" => Tok::Var,
        "record" => Tok::Record,
        "class" => Tok::Class,
        "resource" => Tok::Resource,
        "own" => Tok::Own,
        "enum" => Tok::Enum,
        "trait" => Tok::Trait,
        "impl" => Tok::Impl,
        "use" => Tok::Use,
        "pub" => Tok::Pub,
        "provide" => Tok::Provide,
        "interface" => Tok::Interface,
        "match" => Tok::Match,
        "await" => Tok::Await,
        "fn" => Tok::Fn,
        "if" => Tok::If,
        "else" => Tok::Else,
        "while" => Tok::While,
        "for" => Tok::For,
        "in" => Tok::In,
        "return" => Tok::Return,
        "yield" => Tok::Yield,
        "break" => Tok::Break,
        "continue" => Tok::Continue,
        "true" => Tok::True,
        "false" => Tok::False,
        "nil" => Tok::Nil,
        _ => return None,
    })
}

/// Split `source` into tokens, ending with [`Tok::Eof`].
pub fn lex(source: &str) -> Result<Vec<Token>, SyntaxError> {
    lex_from(source, 1)
}

/// [`lex`], with `source`'s first line being number `line`.
pub fn lex_from(source: &str, mut line: u32) -> Result<Vec<Token>, SyntaxError> {
    let bytes = source.as_bytes();
    let mut tokens: Vec<Token> = Vec::new();
    // The open brackets: newlines count inside braces and at the top only.
    let mut open: Vec<u8> = Vec::new();
    let mut i = 0;
    // The column of `counted`, a byte offset on this line: each token's
    // column counts on from the last one's.
    let mut counted = 0;
    let mut col = 1;
    let error = |at: Pos, message: String| SyntaxError {
        line: at.line,
        col: at.col,
        message,
        incomplete: false,
    };
    while i < bytes.len() {
        let start = i;
        let c = bytes[i];
        col += source[counted..start].chars().count() as u32;
        counted = start;
        let at = Pos::new(line, col);
        let push = |tokens: &mut Vec<Token>, tok| {
            tokens.push(Token {
                tok,
                pos: start,
                line,
                col: at.col,
            })
        };
        match c {
            b'\n' => {
                i += 1;
                let significant = matches!(open.last(), None | Some(b'{'));
                let after_newline = matches!(
                    tokens.last(),
                    None | Some(Token {
                        tok: Tok::Newline,
                        ..
                    })
                );
                if significant && !after_newline {
                    push(&mut tokens, Tok::Newline);
                }
                line += 1;
                counted = i;
                col = 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'0' if matches!(bytes.get(i + 1), Some(b'x' | b'b' | b'o')) => {
                // `0xff`, `0b1010`, `0o17`.
                let radix = match bytes[i + 1] {
                    b'x' => 16,
                    b'b' => 2,
                    _ => 8,
                };
                i += 2;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let digits: String = source[start + 2..i].chars().filter(|&c| c != '_').collect();
                let n = u64::from_str_radix(&digits, radix).map_err(|e| {
                    let text = &source[start..i];
                    match e.kind() {
                        std::num::IntErrorKind::PosOverflow => error(at, too_big(text)),
                        _ => error(at, format!("bad number {text}")),
                    }
                })?;
                push(&mut tokens, Tok::Int(n));
            }
            b'0'..=b'9' => {
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
                // A dot and a digit make a float; `1..3` is a range.
                // After a dot, digits name a tuple's part: `pair.0.1`.
                let float = bytes.get(i) == Some(&b'.')
                    && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
                    && tokens.last().is_none_or(|t: &Token| t.tok != Tok::Dot);
                if float {
                    i += 1;
                    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                        i += 1;
                    }
                }
                let text: String = source[start..i].chars().filter(|&c| c != '_').collect();
                let tok = if float {
                    Tok::Float(
                        text.parse()
                            .map_err(|_| error(at, format!("bad number {text}")))?,
                    )
                } else {
                    Tok::Int(text.parse().map_err(|_| error(at, too_big(&text)))?)
                };
                push(&mut tokens, tok);
            }
            b'"' => {
                i += 1;
                let mut s = String::new();
                let mut pieces = Vec::new();
                loop {
                    let Some(ch) = source[i..].chars().next() else {
                        return Err(error(at, "this string has no closing quote".into()));
                    };
                    i += ch.len_utf8();
                    match ch {
                        '"' => break,
                        '\n' => return Err(error(at, "this string has no closing quote".into())),
                        '{' if bytes.get(i) == Some(&b'{') => {
                            i += 1;
                            s.push('{');
                        }
                        '}' if bytes.get(i) == Some(&b'}') => {
                            i += 1;
                            s.push('}');
                        }
                        '}' => {
                            return Err(error(at, "a } on its own in a string: write }} for one".into()));
                        }
                        '{' => {
                            let end = code_end(source, i).ok_or_else(|| {
                                error(at, "this string's { has no closing } on its line".into())
                            })?;
                            let code = source[i..end].trim();
                            // Where the code starts: after the brace and
                            // any spaces before it.
                            let skipped = source[start..i].chars().count() + source[i..end].len()
                                - source[i..end].trim_start().len();
                            let code_at = Pos::new(line, col + skipped as u32);
                            if code.is_empty() {
                                return Err(error(
                                    at,
                                    "{} in a string needs code in it: write {{ for a {".into(),
                                ));
                            }
                            if !s.is_empty() {
                                pieces.push(Piece::Text(std::mem::take(&mut s).into()));
                            }
                            pieces.push(Piece::Code(code.into(), code_at));
                            i = end + 1;
                        }
                        '\\' => {
                            let (escaped, len) =
                                escape(&source[i..]).ok_or_else(|| error(at, UNKNOWN_ESCAPE.into()))?;
                            i += len;
                            s.push(escaped);
                        }
                        ch => s.push(ch),
                    }
                }
                if pieces.is_empty() {
                    push(&mut tokens, Tok::Str(s.into()));
                } else {
                    if !s.is_empty() {
                        pieces.push(Piece::Text(s.into()));
                    }
                    push(&mut tokens, Tok::Interp(pieces.into()));
                }
            }
            b'\'' => {
                // A character: `'a'`, `'\n'`, `'é'`.
                i += 1;
                let bad = |at| {
                    error(
                        at,
                        "a character is one character between quotes: 'a', '\\n' or '\\''".into(),
                    )
                };
                let ch = match source[i..].chars().next() {
                    Some('\\') => {
                        i += 1;
                        let (escaped, len) =
                            escape(&source[i..]).ok_or_else(|| error(at, UNKNOWN_ESCAPE.into()))?;
                        i += len;
                        escaped
                    }
                    Some(ch) if ch != '\'' && ch != '\n' => {
                        i += ch.len_utf8();
                        ch
                    }
                    _ => return Err(bad(at)),
                };
                if bytes.get(i) != Some(&b'\'') {
                    return Err(bad(at));
                }
                i += 1;
                push(&mut tokens, Tok::Char(ch));
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                // Before a colon or after a dot, a name is a field's (or a
                // parameter's), and can be any word: `{ provide: x }`.
                let field = source[i..].trim_start_matches([' ', '\t']).starts_with(':')
                    || matches!(tokens.last(), Some(Token { tok: Tok::Dot, .. }));
                let word = &source[start..i];
                let tok = match keyword(word) {
                    Some(tok) if !field => tok,
                    _ => Tok::Ident(word.into()),
                };
                push(&mut tokens, tok);
            }
            _ => {
                let two = bytes.get(i..i + 2);
                let three = bytes.get(i..i + 3);
                let (tok, len) = match (three, two) {
                    (Some(b"<<="), _) => (Tok::ShlAssign, 3),
                    (Some(b">>="), _) => (Tok::ShrAssign, 3),
                    (_, two) => match two {
                        Some(b"..") => (Tok::DotDot, 2),
                        Some(b"->") => (Tok::Arrow, 2),
                        Some(b"=>") => (Tok::FatArrow, 2),
                        Some(b"+=") => (Tok::PlusAssign, 2),
                        Some(b"-=") => (Tok::MinusAssign, 2),
                        Some(b"*=") => (Tok::StarAssign, 2),
                        Some(b"/=") => (Tok::SlashAssign, 2),
                        Some(b"==") => (Tok::Eq, 2),
                        Some(b"!=") => (Tok::Ne, 2),
                        Some(b"<=") => (Tok::Le, 2),
                        Some(b">=") => (Tok::Ge, 2),
                        Some(b"&&") => (Tok::AndAnd, 2),
                        Some(b"||") => (Tok::OrOr, 2),
                        Some(b"&=") => (Tok::AmpAssign, 2),
                        Some(b"|=") => (Tok::PipeAssign, 2),
                        Some(b"^=") => (Tok::CaretAssign, 2),
                        Some(b"<<") => (Tok::Shl, 2),
                        Some(b">>") => (Tok::Shr, 2),
                        _ => {
                            let tok = match c {
                                b'(' => Tok::LParen,
                                b')' => Tok::RParen,
                                b'[' => Tok::LBracket,
                                b']' => Tok::RBracket,
                                b'{' => Tok::LBrace,
                                b'}' => Tok::RBrace,
                                b',' => Tok::Comma,
                                b':' => Tok::Colon,
                                b';' => Tok::Semi,
                                b'.' => Tok::Dot,
                                b'=' => Tok::Assign,
                                b'<' => Tok::Lt,
                                b'>' => Tok::Gt,
                                b'+' => Tok::Plus,
                                b'-' => Tok::Minus,
                                b'*' => Tok::Star,
                                b'/' => Tok::Slash,
                                b'%' => Tok::Percent,
                                b'&' => Tok::Amp,
                                b'|' => Tok::Pipe,
                                b'^' => Tok::Caret,
                                b'!' => Tok::Bang,
                                b'?' => Tok::Question,
                                _ => {
                                    let ch = source[i..].chars().next().unwrap_or('?');
                                    return Err(error(at, format!("unexpected character {ch:?}")));
                                }
                            };
                            (tok, 1)
                        }
                    },
                };
                match tok {
                    Tok::LParen => open.push(b'('),
                    Tok::LBracket => open.push(b'['),
                    Tok::LBrace => open.push(b'{'),
                    Tok::RParen | Tok::RBracket | Tok::RBrace => {
                        open.pop();
                    }
                    _ => {}
                }
                i += len;
                push(&mut tokens, tok);
            }
        }
    }
    col += source[counted..].chars().count() as u32;
    tokens.push(Token {
        tok: Tok::Eof,
        pos: source.len(),
        line,
        col,
    });
    Ok(tokens)
}

fn too_big(text: &str) -> String {
    format!("{text} is too big: integers go up to {} (a U64)", u64::MAX)
}

const UNKNOWN_ESCAPE: &str = "unknown escape (\\n, \\r, \\t, \\\", \\', \\\\, \\0 or \\u{200d})";

/// The character that an escape stands for, in a string or a character,
/// given the text after its backslash, and the escape's length there.
fn escape(text: &str) -> Option<(char, usize)> {
    let ch = match text.as_bytes().first()? {
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'"' => '"',
        b'\'' => '\'',
        b'\\' => '\\',
        b'0' => '\0',
        // `\u{200d}`: a character by its number, in hex.
        b'u' => {
            let (digits, _) = text.strip_prefix("u{")?.split_once('}')?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let ch = char::from_u32(u32::from_str_radix(digits, 16).ok()?)?;
            return Some((ch, digits.len() + 3));
        }
        _ => return None,
    };
    Some((ch, 1))
}

/// Where the code that starts at `start`, inside a string's braces, ends:
/// the offset of its closing brace. Strings inside it are skipped whole.
/// None if the line ends first.
fn code_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut depth = 0;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => return None,
            b'{' => depth += 1,
            b'}' if depth == 0 => return Some(i),
            b'}' => depth -= 1,
            // A character: `'}'`, `'\''` or `'\u{7d}'`.
            b'\'' if bytes.get(i + 1) == Some(&b'\\') => {
                i += 3;
                while !matches!(bytes.get(i), None | Some(b'\'' | b'\n')) {
                    i += 1;
                }
                if bytes.get(i) != Some(&b'\'') {
                    return None;
                }
            }
            b'\'' => i += source[i + 1..].chars().next().map_or(0, char::len_utf8) + 1,
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    match bytes[i] {
                        b'\n' => return None,
                        b'\\' => i += 2,
                        _ => i += 1,
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(source: &str) -> Vec<Tok> {
        lex(source).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn characters() {
        assert_eq!(
            toks("'\\u{7d}' \"\\u{1F600}\""),
            [Tok::Char('}'), Tok::Str("😀".into()), Tok::Eof]
        );
        // The code in a string ends at its own brace.
        assert!(matches!(&toks("\"{'\\u{7d}'}\"")[0], Tok::Interp(pieces) if pieces.len() == 1));
        for bad in ["'\\u{}'", "'\\u{d800}'", "'\\u{+41}'", "'\\u41'"] {
            assert!(
                lex(bad).unwrap_err().to_string().contains("unknown escape"),
                "{bad}"
            );
        }
        assert_eq!(
            toks("'a' '\\n' '\\'' 'é' \"{'}'}\""),
            [
                Tok::Char('a'),
                Tok::Char('\n'),
                Tok::Char('\''),
                Tok::Char('é'),
                Tok::Interp(vec![Piece::Code("'}'".into(), Pos::new(1, 21))].into()),
                Tok::Eof
            ]
        );
        for bad in ["''", "'ab'", "'a", "'\\q'", "'\n'"] {
            assert!(lex(bad).is_err(), "{bad} should not lex");
        }
    }

    #[test]
    fn numbers_ranges_and_strings() {
        assert_eq!(
            toks("1_000 2.5 1..3 \"a\\n\\\"\""),
            [
                Tok::Int(1000),
                Tok::Float(2.5),
                Tok::Int(1),
                Tok::DotDot,
                Tok::Int(3),
                Tok::Str("a\n\"".into()),
                Tok::Eof
            ]
        );
        assert!(lex("99999999999999999999").is_err());
        assert_eq!(
            toks("0xff 0b1010 0o17 0xFFFF_FFFF_FFFF_FFFF 18446744073709551615"),
            [
                Tok::Int(255),
                Tok::Int(10),
                Tok::Int(15),
                Tok::Int(u64::MAX),
                Tok::Int(u64::MAX),
                Tok::Eof
            ]
        );
        assert!(lex("0x1_0000_0000_0000_0000").is_err());
        assert!(lex("0x").is_err());
        assert!(lex("0b2").is_err());
        assert!(lex("\"open").is_err());
        assert!(lex("@").is_err());
    }

    #[test]
    fn newlines_count_outside_parentheses_only() {
        assert_eq!(
            toks("f(1,\n2)\n\n{\na\n}"),
            [
                Tok::Ident("f".into()),
                Tok::LParen,
                Tok::Int(1),
                Tok::Comma,
                Tok::Int(2),
                Tok::RParen,
                Tok::Newline,
                Tok::LBrace,
                Tok::Newline,
                Tok::Ident("a".into()),
                Tok::Newline,
                Tok::RBrace,
                Tok::Eof
            ]
        );
    }

    #[test]
    fn strings_with_code_in_them() {
        let code = |s: &str, col| Piece::Code(s.into(), Pos::new(1, col));
        let text = |s: &str| Piece::Text(s.into());
        assert_eq!(
            toks(r#""a {x + 1} b {xs.join("}}")}{{}}""#),
            [
                Tok::Interp(
                    [
                        text("a "),
                        code("x + 1", 5),
                        text(" b "),
                        code(r#"xs.join("}}")"#, 15),
                        text("{}")
                    ]
                    .into()
                ),
                Tok::Eof
            ]
        );
        assert_eq!(toks(r#""{{x}}""#), [Tok::Str("{x}".into()), Tok::Eof]);
        assert!(lex(r#""a } b""#).is_err());
        assert!(lex(r#""a {x""#).is_err());
        assert!(lex(r#""a {}""#).is_err());
    }

    #[test]
    fn keywords_operators_and_comments() {
        assert_eq!(
            toks("a & b | c ^ d << e >> f &= |= ^= <<= >>="),
            [
                Tok::Ident("a".into()),
                Tok::Amp,
                Tok::Ident("b".into()),
                Tok::Pipe,
                Tok::Ident("c".into()),
                Tok::Caret,
                Tok::Ident("d".into()),
                Tok::Shl,
                Tok::Ident("e".into()),
                Tok::Shr,
                Tok::Ident("f".into()),
                Tok::AmpAssign,
                Tok::PipeAssign,
                Tok::CaretAssign,
                Tok::ShlAssign,
                Tok::ShrAssign,
                Tok::Eof
            ]
        );
        assert_eq!(
            toks("let x += -> // a comment\n!="),
            [
                Tok::Let,
                Tok::Ident("x".into()),
                Tok::PlusAssign,
                Tok::Arrow,
                Tok::Newline,
                Tok::Ne,
                Tok::Eof
            ]
        );
    }

    #[test]
    fn a_field_can_have_any_name() {
        let name = |name: &str| Tok::Ident(name.into());
        assert_eq!(
            toks("use : x.provide"),
            [
                name("use"),
                Tok::Colon,
                name("x"),
                Tok::Dot,
                name("provide"),
                Tok::Eof
            ]
        );
        assert_eq!(toks("0..match"), [Tok::Int(0), Tok::DotDot, Tok::Match, Tok::Eof]);
    }
}
