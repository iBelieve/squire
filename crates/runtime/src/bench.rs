//! Timing calls between components (milestone 4).
//!
//! An app that exports `squire:ping/bench` (`wit/ping.wit`), like `ping`,
//! makes a batch of calls of one kind to `pong` whenever the kernel asks,
//! and the kernel times the batch. It does so for each kind of call, once
//! over fused links and once over kernel links, and prints the two side by
//! side. Each batch returns a checksum, which is checked, so a broken link
//! cannot pass for a fast one.

use crate::{Guest, Platform, log};
use alloc::vec::Vec;
use squire_link::ProviderId;
use wasmtime::component::Instance;
use wasmtime::{Result, Store, bail, format_err};

mod ping {
    wasmtime::component::bindgen!({
        path: ["../../wit/console.wit", "../../wit/ping.wit"],
        world: "squire:ping/ping-app",
    });
}

use ping::exports::squire::ping::bench::{Call, GuestIndices};

/// The interface an app offers its benchmark through.
const BENCH: &str = "squire:ping/bench@0.1.0";

/// The interface the benchmark calls.
pub(crate) const PONG: &str = "squire:ping/pong@0.1.0";

/// One kind of call to time.
struct Case {
    label: &'static str,
    call: Call,
    /// The string length, for `echo`.
    size: u32,
}

const CASES: &[Case] = &[
    Case {
        label: "local call (baseline)",
        call: Call::Local,
        size: 0,
    },
    Case {
        label: "pong.nop",
        call: Call::Nop,
        size: 0,
    },
    Case {
        label: "counter.add",
        call: Call::CounterAdd,
        size: 0,
    },
    Case {
        label: "new counter + drop",
        call: Call::CounterNew,
        size: 0,
    },
    Case {
        label: "echo, 16 B string",
        call: Call::Echo,
        size: 16,
    },
    Case {
        label: "echo, 4 KiB string",
        call: Call::Echo,
        size: 4096,
    },
];

/// Nanoseconds per call, for each of [`CASES`], and for the kernel calling
/// `pong.nop` itself where pong has an instance of its own.
pub(crate) struct Results {
    cases: Vec<u64>,
    kernel_to_pong: Option<u64>,
}

/// Whether the app `instance` offers a benchmark.
pub(crate) fn offered(store: &mut Store<Guest>, instance: &Instance) -> bool {
    instance.get_export_index(store, None, BENCH).is_some()
}

/// Time `iterations` calls of each kind. `pong` is the kernel link to pong,
/// if the app has one.
pub(crate) fn run(
    platform: &dyn Platform,
    store: &mut Store<Guest>,
    instance: &Instance,
    iterations: u32,
    pong: Option<ProviderId>,
) -> Result<Results> {
    let iterations = iterations.max(1);
    let bench = GuestIndices::new(&instance.instance_pre(&*store))?.load(&mut *store, instance)?;
    let mut cases = Vec::new();
    for case in CASES {
        // A first round, so one-time costs (growing memories, first-use
        // paths) stay out of the timing.
        bench.call_run(&mut *store, case.call, 10, case.size)?;
        let start = platform.now_ns();
        let sum = bench.call_run(&mut *store, case.call, iterations, case.size)?;
        let elapsed = platform.now_ns() - start;
        let expected = checksum(case, iterations);
        if sum != expected {
            bail!("{}: checksum {sum}, expected {expected}", case.label);
        }
        cases.push(elapsed / u64::from(iterations));
    }
    let kernel_to_pong = match pong {
        Some(pong) => Some(kernel_to_pong(platform, store, pong, iterations)?),
        None => None,
    };
    Ok(Results {
        cases,
        kernel_to_pong,
    })
}

/// What `bench.run` returns for `case` when every call did its job.
fn checksum(case: &Case, iterations: u32) -> u64 {
    let n = u64::from(iterations);
    match case.call {
        // `local` adds up i & 1 for each i below n.
        Call::Local => n / 2,
        // The counter starts at 0 and gains 1 per call.
        Call::Nop | Call::CounterAdd | Call::CounterNew => n,
        Call::Echo => n * u64::from(case.size),
    }
}

/// Nanoseconds per call for the kernel calling pong's `nop` directly.
fn kernel_to_pong(
    platform: &dyn Platform,
    store: &mut Store<Guest>,
    pong: ProviderId,
    iterations: u32,
) -> Result<u64> {
    let (store, instance) = store.data_mut().links.provider(pong);
    let interface = instance
        .get_export_index(&mut *store, None, PONG)
        .ok_or_else(|| format_err!("pong does not export {PONG}"))?;
    let nop = instance
        .get_export_index(&mut *store, Some(&interface), "nop")
        .ok_or_else(|| format_err!("pong has no nop"))?;
    let nop = instance.get_typed_func::<(), ()>(&mut *store, &nop)?;
    nop.call(&mut *store, ())?;
    let start = platform.now_ns();
    for _ in 0..iterations {
        nop.call(&mut *store, ())?;
    }
    Ok((platform.now_ns() - start) / u64::from(iterations))
}

/// Print fused and kernel link timings side by side.
pub(crate) fn print(
    platform: &dyn Platform,
    app: &str,
    services: &str,
    iterations: u32,
    fused: Option<Results>,
    kernel: Option<Results>,
) {
    let cell = |results: &Option<Results>, i: usize| match results {
        Some(results) => alloc::format!("{}", results.cases[i]),
        None => "-".into(),
    };
    log!(
        platform,
        "bench: calls from {app} to {services}, in ns per call (average of {})",
        iterations.max(1)
    );
    log!(
        platform,
        "bench:   {:<24}{:>12}{:>13}",
        "call",
        "fused link",
        "kernel link"
    );
    for (i, case) in CASES.iter().enumerate() {
        log!(
            platform,
            "bench:   {:<24}{:>12}{:>13}",
            case.label,
            cell(&fused, i),
            cell(&kernel, i)
        );
    }
    if let Some(ns) = kernel.as_ref().and_then(|k| k.kernel_to_pong) {
        log!(
            platform,
            "bench:   {:<24}{:>12}{:>13}",
            "kernel calls pong.nop",
            "-",
            ns
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{CASES, Call, checksum};
    use alloc::vec::Vec;

    #[test]
    fn checksums_count_what_each_call_returns() {
        let sums: Vec<u64> = CASES.iter().map(|case| checksum(case, 1001)).collect();
        // local adds i & 1, echo the length of each string.
        assert_eq!(sums, [500, 1001, 1001, 1001, 1001 * 16, 1001 * 4096]);
        assert!(matches!(CASES[0].call, Call::Local));
    }
}
