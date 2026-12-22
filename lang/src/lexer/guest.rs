//! The lexer as the language component's import, which the build joins to it
//! (`squire-mkimage lang`).

use crate::squire::lexer::tokens as wire;

super::from_wire!(wire);

pub fn lex(source: &str, line: u32) -> Result<Vec<super::Token>, super::SyntaxError> {
    from_wire(source, wire::lex(source, line))
}
