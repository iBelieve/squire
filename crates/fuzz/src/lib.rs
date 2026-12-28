//! Feeds made-up and damaged bytes to the Squire code that reads what comes from
//! the network (fuzzing). It only ever runs Squire's own code, in WebAssembly on
//! this machine, and sends nothing anywhere.
//!
//! Each [`Target`] is a program in `programs/` that takes one input. Whatever that
//! is, the program must not stop, take many steps for its size, or need more memory
//! than a component has, and it checks what else has to hold: that nobody is logged
//! in without a key, say. [`Fuzzer`] makes inputs out of others, and goes on with
//! those that make the program do something new ([`cover`]).
//!
//! `cargo run --release -p squire-fuzz -- ssh --seconds 60` looks for faults.
//! `corpus/` has the inputs to begin with, and those that found one: the tests try
//! all of them, so a fault that was fixed stays so.

mod cover;
mod fuzzer;
mod mutate;
mod program;

pub use fuzzer::{Found, Fuzzer, inputs, smallest};
pub use program::{Fault, Program, Run, TARGETS, Target};
