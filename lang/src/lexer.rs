//! Source text to tokens. The lexer itself is written in Squire
//! (`lang/parser/lexer.sq`): this is what the rest of the compiler, in Rust,
//! knows of tokens, which it needs where it reads what is no program yet (a
//! package's `provide` blocks, a data file). The parser has them inside.

use crate::front::{self, Reader};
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
    /// `use`: only in a file's first lines.
    Use,
    /// `provide` and `interface`: a top-level block of a package file
    /// (`crate::export`).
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
    /// `..=`.
    DotDotEq,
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
    Same,
    NotSame,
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
    /// Only in a file\'s first lines (`use @/url/Url`).
    At,
    Newline,
    Eof,
}

/// The keywords and operators: the text of each, and its token.
macro_rules! words {
    ($($text:literal => $tok:ident,)*) => {
        /// The keyword or operator `text`.
        fn word(text: &str) -> Option<Tok> {
            match text {
                $($text => Some(Tok::$tok),)*
                _ => None,
            }
        }

        impl Tok {
            /// A keyword's or operator's text.
            fn text(&self) -> Option<&'static str> {
                match self {
                    $(Tok::$tok => Some($text),)*
                    _ => None,
                }
            }
        }
    };
}

words! {
    "let" => Let,
    "var" => Var,
    "record" => Record,
    "class" => Class,
    "resource" => Resource,
    "own" => Own,
    "enum" => Enum,
    "trait" => Trait,
    "impl" => Impl,
    "use" => Use,
    "pub" => Pub,
    "provide" => Provide,
    "interface" => Interface,
    "match" => Match,
    "await" => Await,
    "fn" => Fn,
    "if" => If,
    "else" => Else,
    "while" => While,
    "for" => For,
    "in" => In,
    "return" => Return,
    "yield" => Yield,
    "break" => Break,
    "continue" => Continue,
    "true" => True,
    "false" => False,
    "nil" => Nil,
    "(" => LParen,
    ")" => RParen,
    "[" => LBracket,
    "]" => RBracket,
    "{" => LBrace,
    "}" => RBrace,
    "," => Comma,
    ":" => Colon,
    ";" => Semi,
    "." => Dot,
    ".." => DotDot,
    "..=" => DotDotEq,
    "->" => Arrow,
    "=>" => FatArrow,
    "?" => Question,
    "=" => Assign,
    "+=" => PlusAssign,
    "-=" => MinusAssign,
    "*=" => StarAssign,
    "/=" => SlashAssign,
    "&=" => AmpAssign,
    "|=" => PipeAssign,
    "^=" => CaretAssign,
    "<<=" => ShlAssign,
    ">>=" => ShrAssign,
    "==" => Eq,
    "!=" => Ne,
    "===" => Same,
    "!==" => NotSame,
    "<" => Lt,
    "<=" => Le,
    ">" => Gt,
    ">=" => Ge,
    "+" => Plus,
    "-" => Minus,
    "*" => Star,
    "/" => Slash,
    "%" => Percent,
    "&" => Amp,
    "|" => Pipe,
    "^" => Caret,
    "<<" => Shl,
    ">>" => Shr,
    "!" => Bang,
    "&&" => AndAnd,
    "||" => OrOr,
    "@" => At,
}

impl fmt::Display for Tok {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tok::Int(n) => write!(f, "{n}"),
            Tok::Float(x) => write!(f, "{x}"),
            Tok::Char(_) => f.write_str("a character"),
            Tok::Str(_) | Tok::Interp(_) => f.write_str("a string"),
            Tok::Ident(name) => f.write_str(name),
            Tok::Newline => f.write_str("the end of the line"),
            Tok::Eof => f.write_str("the end of the input"),
            word => f.write_str(word.text().unwrap_or_default()),
        }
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

/// Whether `word`, spelled like a name, is a keyword.
pub fn is_keyword(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_alphabetic())
        && lex(word).is_ok_and(|tokens| !matches!(tokens[0].tok, Tok::Ident(_)))
}

/// Split `source` into tokens, ending with [`Tok::Eof`].
pub fn lex(source: &str) -> Result<Vec<Token>, SyntaxError> {
    lex_from(source, 1)
}

/// [`lex`], with `source`'s first line being number `line`.
pub fn lex_from(source: &str, line: u32) -> Result<Vec<Token>, SyntaxError> {
    let given = front::lex(source, line)?;
    let mut given = given.reader(source);
    given.list(|given| token(given, source)).into_iter().collect()
}

/// The next token of those `given` for `source`.
fn token(given: &mut Reader, source: &str) -> Result<Token, SyntaxError> {
    let Pos { line, col } = given.pos();
    let (pos, end) = (given.number() as usize, given.number() as usize);
    let tok = match given.number() {
        1 => Tok::Int(given.u64()),
        2 => Tok::Float(given.float()),
        3 => Tok::Char(given.char()),
        4 => Tok::Str(given.text()),
        5 => Tok::Interp(given.list(piece).into()),
        6 => Tok::Ident(given.text()),
        7 => Tok::Newline,
        8 => Tok::Eof,
        // Only a lexer newer than this compiler has others.
        _ => word(&source[pos..end]).ok_or_else(|| SyntaxError {
            line,
            col,
            message: format!("this compiler does not know `{}`", &source[pos..end]),
            incomplete: false,
        })?,
    };
    Ok(Token { tok, pos, line, col })
}

fn piece(given: &mut Reader) -> Piece {
    match given.flag() {
        false => Piece::Text(given.text()),
        true => {
            let at = given.pos();
            Piece::Code(given.span().into(), at)
        }
    }
}
