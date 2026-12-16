//! Spinner: an app that never stops and never waits (milestone 6).
//!
//! A console app (`squire:demo/spinner` in `wit/demo.wit`) that counts in a
//! loop forever. It calls nothing that could wait, so on its own it would
//! keep the CPU: the kernel's timer preempts it every tick (see
//! `squire-sched`), and other tasks, another spinner among them, get their
//! turns. Once a second, by its clock, it prints how far it has counted, so
//! the console shows every instance making progress.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/clock.wit", "../../wit/demo.wit"],
    world: "squire:demo/spinner",
    generate_all,
    // `run` is async in WIT; spinner never waits, so it implements it as a
    // plain function.
    sync: ["export:run"],
});

use squire::clock::clock::now;
use squire::console::console::print;

/// Look at the clock once every this many rounds: reading it is a call into
/// the kernel, much slower than a round.
const ROUNDS_PER_LOOK: u64 = 1 << 12;

const SECOND: u64 = 1_000_000_000;

struct Spinner;

impl Guest for Spinner {
    fn run(_args: Vec<String>) -> Result<(), String> {
        let mut next = now() + SECOND;
        let mut seconds = 0u64;
        let mut rounds = 0u64;
        loop {
            rounds += 1;
            if rounds.is_multiple_of(ROUNDS_PER_LOOK) && now() >= next {
                seconds += 1;
                next += SECOND;
                print(&progress(seconds, rounds));
            }
        }
    }
}

export!(Spinner);

/// What a spinner prints after `seconds`, having counted `rounds`.
fn progress(seconds: u64, rounds: u64) -> String {
    format!("{seconds} s: {rounds} rounds")
}

#[cfg(test)]
mod tests {
    #[test]
    fn progress_reads_well() {
        assert_eq!(super::progress(3, 4096), "3 s: 4096 rounds");
    }
}
