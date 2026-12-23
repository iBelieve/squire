//! That part as the language component's import, which the
//! build joins to it (`squire-mkimage lang`).

use super::{Encoded, Problem, Sources};
use crate::lexer::SyntaxError;
use crate::squire::parser::syntax as wire;

super::from_wire!(wire);

pub fn lex(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    from_wire(wire::lex(source, line))
}

pub fn parse(source: &str, line: u32) -> Result<Encoded, SyntaxError> {
    from_wire(wire::parse(source, line))
}

pub fn outline(sources: &Sources) -> Result<Encoded, Problem> {
    wire::outline(&to_wire(sources)).map(encoded).map_err(problem)
}

pub fn program(sources: &Sources, world: &[&str], tests: bool) -> Result<Encoded, Vec<Problem>> {
    let world: Vec<String> = world.iter().map(|name| (*name).into()).collect();
    wire::program(&to_wire(sources), &world, tests)
        .map(encoded)
        .map_err(|all| all.into_iter().map(problem).collect())
}
