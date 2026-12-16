//! The ping app: the caller in milestone 4's cross-component calls.
//!
//! A console app (`squire:ping/ping-app` in `wit/ping.wit`) that also
//! imports the `pong` interface, which the `pong` component exports. The
//! kernel links the two, so every call to `pong` here lands in another
//! component, without going through any code of ping's own.
//!
//! `run` shows the calls working. `bench.run` makes many calls of one kind,
//! for the kernel to time.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/ping.wit"],
    world: "squire:ping/ping-app",
    generate_all,
});

use core::hint::black_box;
use exports::squire::ping::bench::{self, Call};
use squire::console::console::print;
use squire::ping::pong::{self, Counter};

struct Ping;

impl Guest for Ping {
    fn run(_args: Vec<String>) -> Result<(), String> {
        let echoed = pong::echo("hello from ping");
        print(&["pong echoed \"", &echoed, "\""].concat());
        let counter = Counter::new(40);
        let total = counter.add(2);
        print(&["pong's counter: 40 + 2 = ", &decimal(total)].concat());
        match (echoed.as_str(), total) {
            ("hello from ping", 42) => Ok(()),
            _ => Err("pong gave the wrong answer".into()),
        }
    }
}

impl bench::Guest for Ping {
    fn run(call: Call, iterations: u32, size: u32) -> u64 {
        let mut sum = 0u64;
        match call {
            Call::Local => {
                for i in 0..iterations {
                    sum = sum.wrapping_add(local(black_box(u64::from(i))));
                }
            }
            Call::Nop => {
                for _ in 0..iterations {
                    pong::nop();
                    sum += 1;
                }
            }
            Call::CounterAdd => {
                let counter = Counter::new(0);
                for _ in 0..iterations {
                    sum = counter.add(1);
                }
            }
            Call::CounterNew => {
                for i in 0..iterations {
                    drop(black_box(Counter::new(u64::from(i))));
                    sum += 1;
                }
            }
            Call::Echo => {
                let s = "x".repeat(size as usize);
                for _ in 0..iterations {
                    sum += pong::echo(&s).len() as u64;
                }
            }
        }
        sum
    }
}

export!(Ping);

/// The baseline: an ordinary call that stays inside the component.
#[inline(never)]
fn local(x: u64) -> u64 {
    black_box(x) & 1
}

/// `n` in decimal, without pulling in `core::fmt` (smaller code compiles
/// faster on the device).
fn decimal(mut n: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(b'0' + (n % 10) as u8);
        n /= 10;
        if n == 0 {
            break;
        }
    }
    digits.iter().rev().map(|&d| char::from(d)).collect()
}

#[cfg(test)]
mod tests {
    use super::decimal;

    #[test]
    fn decimal_numbers() {
        assert_eq!(decimal(0), "0");
        assert_eq!(decimal(42), "42");
        assert_eq!(decimal(u64::MAX), "18446744073709551615");
    }
}
