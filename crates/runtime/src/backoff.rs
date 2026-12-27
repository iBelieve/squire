//! How long an instance that crashed waits before a fresh one takes its
//! place: not at all at first, then twice as long each time, so that one that
//! crashes whenever it starts leaves the CPU to others.

/// How long the second crash in a row waits.
const FIRST_NS: u64 = 1_000_000_000;

/// The longest wait.
const LONGEST_NS: u64 = 60_000_000_000;

/// Once an instance ran this long, its next crash is as its first.
const STEADY_NS: u64 = 60_000_000_000;

/// An instance's crashes in a row.
#[derive(Default)]
pub(crate) struct Backoff {
    crashes: u32,
    /// When the one that runs now took the last one's place.
    since: u64,
}

impl Backoff {
    /// The instance crashed at `now`: how long to wait.
    pub(crate) fn crashed(&mut self, now: u64) -> u64 {
        if now.saturating_sub(self.since) >= STEADY_NS {
            self.crashes = 0;
        }
        let wait = match self.crashes {
            0 => 0,
            n => (FIRST_NS << (n - 1).min(6)).min(LONGEST_NS),
        };
        self.crashes = self.crashes.saturating_add(1);
        self.since = now.saturating_add(wait);
        wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn it_waits_longer_each_time_until_one_runs_well() {
        let mut backoff = Backoff::default();
        let mut now = 5;
        // Each one crashes a second after it starts.
        let mut crash = |ran: u64| {
            now += ran * FIRST_NS;
            let wait = backoff.crashed(now);
            now += wait;
            wait / FIRST_NS
        };
        let waits: Vec<u64> = (0..10).map(|_| crash(1)).collect();
        assert_eq!(waits, [0, 1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(crash(59), 60);
        assert_eq!([crash(60), crash(1), crash(1)], [0, 1, 2]);
    }
}
