//! Hardware-independent parts of the Squire kernel.
//!
//! Everything here builds for the host too, so it can be unit tested with
//! `cargo test` (see `tools/test.sh`). The kernel binary in `main.rs` holds
//! the aarch64 and QEMU specific code.

#![cfg_attr(not(test), no_std)]

pub mod bitmap;
pub mod cmdline;
