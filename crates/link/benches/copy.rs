//! What a call over a kernel link costs, by how much data it carries.
//!
//!     cargo bench -p squire-link
//!
//! A caller calls a provider in a loop: with nothing, with a list or string
//! of some size as the parameter, for one as the result, and with a list in
//! a method of a resource. Neither side touches the data, so the time is
//! the link's. Prints nanoseconds per call, the best of a few rounds.

use squire_link::{Callee, Cleanups, Links};
use squire_sched::{Clock, Scheduler};
use std::time::{Duration, Instant};
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, Result, Store};

/// How long to measure each case for, in each of [`ROUNDS`].
const ROUND: Duration = Duration::from_millis(100);
const ROUNDS: usize = 5;

/// The sizes to pass, in bytes: a small message, a full network frame, a
/// page, and the largest request the disk driver makes.
const SIZES: [u32; 4] = [64, 1514, 4096, 65536];

/// The functions of [`API`] that carry data, and what to print for each.
const PASSES: [(&str, &str); 6] = [
    ("send-bytes", "list<u8>, as a parameter"),
    ("get-bytes", "list<u8>, as a result"),
    ("send-words", "list<u32>, as a parameter"),
    ("get-words", "list<u32>, as a result"),
    ("send-string", "string, as a parameter"),
    ("[method]conn.send", "list<u8>, to a method"),
];

/// The interface, as an instance type's exports.
const API: &str = r#"
    (export "conn" (type $conn (sub resource)))
    (export "nop" (func))
    (export "open" (func (result (own $conn))))
    (export "send-bytes" (func (param "x" (list u8))))
    (export "get-bytes" (func (param "size" u32) (result (list u8))))
    (export "send-words" (func (param "x" (list u32))))
    (export "get-words" (func (param "size" u32) (result (list u32))))
    (export "send-string" (func (param "x" string)))
    (export "[method]conn.send" (func (param "self" (borrow $conn)) (param "x" (list u8))))
"#;

/// Memory with room for the largest value at 65536, which is where every
/// allocation goes.
const LIBC: &str = r#"
  (core module $libc
    (memory (export "mem") 3)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 65536)))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "mem" (core memory $mem))
  (alias core export $libc "realloc" (core func $realloc))
"#;

fn provider() -> String {
    format!(
        r#"
(component
  {LIBC}
  (type $conn (resource (rep i32)))
  (core func $new (canon resource.new $conn))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "new" (func $new (param i32) (result i32)))
    (func (export "nop"))
    (func (export "open") (result i32) (call $new (i32.const 1)))
    (func (export "take") (param i32 i32))
    (func (export "method") (param i32 i32 i32))
    ;; `size` bytes, or as many fours of them.
    (func (export "bytes") (param i32) (result i32)
      (i32.store (i32.const 0) (i32.const 65536))
      (i32.store (i32.const 4) (local.get 0))
      (i32.const 0))
    (func (export "words") (param i32) (result i32)
      (i32.store (i32.const 0) (i32.const 65536))
      (i32.store (i32.const 4) (i32.shr_u (local.get 0) (i32.const 2)))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $mem))
    (export "new" (func $new))))))
  (func $nop (canon lift (core func $i "nop")))
  (func $open (result (own $conn)) (canon lift (core func $i "open")))
  (func $send-bytes (param "x" (list u8))
    (canon lift (core func $i "take") (memory $mem) (realloc $realloc)))
  (func $get-bytes (param "size" u32) (result (list u8))
    (canon lift (core func $i "bytes") (memory $mem)))
  (func $send-words (param "x" (list u32))
    (canon lift (core func $i "take") (memory $mem) (realloc $realloc)))
  (func $get-words (param "size" u32) (result (list u32))
    (canon lift (core func $i "words") (memory $mem)))
  (func $send-string (param "x" string)
    (canon lift (core func $i "take") (memory $mem) (realloc $realloc)))
  (func $method (param "self" (borrow $conn)) (param "x" (list u8))
    (canon lift (core func $i "method") (memory $mem) (realloc $realloc)))
  ;; Exported functions must name the resource type as it is exported, so
  ;; they are re-exported by a small component, as wit-component does it.
  (component $api
    (import "conn" (type $c (sub resource)))
    (import "open" (func $open (result (own $c))))
    (import "method" (func $method (param "self" (borrow $c)) (param "x" (list u8))))
    (import "nop" (func $nop))
    (import "send-bytes" (func $send-bytes (param "x" (list u8))))
    (import "get-bytes" (func $get-bytes (param "size" u32) (result (list u8))))
    (import "send-words" (func $send-words (param "x" (list u32))))
    (import "get-words" (func $get-words (param "size" u32) (result (list u32))))
    (import "send-string" (func $send-string (param "x" string)))
    (export $e "conn" (type $c))
    (export "open" (func $open) (func (result (own $e))))
    (export "[method]conn.send" (func $method)
      (func (param "self" (borrow $e)) (param "x" (list u8))))
    (export "nop" (func $nop))
    (export "send-bytes" (func $send-bytes))
    (export "get-bytes" (func $get-bytes))
    (export "send-words" (func $send-words))
    (export "get-words" (func $get-words))
    (export "send-string" (func $send-string)))
  (instance $api (instantiate $api
    (with "conn" (type $conn))
    (with "open" (func $open))
    (with "method" (func $method))
    (with "nop" (func $nop))
    (with "send-bytes" (func $send-bytes))
    (with "get-bytes" (func $get-bytes))
    (with "send-words" (func $send-words))
    (with "get-words" (func $get-words))
    (with "send-string" (func $send-string))))
  (export "test:link/api" (instance $api)))
"#
    )
}

/// Exports, for each function of [`API`], a loop that calls it `times`
/// times with `size` bytes.
fn caller() -> String {
    // The core functions the lowered ones are, and one call of each.
    let calls = [
        ("nop", "", "(call $f)"),
        (
            "send-bytes",
            "(param i32 i32)",
            "(call $f (i32.const 65536) (local.get $size))",
        ),
        (
            "get-bytes",
            "(param i32 i32)",
            "(call $f (local.get $size) (i32.const 0))",
        ),
        (
            "send-words",
            "(param i32 i32)",
            "(call $f (i32.const 65536) (i32.shr_u (local.get $size) (i32.const 2)))",
        ),
        (
            "get-words",
            "(param i32 i32)",
            "(call $f (local.get $size) (i32.const 0))",
        ),
        (
            "send-string",
            "(param i32 i32)",
            "(call $f (i32.const 65536) (local.get $size))",
        ),
        (
            "[method]conn.send",
            "(param i32 i32 i32)",
            "(call $f (local.get $conn) (i32.const 65536) (local.get $size))",
        ),
    ];
    let mut loops = String::new();
    for (i, (name, params, call)) in calls.iter().enumerate() {
        // An export's name is a plain word: `conn.send` has no place in one.
        let export = export_name(name);
        loops += &format!(
            r#"
  (alias export $api "{name}" (func $f{i}))
  (core func $f{i} (canon lower (func $f{i}) (memory $mem) (realloc $realloc)))
  (core module $m{i}
    (import "" "f" (func $f {params}))
    (import "" "open" (func $open (result i32)))
    (func (export "loop") (param $size i32) (param $times i32)
      (local $conn i32)
      (local.set $conn (call $open))
      (loop $next
        {call}
        (local.set $times (i32.sub (local.get $times) (i32.const 1)))
        (br_if $next (local.get $times)))))
  (core instance $i{i} (instantiate $m{i} (with "" (instance
    (export "f" (func $f{i}))
    (export "open" (func $open))))))
  (func (export "{export}") (param "size" u32) (param "times" u32) (canon lift (core func $i{i} "loop")))
"#
        );
    }
    format!(
        r#"
(component
  (import "test:link/api" (instance $api {API}))
  {LIBC}
  (alias export $api "open" (func $open))
  (core func $open (canon lower (func $open)))
  {loops})
"#
    )
}

/// What the caller calls its loop over the function `name`.
fn export_name(name: &str) -> &str {
    if name.starts_with('[') { "method" } else { name }
}

struct HostClock(Instant);

impl Clock for HostClock {
    fn now_ns(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }

    fn idle(&self, _core: usize, _until: Option<u64>, _woken: &dyn Fn() -> bool) {
        std::thread::yield_now();
    }
}

fn main() -> Result<()> {
    let clock: &'static HostClock = Box::leak(Box::new(HostClock(Instant::now())));
    let scheduler = Scheduler::new(clock);
    let handle = scheduler.handle();
    scheduler.handle().spawn(async move {
        measure(Links::new(handle, Cleanups::default())).await.unwrap();
    });
    scheduler.run(0);
    Ok(())
}

async fn measure(mut links: Links<()>) -> Result<()> {
    let engine = Engine::new(&squire_engine::Tier::Optimized.config(None)?)?;
    let provider = Component::new(&engine, provider())?;
    let mut store = Store::new(&engine, ());
    store.set_epoch_deadline(u64::MAX);
    let instance = Linker::new(&engine)
        .instantiate_async(&mut store, &provider)
        .await?;
    let id = links.add(Callee::new("provider", store, instance, &provider, None, None));

    let caller = Component::new(&engine, caller())?;
    let mut linker = Linker::new(&engine);
    links.link(&mut linker, &caller, "test:link/api", id, |links| links)?;
    let mut store = Store::new(&engine, links);
    store.set_epoch_deadline(u64::MAX);
    let instance = linker.instantiate_async(&mut store, &caller).await?;

    print!("{:28}", "ns per call, for bytes:");
    for size in SIZES {
        print!("{size:>10}");
    }
    println!();
    for (name, what) in [("nop", "nothing")].into_iter().chain(PASSES) {
        let func = instance.get_typed_func::<(u32, u32), ()>(&mut store, export_name(name))?;
        print!("{what:28}");
        for size in SIZES {
            let mut times = 1;
            let mut best = f64::INFINITY;
            let mut rounds = 0;
            while rounds < ROUNDS {
                let start = Instant::now();
                func.call_async(&mut store, (size, times)).await?;
                let took = start.elapsed();
                if took < ROUND / 2 {
                    times *= 2;
                    continue;
                }
                best = best.min(took.as_nanos() as f64 / f64::from(times));
                rounds += 1;
            }
            print!("{best:>10.0}");
            if name == "nop" {
                break;
            }
        }
        println!();
    }
    Ok(())
}
