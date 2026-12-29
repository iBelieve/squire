//! For tests that make up what they do: the same each time, unless the nightly run
//! (.github/workflows/fuzz.yml) asks for something else.

use std::str::FromStr;
use std::time::{Duration, Instant};

/// Random numbers that are the same each time for the same seed (xorshift64*).
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Random {
        // The state must not be 0, and seeds close to each other should differ.
        Random(seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn number(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// One below `end`, or 0.
    pub fn below(&mut self, end: usize) -> usize {
        (self.number() >> 16) as usize % end.max(1)
    }
}

/// Run `case` with the numbers of `count` seeds, from 1 on. With `SQUIRE_SEED`,
/// begin with that one, and with `SQUIRE_SECONDS`, go on for that long. If one
/// panics, it says which.
pub fn cases(count: u64, mut case: impl FnMut(Random)) {
    let first: u64 = variable("SQUIRE_SEED").unwrap_or(1);
    let time = variable("SQUIRE_SECONDS").map(Duration::from_secs);
    let start = Instant::now();
    let mut done = 0;
    while time.map_or(done < count, |time| start.elapsed() < time) {
        let seed = first.wrapping_add(done);
        let _tells = Tells(seed);
        case(Random::new(seed));
        done += 1;
    }
    println!("{done} cases, from the seed {first} on");
}

fn variable<T: FromStr>(name: &str) -> Option<T> {
    let value = std::env::var(name).ok()?;
    Some(value.parse().unwrap_or_else(|_| panic!("{name} is a number")))
}

struct Tells(u64);

impl Drop for Tells {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("this was the case SQUIRE_SEED={}", self.0);
        }
    }
}
