//! A USB host controller (xHCI 1.2) with the kernel in charge of its memory.
//!
//! The controller reads and writes memory by physical address: its rings,
//! the contexts that describe devices, and the data of every transfer. As
//! for virtio (`squire-virtio`), a driver that could write those addresses
//! could reach all of memory, so the kernel writes them. What a driver
//! component gets is the level above ([`Controller`]): the root hub's ports,
//! devices that it attaches and names by number, control requests, and the
//! reports of interrupt endpoints, all with their data copied. Everything
//! USB leaves to software beyond that is the driver's: what is plugged in
//! where, hubs, descriptors, and what a keyboard's reports mean.
//!
//! A driver does one thing at a time, and gets what happens meanwhile from
//! [`Controller::next_event`]. Interrupt endpoints are read all the time: once
//! the driver took an endpoint's report, the kernel asks for the next.
//!
//! Dropping the [`Controller`] resets the hardware before its memory goes
//! back, so a driver that traps cannot leave it writing to memory that is
//! someone else's by then.
//!
//! Nothing here touches hardware directly: registers go through
//! [`Registers`], memory through [`Dma`], and waiting through [`Wait`]. So it
//! all runs in host unit tests, against a simulated controller.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod controller;
mod memory;

pub use controller::{Controller, Event, Hub, InterruptEndpoint, Parent, Request, Speed};
pub use squire_virtio::{Dma, Region};

#[cfg(test)]
mod tests;

use core::future::Future;

/// The controller's register window, as the platform reaches it. A write
/// must reach the controller after every write to memory before it, and
/// reads of memory must come after a register read before them.
pub trait Registers: Sync {
    /// The 32-bit register at byte `offset`.
    fn read32(&self, offset: usize) -> u32;

    /// Write the 32-bit register at byte `offset`.
    fn write32(&self, offset: usize, value: u32);
}

/// How the controller's code waits, while other tasks run.
pub trait Wait: Sync {
    /// Wait for the controller's interrupt, but for `timeout_ns` at most.
    /// Returning early is fine: the caller looks at the controller and
    /// waits again.
    fn interrupt(&self, timeout_ns: u64) -> impl Future<Output = ()> + Send;

    /// The time in nanoseconds, from any fixed point.
    fn now(&self) -> u64;

    /// Wait for `ns` nanoseconds.
    fn sleep(&self, ns: u64) -> impl Future<Output = ()> + Send;
}
