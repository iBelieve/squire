//! The pong service: the callee in milestone 4's cross-component calls.
//!
//! A component in the `squire:ping/pong-service` world (`wit/ping.wit`). It
//! imports nothing, so all it can do is answer calls: `nop`, `echo` and a
//! `counter` resource. The `ping` app calls it, either through a fused link
//! (both composed into one component on the device) or through a kernel
//! link (two instances, the kernel forwarding each call), as init's
//! composition graph (`system/demos.graph`) says.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/clock.wit", "../../wit/ping.wit"],
    world: "squire:ping/pong-service",
    generate_all,
});

use core::cell::Cell;
use exports::squire::ping::pong::{Guest, GuestCounter};

struct Pong;

impl Guest for Pong {
    type Counter = Counter;

    fn nop() {}

    fn echo(s: String) -> String {
        s
    }
}

/// A running total. Resource methods take `&self`, hence the `Cell`.
pub struct Counter {
    total: Cell<u64>,
}

impl GuestCounter for Counter {
    fn new(start: u64) -> Counter {
        Counter {
            total: Cell::new(start),
        }
    }

    fn add(&self, n: u64) -> u64 {
        let total = self.total.get().wrapping_add(n);
        self.total.set(total);
        total
    }
}

export!(Pong);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_add_up_and_wrap() {
        let c = Counter::new(40);
        assert_eq!(c.add(2), 42);
        assert_eq!(c.add(0), 42);
        let c = Counter::new(u64::MAX);
        assert_eq!(c.add(2), 1);
    }

    #[test]
    fn echo_returns_its_input() {
        assert_eq!(Pong::echo("ping ✓".into()), "ping ✓");
    }
}
