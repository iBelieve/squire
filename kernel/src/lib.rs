//! Hardware-independent parts of the Squire kernel.
//!
//! Everything here builds for the host too, so it can be unit tested with
//! `cargo test` (and under Miri). The kernel binary in `main.rs` holds the
//! aarch64 and device specific code.

#![cfg_attr(not(test), no_std)]

pub mod bitmap;
pub mod bootimage;
pub mod cmdline;
pub mod console;
pub mod devicetree;
pub mod machine;
pub mod paging;
pub mod ranges;
pub mod spinlocks;
pub mod terminal;
