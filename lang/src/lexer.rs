//! Source text to tokens.
//!
//! Newlines end statements, so the lexer keeps them as tokens, except
//! inside parentheses and brackets, where a line can go on. Inside braces
//! (a block) they count again.

use std::fmt;
use std::rc::Rc;

/// A token.
#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Int(i64),
    Float(f64),
    Str(Rc<str>),
    Ident(Rc<str>),
    // Keywords.
    Let,
    Fn,
    If,
    Else,
    While,
    For,
    In,
    Return,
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
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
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
            Tok::Str(_) => "a string",
            Tok::Ident(name) => return write!(f, "{name}"),
            Tok::Let => "let",
            Tok::Fn => "fn",
            Tok::If => "if",
            Tok::Else => "else",
            Tok::While => "while",
            Tok::For => "for",
            Tok::In => "in",
            Tok::Return => "return",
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
            Tok::Assign => "=",
            Tok::PlusAssign => "+=",
            Tok::MinusAssign => "-=",
            Tok::StarAssign => "*=",
            Tok::SlashAssign => "/=",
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
            Tok::Bang => "!",
            Tok::AndAnd => "&&",
            Tok::OrOr => "||",
            Tok::Newline => "the end of the line",
            Tok::Eof => "the end of the input",
        };
        f.write_str(s)
    }
}

/// A token and where it starts: a byte offset and a line, from 1.
#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub pos: usize,
    pub line: u32,
}

/// Why source text is not a program.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntaxError {
    pub line: u32,
    pub message: String,
    /// Whether the source just stopped too soon: more lines could finish
    /// it (an open bracket, a trailing operator).
    pub incomplete: bool,
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Split `source` into tokens, ending with [`Tok::Eof`].
pub fn lex(source: &str) -> Result<Vec<Token>, SyntaxError> {
    let bytes = source.as_bytes();
    let mut tokens: Vec<Token> = Vec::new();
    // The open brackets: newlines count inside braces and at the top only.
    let mut open: Vec<u8> = Vec::new();
    let mut line = 1;
    let mut i = 0;
    let error = |line, message: String| SyntaxError {
        line,
        message,
        incomplete: false,
    };
    while i < bytes.len() {
        let start = i;
        let c = bytes[i];
        let push = |tokens: &mut Vec<Token>, tok| {
            tokens.push(Token {
                tok,
                pos: start,
                line,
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
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'0'..=b'9' => {
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
                // A dot and a digit make a float; `1..3` is a range.
                let float = bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit);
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
                            .map_err(|_| error(line, format!("bad number {text}")))?,
                    )
                } else {
                    Tok::Int(
                        text.parse()
                            .map_err(|_| error(line, format!("{text} is too big for an Int")))?,
                    )
                };
                push(&mut tokens, tok);
            }
            b'"' => {
                i += 1;
                let mut s = String::new();
                loop {
                    let Some(ch) = source[i..].chars().next() else {
                        return Err(error(line, "this string has no closing quote".into()));
                    };
                    i += ch.len_utf8();
                    match ch {
                        '"' => break,
                        '\n' => return Err(error(line, "this string has no closing quote".into())),
                        '\\' => {
                            let escaped = match bytes.get(i) {
                                Some(b'n') => '\n',
                                Some(b't') => '\t',
                                Some(b'"') => '"',
                                Some(b'\\') => '\\',
                                Some(b'0') => '\0',
                                _ => {
                                    return Err(error(
                                        line,
                                        "unknown escape (\\n, \\t, \\\", \\\\ or \\0)".into(),
                                    ));
                                }
                            };
                            i += 1;
                            s.push(escaped);
                        }
                        ch => s.push(ch),
                    }
                }
                push(&mut tokens, Tok::Str(s.into()));
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let tok = match &source[start..i] {
                    "let" => Tok::Let,
                    "fn" => Tok::Fn,
                    "if" => Tok::If,
                    "else" => Tok::Else,
                    "while" => Tok::While,
                    "for" => Tok::For,
                    "in" => Tok::In,
                    "return" => Tok::Return,
                    "break" => Tok::Break,
                    "continue" => Tok::Continue,
                    "true" => Tok::True,
                    "false" => Tok::False,
                    "nil" => Tok::Nil,
                    name => Tok::Ident(name.into()),
                };
                push(&mut tokens, tok);
            }
            _ => {
                let two = bytes.get(i..i + 2);
                let (tok, len) = match two {
                    Some(b"..") => (Tok::DotDot, 2),
                    Some(b"->") => (Tok::Arrow, 2),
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
                            b'!' => Tok::Bang,
                            _ => {
                                let ch = source[i..].chars().next().unwrap_or('?');
                                return Err(error(line, format!("unexpected character {ch:?}")));
                            }
                        };
                        (tok, 1)
                    }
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
    tokens.push(Token {
        tok: Tok::Eof,
        pos: source.len(),
        line,
    });
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(source: &str) -> Vec<Tok> {
        lex(source).unwrap().into_iter().map(|t| t.tok).collect()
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
    fn keywords_operators_and_comments() {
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
}
