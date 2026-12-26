//! That part as the language component's import, which the
//! build joins to it (`squire-mkimage lang`).

use super::{Encoded, Problem, Purity, Refusal, Sources, World};
use crate::lexer::{Pos, SyntaxError};
pub use crate::squire::parser::syntax as wire;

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
        .map_err(problems)
}

pub fn api_of(
    sources: &Sources,
    module: Option<&str>,
    package: Option<&str>,
) -> Result<wire::Api, Vec<Problem>> {
    wire::api_of(&to_wire(sources), module, package).map_err(problems)
}

pub fn fix_for(code: &str, message: &str, at: Pos, text: &str) -> Option<wire::Fix> {
    let at = wire::Pos {
        line: at.line,
        col: at.col,
    };
    wire::fix_for(code, message, at, text)
}

pub use wire::{api_json, api_text, apply, classify, codes, explain};

pub struct Checker(wire::Checker);

impl Checker {
    pub fn new() -> Checker {
        Checker(wire::Checker::new())
    }

    pub fn code(&self, source: &str, line: u32, waits: Option<&[bool]>) -> Result<Encoded, Refusal> {
        self.0.code(source, line, waits).map(encoded).map_err(refusal)
    }

    pub fn read(
        &self,
        sources: &Sources,
        world: &[&str],
        tests: bool,
        reader: &str,
    ) -> Result<Encoded, Vec<Problem>> {
        let world: Vec<String> = world.iter().map(|name| (*name).into()).collect();
        (self.0.read(&to_wire(sources), &world, tests, reader))
            .map(encoded)
            .map_err(problems)
    }

    pub fn files(&self, world: Option<&World>, all: bool) -> Result<Encoded, Refusal> {
        let world = world.map(world_to_wire);
        self.0.files(world.as_ref(), all).map(encoded).map_err(refusal)
    }

    pub fn fork(&self) -> Checker {
        Checker(self.0.fork())
    }

    /// Whether it still runs: a component that failed ends all of this one.
    pub fn works(&self) -> bool {
        true
    }

    pub fn undo(&self) {
        self.0.undo();
    }

    pub fn prove(&self, asked: &wire::Asked) -> Result<wire::Findings, String> {
        self.0.prove(asked)
    }

    pub fn module(&self, given: &wire::Given) -> Result<Vec<u8>, String> {
        self.0.module(given)
    }

    pub fn purity(&self, name: &str) -> Purity {
        purity(self.0.is_pure(name))
    }

    pub fn stays_inside(&self, name: &str) -> bool {
        self.0.stays_inside(name)
    }

    pub fn repeats(&self, lines: u32) -> Vec<wire::Repeat> {
        self.0.repeats(lines)
    }

    pub fn problems(&self, called: Option<&[String]>, repeated: bool) -> Vec<Problem> {
        problems(self.0.problems(called, repeated))
    }

    pub fn expanded(&self, values: &[(String, Result<String, String>)]) -> Vec<wire::Expanded> {
        self.0.expanded(values)
    }

    pub fn api(&self, module: Option<&str>, package: Option<&str>) -> Result<wire::Api, Vec<Problem>> {
        self.0.api(module, package).map_err(problems)
    }

    pub fn type_of(&self, source: &str) -> Result<String, Problem> {
        self.0.type_of(source).map_err(problem)
    }

    pub fn run_input(&self, is_long: bool) -> (Vec<String>, bool) {
        self.0.run(is_long)
    }

    pub fn reset(&self) -> Vec<String> {
        self.0.reset()
    }

    pub fn shown(&self, name: &str) -> Option<String> {
        self.0.shown(name)
    }

    pub fn build(&self, files: &[wire::Embedded], notes_ways: bool) -> Result<(), wire::Unbuilt> {
        self.0.build(files, notes_ways)
    }

    pub fn value(&self, name: &str) -> Option<wire::Values> {
        self.0.value(name)
    }

    pub fn whole(&self, most_steps: i64) -> wire::Ran {
        self.0.whole(most_steps)
    }

    pub fn test(&self, place: u32, imports: &[String]) -> wire::Ran {
        self.0.test(place, imports)
    }

    pub fn went(&self) -> wire::Went {
        self.0.went()
    }

    pub fn get_ready(&self, imports: &[String], most_steps: i64) -> Result<(), String> {
        self.0.get_ready(imports, most_steps)
    }

    pub fn call(&self, name: &str, args: &wire::Values) -> wire::Called {
        self.0.call(name, args)
    }

    pub fn last(&self, is_before: bool) -> String {
        self.0.last(is_before)
    }

    pub fn are_equal(&self) -> bool {
        self.0.are_equal()
    }
}
