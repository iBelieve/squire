//! Beat: two timers at once in one component (milestone 6).
//!
//! A console app (`squire:demo/beat` in `wit/demo.wit`) that waits on the
//! kernel's timer with `wait-for`, an async function of the component
//! model, as in WASI 0.3. It runs two loops at once inside the component, a
//! tick every 300 ms and a tock every 500 ms: while one waits, the other can
//! run, so the ticks and tocks interleave (tick, tock, tick, tick, tock,
//! tick) instead of one loop running after the other.
//!
//! Its first argument after its name is how many ticks to beat (default 4);
//! it beats half as many tocks.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/clock.wit", "../../wit/demo.wit"],
    world: "squire:demo/beat",
    generate_all,
});

use core::future::{Future, poll_fn};
use core::pin::pin;
use core::task::Poll;
use squire::clock::timer::wait_for;
use squire::console::console::print;

const MILLISECOND: u64 = 1_000_000;

struct Beat;

impl Guest for Beat {
    async fn run(args: Vec<String>) -> Result<(), String> {
        let ticks = match args.get(1) {
            Some(n) => n.parse().map_err(|_| format!("not a number of ticks: {n}"))?,
            None => 4,
        };
        both(
            every(300 * MILLISECOND, "tick", ticks),
            every(500 * MILLISECOND, "tock", ticks / 2),
        )
        .await;
        print(&format!(
            "{ticks} ticks and {} tocks, at the same time",
            ticks / 2
        ));
        Ok(())
    }
}

export!(Beat);

/// Print `what` and a count `times` times, waiting `period` nanoseconds
/// before each.
async fn every(period: u64, what: &str, times: u32) {
    for i in 1..=times {
        wait_for(period).await;
        print(&format!("{what} {i}"));
    }
}

/// Run `a` and `b` at once, until both are done.
async fn both(a: impl Future<Output = ()>, b: impl Future<Output = ()>) {
    let (mut a, mut b) = (pin!(a), pin!(b));
    let (mut a_done, mut b_done) = (false, false);
    poll_fn(|cx| {
        a_done = a_done || a.as_mut().poll(cx).is_ready();
        b_done = b_done || b.as_mut().poll(cx).is_ready();
        match a_done && b_done {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
}
