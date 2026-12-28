//! Looks for inputs that a program does not take well.

use crate::mutate::mutated;
use crate::program::{Fault, Program, Run, Target};
use squire_made_up::Random;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// An input with a fault.
pub struct Found {
    pub input: Vec<u8>,
    pub fault: Fault,
}

pub struct Fuzzer<'a> {
    program: &'a Program,
    longest: usize,
    random: Random,
    /// Which counts each place had, a bit for each kind of count ([`kind`]).
    seen: Vec<u8>,
    /// The inputs that did something new.
    pub inputs: Vec<Vec<u8>>,
    pub runs: u64,
    /// The most steps for one byte of an input that has at least 64.
    pub costliest: u64,
}

/// How often is a kind of its own: once, twice, a few times, often.
fn kind(count: u8) -> u8 {
    match count {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        4..=7 => 8,
        8..=15 => 16,
        16..=31 => 32,
        32..=127 => 64,
        128.. => 128,
    }
}

/// The inputs in the corpus of `target`, by their files.
pub fn inputs(target: &Target) -> Vec<(PathBuf, Vec<u8>)> {
    let Ok(folder) = fs::read_dir(target.corpus()) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = folder.map(|file| file.expect("a file").path()).collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let input = fs::read(&path).expect("a file of the corpus");
            (path, input)
        })
        .collect()
}

impl<'a> Fuzzer<'a> {
    /// One that makes the same inputs each time for the same `seed`.
    pub fn new(target: &Target, program: &'a Program, seed: u64) -> Fuzzer<'a> {
        Fuzzer {
            program,
            longest: target.longest,
            random: Random::new(seed),
            seen: Vec::new(),
            inputs: Vec::new(),
            runs: 0,
            costliest: 0,
        }
    }

    /// How many places of the code ran so far.
    pub fn places(&self) -> usize {
        self.seen.iter().filter(|&&kinds| kinds != 0).count()
    }

    /// Give the program `input`, and keep that if it does something new.
    pub fn try_input(&mut self, input: Vec<u8>) -> Result<(), Found> {
        let Run { counts, steps, fault } = self.program.run(&input);
        self.runs += 1;
        if let Some(fault) = fault {
            return Err(Found { input, fault });
        }
        if input.len() >= 64 {
            self.costliest = self.costliest.max(steps / input.len() as u64);
        }
        self.seen.resize(counts.len(), 0);
        let mut is_new = false;
        for (seen, count) in self.seen.iter_mut().zip(counts) {
            let kind = kind(count);
            is_new |= *seen & kind != kind;
            *seen |= kind;
        }
        if is_new {
            self.inputs.push(input);
        }
        Ok(())
    }

    /// Try one more input, made out of those that did something new.
    pub fn step(&mut self) -> Result<(), Found> {
        if self.inputs.is_empty() {
            return self.try_input(Vec::new());
        }
        // The latest did what no other did, and are worth more tries.
        let count = self.inputs.len();
        let newest = self.random.below(count).max(self.random.below(count));
        let other = self.random.below(count);
        let input = mutated(
            &mut self.random,
            &self.inputs[newest],
            &self.inputs[other],
            &self.program.numbers,
            self.longest,
        );
        self.try_input(input)
    }
}

/// A smaller input with the same fault as `found`, for people to read: as small as
/// it gets in `time`.
pub fn smallest(program: &Program, found: Found, time: Duration) -> Found {
    let Found { mut input, fault } = found;
    let end = Instant::now() + time;
    let has_fault = |input: &[u8]| Instant::now() < end && program.run(input).fault.as_ref() == Some(&fault);
    let mut size = input.len() / 2;
    while size > 0 {
        let mut at = 0;
        while at < input.len() {
            let mut less = input.clone();
            less.drain(at..(at + size).min(input.len()));
            if has_fault(&less) {
                input = less
            } else {
                at += size
            }
        }
        size /= 2;
    }
    for at in 0..input.len() {
        let mut plainer = input.clone();
        plainer[at] = 0;
        if input[at] != 0 && has_fault(&plainer) {
            input = plainer;
        }
    }
    Found { input, fault }
}
