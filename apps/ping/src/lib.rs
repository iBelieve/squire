//! The ping app: the caller in cross-component calls (milestone 4).
//!
//! A console app (`squire:ping/ping-app` in `wit/ping.wit`) that also
//! imports the `pong` interface, which the `pong` component exports, and a
//! clock. Init links the two however the composition graph says (a kernel
//! link to a shared `pong` instance, or a fused link inside a composed
//! component), so every call to `pong` here lands in another component,
//! without going through any code of ping's own.
//!
//! `run` shows the calls working, then times many calls of each kind and
//! prints the average. Its first argument after its name is how many calls
//! of each kind to time (default 1000).

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/clock.wit", "../../wit/ping.wit"],
    world: "squire:ping/ping-app",
    generate_all,
    // `run` is async in WIT; ping never waits, so it implements it as a
    // plain function.
    sync: ["export:run"],
});

use core::hint::black_box;
use squire::clock::clock::now;
use squire::console::console::print;
use squire::ping::pong::{self, Counter};

/// Calls of each kind to time, unless the arguments say otherwise.
const ITERATIONS: u32 = 1000;

struct Ping;

impl Guest for Ping {
    fn run(args: Vec<String>) -> Result<(), String> {
        let iterations = match args.get(1) {
            Some(n) => n.parse().map_err(|_| ["not a number of calls: ", n].concat())?,
            None => ITERATIONS,
        };
        let echoed = pong::echo("hello from ping");
        print(&["pong echoed \"", &echoed, "\""].concat());
        let counter = Counter::new(40);
        let total = counter.add(2);
        print(&["pong's counter: 40 + 2 = ", &decimal(total)].concat());
        if (echoed.as_str(), total) != ("hello from ping", 42) {
            return Err("pong gave the wrong answer".into());
        }
        bench(iterations.max(1))
    }
}

export!(Ping);

/// A kind of call to time.
#[derive(Clone, Copy)]
enum Call {
    /// A call to a function inside ping itself: the baseline.
    Local,
    /// `pong.nop`.
    Nop,
    /// `counter.add`, a method call on a resource.
    CounterAdd,
    /// Making a counter and dropping it again.
    CounterNew,
    /// `pong.echo` with a string of this many bytes.
    Echo(u32),
}

const CASES: &[(&str, Call)] = &[
    ("local call (baseline)", Call::Local),
    ("pong.nop", Call::Nop),
    ("counter.add", Call::CounterAdd),
    ("new counter + drop", Call::CounterNew),
    ("echo, 16 B string", Call::Echo(16)),
    ("echo, 4 KiB string", Call::Echo(4096)),
];

/// Time `iterations` calls of each kind, and print the average of each.
fn bench(iterations: u32) -> Result<(), String> {
    print(
        &[
            "calls to pong, in ns per call (average of ",
            &decimal(iterations.into()),
            ")",
        ]
        .concat(),
    );
    for &(label, call) in CASES {
        // A first round, so one-time costs (growing memories, first-use
        // paths) stay out of the timing.
        calls(call, 10);
        let start = now();
        let sum = calls(call, iterations);
        let ns = (now() - start) / u64::from(iterations);
        // A checksum of the results, so a broken link cannot pass for a
        // fast one.
        if sum != checksum(call, iterations) {
            return Err(["wrong checksum for ", label].concat());
        }
        let ns = decimal(ns);
        let pad = 32usize.saturating_sub(label.len() + ns.len());
        print(&["  ", label, &" ".repeat(pad), &ns].concat());
    }
    Ok(())
}

/// Make `iterations` calls of kind `call`, and return a checksum of the
/// results, so that none of the calls can be optimized away.
fn calls(call: Call, iterations: u32) -> u64 {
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
        Call::Echo(size) => {
            let s = "x".repeat(size as usize);
            for _ in 0..iterations {
                sum += pong::echo(&s).len() as u64;
            }
        }
    }
    sum
}

/// What [`calls`] returns when every call did its job.
fn checksum(call: Call, iterations: u32) -> u64 {
    let n = u64::from(iterations);
    match call {
        // `local` adds up i & 1 for each i below n.
        Call::Local => n / 2,
        // The counter starts at 0 and gains 1 per call.
        Call::Nop | Call::CounterAdd | Call::CounterNew => n,
        Call::Echo(size) => n * u64::from(size),
    }
}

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
    use super::{CASES, Call, checksum, decimal};

    #[test]
    fn checksums_count_what_each_call_returns() {
        let sums: Vec<u64> = CASES.iter().map(|&(_, call)| checksum(call, 1001)).collect();
        // local adds i & 1, echo the length of each string.
        assert_eq!(sums, [500, 1001, 1001, 1001, 1001 * 16, 1001 * 4096]);
        assert!(matches!(CASES[0].1, Call::Local));
    }

    #[test]
    fn decimal_numbers() {
        assert_eq!(decimal(0), "0");
        assert_eq!(decimal(42), "42");
        assert_eq!(decimal(u64::MAX), "18446744073709551615");
    }
}
