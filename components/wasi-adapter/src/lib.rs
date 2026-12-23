//! A WASI 0.3 adapter (`squire:wasi/adapter` in `wit/wasi-adapter.wit`):
//! WASI's clocks, randomness, environment and exit, served from Squire's
//! own capabilities. Programs built with standard toolchains, such as
//! JavaScript apps componentized with StarlingMonkey, import these; the
//! composition graph composes such a program with this adapter (`plug
//! "system/wasi.wasm"`), so each program gets an adapter of its own, which reaches
//! only what the program's links give it.
//!
//! - `wasi:clocks/monotonic-clock`: the kernel's clock, and its timer for
//!   waiting (an async function in both).
//! - `wasi:clocks/system-clock`: the wall clock, to the second.
//! - `wasi:random/random`: the entropy driver. `insecure` and
//!   `insecure-seed` too: a program gets no weaker randomness than it asks
//!   for.
//! - `wasi:cli/environment`: no variables, no arguments (a console app gets
//!   its arguments from `run`) and no working directory.
//! - `wasi:cli/exit`: prints the status, then traps, which ends the
//!   program the only way a component can end itself.

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/virtio.wit",
        "../../wit/usb.wit",
        "../../wit/nic.wit",
        "../../wit/gen/squire-random.wit",
        "../../wit/wasi/clocks.wit",
        "../../wit/wasi/random.wit",
        "../../wit/wasi/filesystem.wit",
        "../../wit/wasi/sockets.wit",
        "../../wit/wasi/cli.wit",
        "../../wit/wasi-adapter.wit",
    ],
    world: "squire:wasi/adapter",
    generate_all,
});

use exports::wasi::cli::{environment, exit};
use exports::wasi::clocks::{monotonic_clock, system_clock};
use exports::wasi::random::{insecure, insecure_seed, random};
use squire::clock::{clock, timer, wall_clock};
use squire::console::console::print;
use squire::random::entropy;

/// The most bytes one call to the entropy driver returns.
const MAX_ENTROPY: u64 = 4096;

const SECOND: u64 = 1_000_000_000;

struct Adapter;

impl environment::Guest for Adapter {
    fn get_environment() -> Vec<(String, String)> {
        Vec::new()
    }

    fn get_arguments() -> Vec<String> {
        Vec::new()
    }

    fn get_initial_cwd() -> Option<String> {
        None
    }
}

impl exit::Guest for Adapter {
    fn exit(status: Result<(), ()>) {
        exit_with(match status {
            Ok(()) => 0,
            Err(()) => 1,
        })
    }

    fn exit_with_code(status_code: u8) {
        exit_with(status_code)
    }
}

/// End the program: print why, then trap.
fn exit_with(code: u8) -> ! {
    print(&format!("exited with status {code}"));
    std::process::abort()
}

impl monotonic_clock::Guest for Adapter {
    fn now() -> u64 {
        clock::now()
    }

    fn get_resolution() -> u64 {
        // The kernel reads a counter of at least 1 MHz; it does not say
        // how much finer it is.
        1_000
    }

    async fn wait_until(when: u64) {
        let now = clock::now();
        if when > now {
            timer::wait_for(when - now).await;
        }
    }

    async fn wait_for(how_long: u64) {
        timer::wait_for(how_long).await;
    }
}

impl system_clock::Guest for Adapter {
    fn now() -> system_clock::Instant {
        system_clock::Instant {
            seconds: i64::try_from(wall_clock::now()).unwrap_or(i64::MAX),
            nanoseconds: 0,
        }
    }

    fn get_resolution() -> u64 {
        SECOND
    }
}

impl random::Guest for Adapter {
    fn get_random_bytes(max_len: u64) -> Vec<u8> {
        entropy_bytes(max_len)
    }

    fn get_random_u64() -> u64 {
        entropy_u64()
    }
}

impl insecure::Guest for Adapter {
    fn get_insecure_random_bytes(max_len: u64) -> Vec<u8> {
        entropy_bytes(max_len)
    }

    fn get_insecure_random_u64() -> u64 {
        entropy_u64()
    }
}

impl insecure_seed::Guest for Adapter {
    fn get_insecure_seed() -> (u64, u64) {
        (entropy_u64(), entropy_u64())
    }
}

/// Up to `max_len` bytes from the entropy driver: as many as it gives in
/// one call (WASI allows short reads), and none for none.
fn entropy_bytes(max_len: u64) -> Vec<u8> {
    if max_len == 0 {
        return Vec::new();
    }
    // At most MAX_ENTROPY, which fits a u32.
    entropy_read(max_len.min(MAX_ENTROPY) as u32)
}

fn entropy_u64() -> u64 {
    let mut bytes = [0; 8];
    let mut filled = 0;
    while filled < bytes.len() {
        let chunk = entropy_read((bytes.len() - filled) as u32);
        bytes[filled..filled + chunk.len()].copy_from_slice(&chunk);
        filled += chunk.len();
    }
    u64::from_le_bytes(bytes)
}

/// `len` bytes (1 to [`MAX_ENTROPY`]) from the driver. WASI's random
/// functions cannot fail, so if the driver cannot give them, the program
/// traps rather than run on without randomness.
fn entropy_read(len: u32) -> Vec<u8> {
    match entropy::read(len) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => panic!("the entropy driver returned no bytes"),
        Err(error) => {
            print(&format!("no entropy for WASI's random functions: {error}"));
            std::process::abort()
        }
    }
}

export!(Adapter);
