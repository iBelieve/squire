//! The network stack (`components/netstack`, written in Squire) on the host,
//! on a cable to Linux's: a TAP device. The tests have the two talk to each
//! other, over a cable that can lose, repeat, delay and reorder frames.
#![cfg(target_os = "linux")]

mod cable;
mod far;
mod machine;
mod tap;

pub use cable::Faults;
pub use far::{FAR, Far};
pub use machine::{Connection, Guest, Machine};

/// Linux's address on the cable, and the stack's.
pub const LINUX: [u8; 4] = [10, 9, 0, 1];
pub const STACK: [u8; 4] = [10, 9, 0, 2];
