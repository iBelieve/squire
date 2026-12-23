//! The lexer and the parser as the language component's import, which the
//! build joins to it (`squire-mkimage lang`).

use super::Encoded;
use crate::lexer::SyntaxError;
use crate::squire::parser::syntax as wire;

super::from_wire!(wire);

pub fn lex(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    from_wire(wire::lex(source, line))
}

pub fn parse(source: &str, line: u32, shared: bool) -> Result<Encoded, SyntaxError> {
    from_wire(wire::parse(source, line, shared))
}
