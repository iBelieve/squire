//! Streams over kernel links, between small components written in the
//! component model's text format: a writer, a reader, and one that passes
//! on what the writer gave it.

use squire_link::{Callee, Cleanups, Links, MAX_STREAMS};
use squire_sched::{Clock, Handle, Scheduler};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wasmtime::component::{Component, Instance, Linker};
use wasmtime::{Engine, Result, Store};

/// The interface, but for `open` and `bare`, as an instance type's exports.
const REST: &str = r#"
    (type $bytes (stream u8))
    (export "take" (func async (param "s" (tuple (stream u8) (future (result (error string)))))))
    (export "try" (func async (result (result $bytes (error string)))))
    (export "long" (func async (result (tuple (stream u8) (future (result (error string)))))))
    (export "taken" (func (result u32)))
    (export "written" (func (result u32)))
    (export "words" (func async (result (stream u32))))
"#;

const OPEN: &str = r#"async (param "total" u32) (param "part" u32) (param "how" u32)"#;
const PAIR: &str = "(result (tuple (stream u8) (future (result (error string)))))";

/// `open` gives a stream of `total` sevens, which it writes `part` at a time
/// after it returned, and a future that says how it went. With `how` 1, the
/// stream fails after its first part, and with 2, the instance traps there.
/// `bare` is the same without the future, and `try` gives a stream that it
/// drops at once. `take` reads a stream after it returned, and `taken` says
/// how much it got so far, and a million more for each stream that failed.
/// `long` gives an empty stream with a long message.
const WRITER: &str = r#"
(component
  (core module $libc (memory (export "mem") 3)
    (data (i32.const 32) "no more"))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "mem" (core memory $mem))
  (type $s (stream u8))
  (type $f (future (result (error string))))
  (type $w (stream u32))
  (core func $return-pair (canon task.return (result (tuple $s $f)) (memory $mem)))
  (core func $return-bare (canon task.return (result $s) (memory $mem)))
  (core func $return-words (canon task.return (result $w) (memory $mem)))
  (core func $return-try (canon task.return (result (result $s (error string))) (memory $mem)))
  (core func $return-none (canon task.return))
  (core func $new (canon stream.new $s))
  (core func $new-words (canon stream.new $w))
  (core func $new-end (canon future.new $f))
  (core func $write (canon stream.write $s (memory $mem)))
  (core func $read (canon stream.read $s (memory $mem)))
  (core func $write-end (canon future.write $f (memory $mem)))
  (core module $alloc (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 1024)))
  (core instance $alloc (instantiate $alloc))
  (alias core export $alloc "realloc" (core func $realloc))
  (core func $read-end (canon future.read $f (memory $mem) (realloc $realloc)))
  (core func $drop-writer (canon stream.drop-writable $s))
  (core func $drop-reader (canon stream.drop-readable $s))
  (core func $drop-end (canon future.drop-writable $f))
  (core func $drop-read-end (canon future.drop-readable $f))
  (core module $m
    (import "" "mem" (memory 3))
    (import "" "return-pair" (func $return-pair (param i32 i32)))
    (import "" "return-bare" (func $return-bare (param i32)))
    (import "" "return-words" (func $return-words (param i32)))
    (import "" "return-try" (func $return-try (param i32 i32 i32)))
    (import "" "return-none" (func $return-none))
    (import "" "new" (func $new (result i64)))
    (import "" "new-words" (func $new-words (result i64)))
    (import "" "new-end" (func $new-end (result i64)))
    (import "" "write" (func $write (param i32 i32 i32) (result i32)))
    (import "" "read" (func $read (param i32 i32 i32) (result i32)))
    (import "" "write-end" (func $write-end (param i32 i32) (result i32)))
    (import "" "drop-writer" (func $drop-writer (param i32)))
    (import "" "drop-reader" (func $drop-reader (param i32)))
    (import "" "read-end" (func $read-end (param i32 i32) (result i32)))
    (import "" "drop-end" (func $drop-end (param i32)))
    (import "" "drop-read-end" (func $drop-read-end (param i32)))
    (global $written (mut i32) (i32.const 0))
    (global $taken (mut i32) (i32.const 0))
    (func (export "written") (result i32) (global.get $written))
    (func (export "taken") (result i32) (global.get $taken))
    (func $second (param i64) (result i32)
      (i32.wrap_i64 (i64.shr_u (local.get 0) (i64.const 32))))
    (func $send (param $to i32) (param $left i32) (param $part i32) (param $how i32)
      (local $count i32) (local $r i32)
      (memory.fill (i32.const 65536) (i32.const 7) (local.get $part))
      (block $done (loop $next
        (br_if $done (i32.eqz (local.get $left)))
        (local.set $count (select (local.get $left) (local.get $part)
          (i32.lt_u (local.get $left) (local.get $part))))
        (local.set $r (call $write (local.get $to) (i32.const 65536) (local.get $count)))
        (local.set $count (i32.shr_u (local.get $r) (i32.const 4)))
        (global.set $written (i32.add (global.get $written) (local.get $count)))
        (local.set $left (i32.sub (local.get $left) (local.get $count)))
        (br_if $done (i32.and (local.get $r) (i32.const 15)))
        (if (i32.eq (local.get $how) (i32.const 2)) (then unreachable))
        (br_if $next (i32.eqz (local.get $how)))))
      (call $drop-writer (local.get $to)))
    (func (export "open") (param $total i32) (param $part i32) (param $how i32)
      (local $s i64) (local $f i64)
      (local.set $s (call $new))
      (local.set $f (call $new-end))
      (call $return-pair (i32.wrap_i64 (local.get $s)) (i32.wrap_i64 (local.get $f)))
      (call $send (call $second (local.get $s)) (local.get $total) (local.get $part) (local.get $how))
      ;; `ok`, or `err("no more")`.
      (i32.store8 (i32.const 0) (local.get $how))
      (i32.store (i32.const 4) (i32.const 32))
      (i32.store (i32.const 8) (i32.const 7))
      (drop (call $write-end (call $second (local.get $f)) (i32.const 0)))
      (call $drop-end (call $second (local.get $f))))
    (func (export "bare") (param $total i32) (param $part i32) (param $how i32)
      (local $s i64)
      (local.set $s (call $new))
      (call $return-bare (i32.wrap_i64 (local.get $s)))
      (call $send (call $second (local.get $s)) (local.get $total) (local.get $part) (local.get $how)))
    (func (export "words") (call $return-words (i32.wrap_i64 (call $new-words))))
    (func (export "try")
      (local $s i64)
      (local.set $s (call $new))
      (call $return-try (i32.const 0) (i32.wrap_i64 (local.get $s)) (i32.const 0))
      (call $drop-writer (call $second (local.get $s))))
    (func (export "long")
      (local $s i64) (local $f i64)
      (local.set $s (call $new))
      (local.set $f (call $new-end))
      (call $return-pair (i32.wrap_i64 (local.get $s)) (i32.wrap_i64 (local.get $f)))
      (call $drop-writer (call $second (local.get $s)))
      (memory.fill (i32.const 65536) (i32.const 65) (i32.const 100000))
      (i32.store8 (i32.const 0) (i32.const 1))
      (i32.store (i32.const 4) (i32.const 65536))
      (i32.store (i32.const 8) (i32.const 100000))
      (drop (call $write-end (call $second (local.get $f)) (i32.const 0)))
      (call $drop-end (call $second (local.get $f))))
    (func (export "take") (param $s i32) (param $f i32)
      (local $r i32)
      (call $return-none)
      (loop $next
        (local.set $r (call $read (local.get $s) (i32.const 65536) (i32.const 300)))
        (global.set $taken (i32.add (global.get $taken) (i32.shr_u (local.get $r) (i32.const 4))))
        (br_if $next (i32.eqz (i32.and (local.get $r) (i32.const 15)))))
      (call $drop-reader (local.get $s))
      (drop (call $read-end (local.get $f) (i32.const 16)))
      (if (i32.load8_u (i32.const 16)) (then
        (global.set $taken (i32.add (global.get $taken) (i32.const 1000000)))))
      (call $drop-read-end (local.get $f))))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $mem))
    (export "return-pair" (func $return-pair))
    (export "return-bare" (func $return-bare))
    (export "return-words" (func $return-words))
    (export "return-try" (func $return-try))
    (export "return-none" (func $return-none))
    (export "read-end" (func $read-end))
    (export "drop-read-end" (func $drop-read-end))
    (export "new" (func $new))
    (export "new-words" (func $new-words))
    (export "new-end" (func $new-end))
    (export "write" (func $write))
    (export "read" (func $read))
    (export "write-end" (func $write-end))
    (export "drop-writer" (func $drop-writer))
    (export "drop-reader" (func $drop-reader))
    (export "drop-end" (func $drop-end))))))
  (func $open async (param "total" u32) (param "part" u32) (param "how" u32) (result (tuple $s $f))
    (canon lift (core func $i "open") async (memory $mem)))
  (func $bare async (param "total" u32) (param "part" u32) (param "how" u32) (result $s)
    (canon lift (core func $i "bare") async (memory $mem)))
  (func $words async (result $w) (canon lift (core func $i "words") async (memory $mem)))
  (func $take async (param "s" (tuple $s $f)) (canon lift (core func $i "take") async (memory $mem)))
  (func $try async (result (result $s (error string))) (canon lift (core func $i "try") async (memory $mem)))
  (func $long async (result (tuple $s $f)) (canon lift (core func $i "long") async (memory $mem)))
  (func $taken (result u32) (canon lift (core func $i "taken")))
  (func $written (result u32) (canon lift (core func $i "written")))
  (instance (export "test:link/bytes")
    (export "open" (func $open))
    (export "bare" (func $bare))
    (export "words" (func $words))
    (export "take" (func $take))
    (export "try" (func $try))
    (export "long" (func $long))
    (export "taken" (func $taken))
    (export "written" (func $written))))
"#;

/// Gives what the writer's `open` and `bare` give it.
fn middle() -> String {
    format!(
        r#"
(component
  (import "test:link/bytes" (instance $w
    (export "open" (func {OPEN} {PAIR}))
    (export "bare" (func {OPEN} (result (stream u8))))
    {REST}))
  (core module $libc (memory (export "mem") 1))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "mem" (core memory $mem))
  (core func $open (canon lower (func $w "open") (memory $mem)))
  (core func $bare (canon lower (func $w "bare") (memory $mem)))
  (core module $m
    (import "" "open" (func $open (param i32 i32 i32 i32)))
    (import "" "bare" (func $bare (param i32 i32 i32) (result i32)))
    (func (export "open") (param i32 i32 i32) (result i32)
      (call $open (local.get 0) (local.get 1) (local.get 2) (i32.const 8))
      (i32.const 8))
    (func (export "bare") (param i32 i32 i32) (result i32)
      (call $bare (local.get 0) (local.get 1) (local.get 2)))
    ;; The others are not for it to answer.
    (func (export "gives") (result i32) unreachable)
    (func (export "takes") (param i32 i32) unreachable))
  (core instance $i (instantiate $m (with "" (instance
    (export "open" (func $open))
    (export "bare" (func $bare))))))
  (func $open2 {OPEN} {PAIR} (canon lift (core func $i "open") (memory $mem)))
  (func $bare2 {OPEN} (result (stream u8)) (canon lift (core func $i "bare") (memory $mem)))
  (func $words async (result (stream u32)) (canon lift (core func $i "gives")))
  (func $take async (param "s" (tuple (stream u8) (future (result (error string)))))
    (canon lift (core func $i "takes")))
  (type $bytes (stream u8))
  (func $try async (result (result $bytes (error string))) (canon lift (core func $i "gives") (memory $mem)))
  (func $long async {PAIR} (canon lift (core func $i "gives") (memory $mem)))
  (func $count (result u32) (canon lift (core func $i "gives")))
  (instance (export "test:link/bytes")
    (export "open" (func $open2))
    (export "bare" (func $bare2))
    (export "words" (func $words))
    (export "take" (func $take))
    (export "try" (func $try))
    (export "long" (func $long))
    (export "taken" (func $count))
    (export "written" (func $count))))
"#
    )
}

/// `read` opens a stream, and reads `want` at a time until it ends, or it
/// got `stop`: it returns how much. If it reached the end, `ending` is how
/// the stream says that it went. `read-bare` is the same without that.
/// `start` opens a stream and reads `stop` bytes, and `rest` the others.
/// `send` writes a stream that the writer takes, and traps before the end if
/// `fails`. `keep` opens as many as it is told, `try` says whether it got a
/// stream, `long` leaves how its stream ended for `ending`, and `words` asks
/// for a stream of words.
fn reader() -> String {
    format!(
        r#"
(component
  (import "test:link/bytes" (instance $w
    (export "open" (func {OPEN} {PAIR}))
    (export "bare" (func {OPEN} (result (stream u8))))
    {REST}))
  (type $s (stream u8))
  (type $f (future (result (error string))))
  (core module $libc
    (memory (export "mem") 3)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 65536)))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "mem" (core memory $mem))
  (alias core export $libc "realloc" (core func $realloc))
  (core func $open (canon lower (func $w "open") (memory $mem)))
  (core func $bare (canon lower (func $w "bare") (memory $mem)))
  (core func $take (canon lower (func $w "take")))
  (core func $words (canon lower (func $w "words")))
  (core func $try (canon lower (func $w "try") (memory $mem) (realloc $realloc)))
  (core func $long (canon lower (func $w "long") (memory $mem)))
  (core func $new (canon stream.new $s))
  (core func $new-end (canon future.new $f))
  (core func $write-end (canon future.write $f (memory $mem)))
  (core func $drop-write-end (canon future.drop-writable $f))
  (core func $write (canon stream.write $s (memory $mem)))
  (core func $read (canon stream.read $s (memory $mem)))
  (core func $read-end (canon future.read $f (memory $mem) (realloc $realloc)))
  (core func $drop-writer (canon stream.drop-writable $s))
  (core func $drop-reader (canon stream.drop-readable $s))
  (core func $drop-end (canon future.drop-readable $f))
  (core module $m
    (import "" "mem" (memory 3))
    (import "" "open" (func $open (param i32 i32 i32 i32)))
    (import "" "bare" (func $bare (param i32 i32 i32) (result i32)))
    (import "" "take" (func $take (param i32 i32)))
    (import "" "try" (func $try (param i32)))
    (import "" "long" (func $long (param i32)))
    (import "" "new-end" (func $new-end (result i64)))
    (import "" "write-end" (func $write-end (param i32 i32) (result i32)))
    (import "" "drop-write-end" (func $drop-write-end (param i32)))
    (import "" "words" (func $words (result i32)))
    (import "" "new" (func $new (result i64)))
    (import "" "write" (func $write (param i32 i32 i32) (result i32)))
    (import "" "read" (func $read (param i32 i32 i32) (result i32)))
    (import "" "read-end" (func $read-end (param i32 i32) (result i32)))
    (import "" "drop-writer" (func $drop-writer (param i32)))
    (import "" "drop-reader" (func $drop-reader (param i32)))
    (import "" "drop-end" (func $drop-end (param i32)))
    (global $ended (mut i32) (i32.const 0))
    (global $stream (mut i32) (i32.const 0))
    ;; Read up to `stop` bytes, all of them sevens.
    (func $some (param $s i32) (param $want i32) (param $stop i32) (result i32)
      (local $r i32) (local $got i32) (local $i i32)
      (global.set $ended (i32.const 0))
      (loop $next
        (local.set $r (call $read (local.get $s) (i32.const 65536) (local.get $want)))
        (local.set $i (i32.shr_u (local.get $r) (i32.const 4)))
        (local.set $got (i32.add (local.get $got) (local.get $i)))
        (block $checked (loop $check
          (br_if $checked (i32.eqz (local.get $i)))
          (local.set $i (i32.sub (local.get $i) (i32.const 1)))
          (if (i32.ne (i32.load8_u offset=65536 (local.get $i)) (i32.const 7)) (then unreachable))
          (i32.store8 offset=65536 (local.get $i) (i32.const 0))
          (br $check)))
        (global.set $ended (i32.and (local.get $r) (i32.const 15)))
        (br_if $next (i32.and (i32.eqz (global.get $ended))
          (i32.lt_u (local.get $got) (local.get $stop)))))
      (local.get $got))
    (func (export "read") (param i32 i32 i32) (param $want i32) (param $stop i32) (result i32)
      (local $got i32)
      (call $open (local.get 0) (local.get 1) (local.get 2) (i32.const 0))
      (local.set $got (call $some (i32.load (i32.const 0)) (local.get $want) (local.get $stop)))
      (call $drop-reader (i32.load (i32.const 0)))
      (if (global.get $ended) (then
        (drop (call $read-end (i32.load (i32.const 4)) (i32.const 16)))))
      (call $drop-end (i32.load (i32.const 4)))
      (local.get $got))
    (func (export "ending") (result i32) (i32.const 16))
    (func (export "read-bare") (param i32 i32 i32) (param $want i32) (param $stop i32) (result i32)
      (local $s i32) (local $got i32)
      (local.set $s (call $bare (local.get 0) (local.get 1) (local.get 2)))
      (local.set $got (call $some (local.get $s) (local.get $want) (local.get $stop)))
      (call $drop-reader (local.get $s))
      (local.get $got))
    (func (export "start") (param i32 i32 i32) (param $want i32) (param $stop i32) (result i32)
      (global.set $stream (call $bare (local.get 0) (local.get 1) (local.get 2)))
      (call $some (global.get $stream) (local.get $want) (local.get $stop)))
    (func (export "rest") (result i32)
      (call $some (global.get $stream) (i32.const 1000) (i32.const -1)))
    (func (export "send") (param $left i32) (param $fails i32) (result i32)
      (local $s i64) (local $f i64) (local $to i32) (local $end i32) (local $r i32) (local $sent i32)
      (local.set $s (call $new))
      (local.set $f (call $new-end))
      (local.set $to (i32.wrap_i64 (i64.shr_u (local.get $s) (i64.const 32))))
      (local.set $end (i32.wrap_i64 (i64.shr_u (local.get $f) (i64.const 32))))
      (call $take (i32.wrap_i64 (local.get $s)) (i32.wrap_i64 (local.get $f)))
      (loop $next
        (local.set $r (call $write (local.get $to) (i32.const 65536) (local.get $left)))
        (local.set $r (i32.shr_u (local.get $r) (i32.const 4)))
        (local.set $left (i32.sub (local.get $left) (local.get $r)))
        (local.set $sent (i32.add (local.get $sent) (local.get $r)))
        (br_if $next (i32.and (i32.ne (local.get $r) (i32.const 0)) (i32.ne (local.get $left) (i32.const 0)))))
      (if (local.get $fails) (then unreachable))
      (call $drop-writer (local.get $to))
      (i32.store8 (i32.const 0) (i32.const 0))
      (drop (call $write-end (local.get $end) (i32.const 0)))
      (call $drop-write-end (local.get $end))
      (local.get $sent))
    (func (export "try") (result i32)
      (call $try (i32.const 0))
      (i32.eqz (i32.load8_u (i32.const 0))))
    (func (export "long")
      (call $long (i32.const 0))
      (drop (call $read-end (i32.load (i32.const 4)) (i32.const 16))))
    (func (export "keep") (param $times i32)
      (loop $next
        (drop (call $bare (i32.const 0) (i32.const 1) (i32.const 0)))
        (local.set $times (i32.sub (local.get $times) (i32.const 1)))
        (br_if $next (local.get $times))))
    (func (export "words") (drop (call $words))))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $mem))
    (export "open" (func $open))
    (export "bare" (func $bare))
    (export "take" (func $take))
    (export "try" (func $try))
    (export "long" (func $long))
    (export "words" (func $words))
    (export "new" (func $new))
    (export "new-end" (func $new-end))
    (export "write-end" (func $write-end))
    (export "drop-write-end" (func $drop-write-end))
    (export "write" (func $write))
    (export "read" (func $read))
    (export "read-end" (func $read-end))
    (export "drop-writer" (func $drop-writer))
    (export "drop-reader" (func $drop-reader))
    (export "drop-end" (func $drop-end))))))
  (type $read-type (func async (param "total" u32) (param "part" u32) (param "how" u32)
    (param "want" u32) (param "stop" u32) (result u32)))
  (func (export "read") (type $read-type) (canon lift (core func $i "read")))
  (func (export "read-bare") (type $read-type) (canon lift (core func $i "read-bare")))
  (func (export "start") (type $read-type) (canon lift (core func $i "start")))
  (func (export "rest") async (result u32) (canon lift (core func $i "rest")))
  (func (export "ending") (result (result (error string)))
    (canon lift (core func $i "ending") (memory $mem)))
  (func (export "send") async (param "total" u32) (param "fails" bool) (result u32)
    (canon lift (core func $i "send")))
  (func (export "try") async (result bool) (canon lift (core func $i "try")))
  (func (export "long") async (canon lift (core func $i "long")))
  (func (export "keep") async (param "times" u32) (canon lift (core func $i "keep")))
  (func (export "words") async (canon lift (core func $i "words"))))
"#
    )
}

struct HostClock(Instant);

impl Clock for HostClock {
    fn now_ns(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }

    fn idle(&self, _until: Option<u64>) {
        std::thread::yield_now();
    }
}

/// Run `test` in a scheduler, until it is done, or for half a minute: a
/// stream that nobody moves would wait forever.
fn run<F: Future<Output = Result<()>> + Send + 'static>(test: impl FnOnce(Handle) -> F) -> Result<()> {
    let start = Instant::now();
    let mut scheduler = Scheduler::new(Box::leak(Box::new(HostClock(start))));
    let result = Arc::new(Mutex::new(None));
    let (done, test) = (result.clone(), test(scheduler.handle()));
    scheduler
        .handle()
        .spawn(async move { *done.lock().unwrap() = Some(test.await) });
    loop {
        scheduler.step();
        if let Some(result) = result.lock().unwrap().take() {
            return result;
        }
        assert!(start.elapsed().as_secs() < 30, "the test hangs");
    }
}

/// The store data of every component here.
struct Data {
    links: Links<Data>,
    cleanups: Cleanups,
}

fn engine() -> Engine {
    // The components' calls of the stream functions block, which takes less
    // text than waiting for them does. Squire's own do not use these.
    let mut config = squire_engine::Tier::Optimized.config(None).unwrap();
    config.wasm_component_model_more_async_builtins(true);
    config.wasm_component_model_async_stackful(true);
    Engine::new(&config).unwrap()
}

type Shared = Arc<Callee<Data>>;

/// An instance of the component `text`, linked to `provider` if there is
/// one, and its component.
async fn instance(
    scheduler: &Handle,
    engine: &Engine,
    text: &str,
    provider: Option<&Shared>,
) -> Result<(Store<Data>, Instance, Component)> {
    let component = Component::new(engine, text)?;
    let mut linker = Linker::new(engine);
    let cleanups = Cleanups::default();
    let mut links = Links::new(scheduler.clone(), cleanups.clone());
    if let Some(provider) = provider {
        let id = links.add(provider.clone());
        links.link(
            &mut linker,
            &component,
            "test:link/bytes",
            id,
            |data: &mut Data| &mut data.links,
        )?;
    }
    let mut store = Store::new(engine, Data { links, cleanups });
    store.set_epoch_deadline(u64::MAX);
    let instance = linker.instantiate_async(&mut store, &component).await?;
    Ok((store, instance, component))
}

/// The same as a callee, called `name`.
async fn callee(
    scheduler: &Handle,
    engine: &Engine,
    name: &str,
    text: &str,
    provider: Option<&Shared>,
) -> Result<Shared> {
    let (store, instance, component) = instance(scheduler, engine, text, provider).await?;
    let links = Some((|data| &mut data.links) as squire_link::GetLinks<Data>);
    Ok(Callee::new(name, store, instance, &component, None, links))
}

struct Reader {
    store: Store<Data>,
    instance: Instance,
}

impl Reader {
    /// One that is linked to `provider`.
    async fn new(scheduler: &Handle, engine: &Engine, provider: &Shared) -> Result<Reader> {
        let (store, instance, _) = instance(scheduler, engine, &reader(), Some(provider)).await?;
        Ok(Reader { store, instance })
    }

    async fn call<P, R>(&mut self, name: &str, params: P) -> Result<R>
    where
        P: wasmtime::component::ComponentNamedList + wasmtime::component::Lower + Send + Sync + 'static,
        R: wasmtime::component::ComponentNamedList + wasmtime::component::Lift + Send + Sync + 'static,
    {
        let func = self.instance.get_typed_func::<P, R>(&mut self.store, name)?;
        func.call_async(&mut self.store, params).await
    }

    /// Call `read`, `read-bare` or `start`.
    async fn read(&mut self, name: &str, params: (u32, u32, u32, u32, u32)) -> Result<u32> {
        Ok(self.call::<_, (u32,)>(name, params).await?.0)
    }

    async fn ending(&mut self) -> Result<Result<(), String>, wasmtime::Error> {
        Ok(self.call::<_, (Result<(), String>,)>("ending", ()).await?.0)
    }
}

/// Call `name`, which returns a number, in the callee itself.
async fn ask(callee: &Shared, name: &str) -> Result<u32> {
    let mut live = callee.lock().await;
    let (store, instance) = live.running().expect("it runs");
    let interface = instance
        .get_export_index(&mut *store, None, "test:link/bytes")
        .unwrap();
    let func = instance
        .get_export_index(&mut *store, Some(&interface), name)
        .unwrap();
    let func = instance.get_typed_func::<(), (u32,)>(&mut *store, func)?;
    Ok(func.call_async(store, ()).await?.0)
}

const ALL: u32 = u32::MAX;

/// Lets the other tasks run for a while.
async fn a_while() {
    for _ in 0..100 {
        squire_sched::yield_now().await;
    }
}

#[test]
fn streams_go_through_whatever_their_parts() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        for (total, part, want) in [
            (10_000, 1000, 300),
            (10_000, 300, 1000),
            (5000, 1, 7),
            (0, 1, 1),
            (1_000_000, 100_000, 100_000),
        ] {
            assert_eq!(reader.read("read", (total, part, 0, want, ALL)).await?, total);
            assert_eq!(reader.ending().await?, Ok(()));
            assert_eq!(
                reader.read("read-bare", (total, part, 0, want, ALL)).await?,
                total
            );
        }
        Ok(())
    })
}

#[test]
fn a_stream_can_end_with_an_error() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert_eq!(reader.read("read", (10_000, 1000, 1, 1000, ALL)).await?, 1000);
        assert_eq!(reader.ending().await?, Err("no more".into()));
        Ok(())
    })
}

#[test]
fn a_writer_is_never_ahead_and_stops_with_its_reader() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert_eq!(reader.read("start", (1_000_000, 1000, 0, 500, 2500)).await?, 2500);
        a_while().await;
        // Its stream is open, but whoever wants the writer itself gets it.
        assert_eq!(ask(&writer, "written").await?, 2500);
        assert_eq!(reader.call::<_, (u32,)>("rest", ()).await?.0, 997_500);

        assert_eq!(reader.read("read", (1_000_000, 1000, 0, 1000, 3000)).await?, 3000);
        a_while().await;
        assert_eq!(ask(&writer, "written").await?, 1_003_000);
        Ok(())
    })
}

#[test]
fn a_trap_is_not_the_end_of_a_stream() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert_eq!(reader.read("read", (10_000, 1000, 2, 1000, ALL)).await?, 1000);
        let ending = reader.ending().await?.unwrap_err();
        assert!(ending.starts_with("writer trapped: "), "{ending}");

        // Without a future to say so, the reader fails.
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        let error = reader
            .read("read-bare", (10_000, 1000, 2, 1000, ALL))
            .await
            .unwrap_err();
        let error = error.root_cause().to_string();
        assert!(error.starts_with("a stream stopped: writer trapped: "), "{error}");
        Ok(())
    })
}

#[test]
fn a_callee_reads_a_stream_after_its_call_returned() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert_eq!(
            reader.call::<_, (u32,)>("send", (20_000u32, false)).await?.0,
            20_000
        );
        a_while().await;
        assert_eq!(ask(&writer, "taken").await?, 20_000);
        Ok(())
    })
}

#[test]
fn a_stream_can_be_passed_on() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let middle = callee(&scheduler, &engine, "middle", &middle(), Some(&writer)).await?;
        let mut reader = Reader::new(&scheduler, &engine, &middle).await?;
        assert_eq!(reader.read("read", (10_000, 1000, 0, 300, ALL)).await?, 10_000);
        assert_eq!(reader.ending().await?, Ok(()));
        assert_eq!(
            reader.read("read-bare", (10_000, 1000, 0, 300, ALL)).await?,
            10_000
        );
        assert_eq!(reader.read("read", (10_000, 1000, 1, 1000, ALL)).await?, 1000);
        assert_eq!(reader.ending().await?, Err("no more".into()));
        // The writer still stops with the reader.
        assert_eq!(reader.read("read-bare", (10_000, 1000, 0, 100, 100)).await?, 100);
        a_while().await;
        assert_eq!(ask(&writer, "written").await?, 21_100);
        assert_eq!(reader.read("read", (10_000, 1000, 2, 1000, ALL)).await?, 1000);
        let ending = reader.ending().await?.unwrap_err();
        assert!(ending.starts_with("writer trapped: "), "{ending}");
        Ok(())
    })
}

#[test]
fn a_writer_stops_when_its_reader_is_gone() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert_eq!(reader.read("start", (10_000, 1000, 0, 500, 500)).await?, 500);
        drop(reader);
        a_while().await;
        assert_eq!(ask(&writer, "written").await?, 500);
        // Nothing is open any more, so its session is over, and it goes with
        // its last holder.
        assert_eq!(Arc::strong_count(&writer), 1);
        Ok(())
    })
}

#[test]
fn a_reader_hears_that_its_writer_was_stopped() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        // The middle one holds the writer, but the reader only the middle
        // one, which ends the writer as it goes.
        let middle = callee(&scheduler, &engine, "middle", &middle(), Some(&writer)).await?;
        drop(writer);
        let mut reader = Reader::new(&scheduler, &engine, &middle).await?;
        assert_eq!(reader.read("start", (10_000, 1000, 0, 500, 500)).await?, 500);
        middle.lock().await.trapped(wasmtime::format_err!("enough")).await;
        a_while().await;
        let error = reader.call::<_, (u32,)>("rest", ()).await.unwrap_err();
        assert_eq!(
            error.root_cause().to_string(),
            "a stream stopped: writer was stopped"
        );
        Ok(())
    })
}

#[test]
fn open_streams_are_capped() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        reader.call::<_, ()>("keep", (MAX_STREAMS as u32,)).await?;
        let error = reader.call::<_, ()>("keep", (1u32,)).await.unwrap_err();
        assert_eq!(
            error.root_cause().to_string(),
            format!("too many streams open at once (at most {MAX_STREAMS})")
        );
        // Another caller has its own.
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert_eq!(reader.read("read", (10, 10, 0, 10, ALL)).await?, 10);
        Ok(())
    })
}

#[test]
fn other_streams_are_refused() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        let error = reader.call::<_, ()>("words", ()).await.unwrap_err();
        assert_eq!(
            error.root_cause().to_string(),
            "kernel links pass no streams but stream<u8> yet"
        );
        // That is the caller's trouble, not the writer's.
        assert_eq!(ask(&writer, "written").await?, 0);
        Ok(())
    })
}

#[test]
fn a_stream_of_something_else_fails_to_link() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let caller = reader().replace("(result (stream u32))", "(result (stream s32))");
        let error = instance(&scheduler, &engine, &caller, Some(&writer)).await;
        let error = error.err().expect("it does not link").to_string();
        assert_eq!(
            error,
            "words in test:link/bytes has a different type in the provider"
        );
        Ok(())
    })
}

#[test]
fn a_function_that_can_fail_says_that_there_are_too_many_streams() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert!(reader.call::<_, (bool,)>("try", ()).await?.0);
        // (That one is still open.)
        reader.call::<_, ()>("keep", (MAX_STREAMS as u32 - 1,)).await?;
        assert!(!reader.call::<_, (bool,)>("try", ()).await?.0);
        Ok(())
    })
}

#[test]
fn a_caller_that_traps_does_not_fail_who_reads_its_stream() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        reader
            .call::<_, (u32,)>("send", (20_000u32, true))
            .await
            .unwrap_err();
        drop(reader);
        a_while().await;
        // It hears that this was not the end.
        assert_eq!(ask(&writer, "taken").await?, 1_020_000);
        assert_eq!(writer.lock().await.generation(), 0);
        Ok(())
    })
}

#[test]
fn a_function_takes_no_stream_that_cannot_say_how_it_ended() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let bare = r#"
(component
  (type $s (stream u8))
  (core func $drop (canon stream.drop-readable $s))
  (core module $m
    (import "" "drop" (func $drop (param i32)))
    (func (export "take") (param i32 i32) (call $drop (local.get 1))))
  (core instance $i (instantiate $m (with "" (instance (export "drop" (func $drop))))))
  (func $take async (param "s" (option $s)) (canon lift (core func $i "take")))
  (instance (export "test:link/bytes") (export "take" (func $take))))
"#;
        let provider = callee(&scheduler, &engine, "bare", bare, None).await?;
        let caller = r#"
(component (import "test:link/bytes" (instance
  (export "take" (func async (param "s" (option (stream u8))))))))
"#;
        let error = instance(&scheduler, &engine, caller, Some(&provider)).await;
        let error = error.err().expect("it does not link").to_string();
        assert!(
            error.starts_with("take in test:link/bytes takes a stream that cannot say how it ended"),
            "{error}"
        );
        Ok(())
    })
}

#[test]
fn a_long_message_is_cut() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        reader.call::<_, ()>("long", ()).await?;
        assert_eq!(reader.ending().await?, Err("A".repeat(16 << 10)));
        Ok(())
    })
}

#[test]
fn a_waiter_that_is_busy_gets_a_callee_with_a_stream_open() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let mut reader = Reader::new(&scheduler, &engine, &writer).await?;
        assert_eq!(reader.read("start", (10_000, 1000, 0, 500, 500)).await?, 500);
        a_while().await;
        let mut lock = std::pin::pin!(writer.lock_owned());
        let first = std::future::poll_fn(|cx| std::task::Poll::Ready(lock.as_mut().poll(cx).is_ready()));
        assert!(!first.await);
        // It does something else for a while, and does not ask again.
        a_while().await;
        drop(lock.await);
        assert_eq!(reader.call::<_, (u32,)>("rest", ()).await?.0, 9500);
        Ok(())
    })
}

#[test]
fn a_callee_that_starts_and_ends_with_a_stream_open() -> Result<()> {
    run(async |scheduler| {
        let engine = engine();
        let writer = callee(&scheduler, &engine, "writer", WRITER, None).await?;
        let (store, instance, component) = instance(&scheduler, &engine, &reader(), Some(&writer)).await?;
        let mut reader = Reader { store, instance };
        assert_eq!(reader.read("start", (10_000, 1000, 0, 500, 500)).await?, 500);
        let Reader { store, instance } = reader;
        let cleanups = store.data().cleanups.clone();
        let links = Some((|data| &mut data.links) as squire_link::GetLinks<Data>);
        let reader = Callee::new("reader", store, instance, &component, None, links);
        a_while().await;
        // Its event loop runs.
        assert!(reader.try_lock().is_err());
        // Whoever starts another in its place can wait until it is gone.
        drop(reader);
        assert_eq!(cleanups.pending(), 1);
        a_while().await;
        assert_eq!(cleanups.pending(), 0);
        Ok(())
    })
}
