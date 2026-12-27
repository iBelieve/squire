//! Kernel links between two small components written in the component
//! model's text format: a provider exporting `test:link/api` and a caller
//! importing it.

use squire_link::{Callee, Cleanups, Links, MAX_CALLS, MAX_HANDLES, Next, ProviderId, Restarted, Supervisor};
use squire_sched::{Clock, Handle, Scheduler};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wasmtime::component::{Component, Instance, Linker};
use wasmtime::{Engine, Result, Store};

const API: &str = "test:link/api";

/// The provider: `add`, `echo`, a `counter` resource whose representation
/// is its value, `take` (which consumes a counter), `boom`, which traps, and
/// functions that return `result`s: `try-add`, and `try-boom` and
/// `maybe-boom`, which trap.
const PROVIDER: &str = r#"
(component
  (type $counter (resource (rep i32)))
  (type $other (resource (rep i32)))
  (core func $new (canon resource.new $counter))
  (core func $rep (canon resource.rep $counter))
  (core func $drop (canon resource.drop $counter))
  (core module $m
    (import "" "new" (func $new (param i32) (result i32)))
    (import "" "rep" (func $rep (param i32) (result i32)))
    (import "" "drop" (func $drop (param i32)))
    (memory (export "mem") 1)
    (global $bump (mut i32) (i32.const 1024))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $bump))
      (global.set $bump (i32.add (local.get $p) (i32.add (local.get 3) (i32.const 8))))
      (local.get $p))
    (func (export "add") (param i32 i32) (result i32)
      (i32.add (local.get 0) (local.get 1)))
    (func (export "echo") (param i32 i32) (result i32)
      (i32.store (i32.const 0) (local.get 0))
      (i32.store (i32.const 4) (local.get 1))
      (i32.const 0))
    (func (export "new") (param i32) (result i32)
      (call $new (local.get 0)))
    (func (export "get") (param i32) (result i32)
      (local.get 0))
    (func (export "take") (param i32) (result i32)
      (local $r i32)
      (local.set $r (call $rep (local.get 0)))
      (call $drop (local.get 0))
      (local.get $r))
    (func (export "boom") unreachable)
    (func (export "pick") (result i32) (i32.const 1))
    (func (export "try-add") (param i32 i32) (result i32)
      (i32.store8 (i32.const 16) (i32.const 0))
      (i32.store (i32.const 20) (i32.add (local.get 0) (local.get 1)))
      (i32.const 16))
    (func (export "try-boom") (result i32) unreachable)
    (func (export "maybe-boom") (result i32) unreachable)
    (func (export "try-take2") (param i32 i32) (result i32)
      (call $drop (local.get 0))
      (call $drop (local.get 1))
      (i32.store8 (i32.const 16) (i32.const 0))
      (i32.store (i32.const 20) (i32.const 2))
      (i32.const 16))
  )
  (core instance $i (instantiate $m
    (with "" (instance
      (export "new" (func $new))
      (export "rep" (func $rep))
      (export "drop" (func $drop))))))
  (alias core export $i "mem" (core memory $mem))
  (alias core export $i "realloc" (core func $realloc))
  (func $add (param "a" u32) (param "b" u32) (result u32) (canon lift (core func $i "add")))
  (func $echo (param "s" string) (result string)
    (canon lift (core func $i "echo") (memory $mem) (realloc $realloc)))
  (func $echo-words (param "x" (list u32)) (result (list u32))
    (canon lift (core func $i "echo") (memory $mem) (realloc $realloc)))
  (func $ctor (param "start" u32) (result (own $counter)) (canon lift (core func $i "new")))
  (func $get (param "self" (borrow $counter)) (result u32) (canon lift (core func $i "get")))
  (func $take (param "c" (own $counter)) (result u32) (canon lift (core func $i "take")))
  (func $boom (canon lift (core func $i "boom")))
  (func $try-add (param "a" u32) (param "b" u32) (result (result u32 (error string)))
    (canon lift (core func $i "try-add") (memory $mem) (realloc $realloc)))
  (func $try-boom (result (result u32 (error string)))
    (canon lift (core func $i "try-boom") (memory $mem) (realloc $realloc)))
  (func $maybe-boom (result (result)) (canon lift (core func $i "maybe-boom")))
  (func $try-take2 (param "a" (own $counter)) (param "b" (own $counter)) (result (result u32 (error string)))
    (canon lift (core func $i "try-take2") (memory $mem) (realloc $realloc)))
  (type $color (enum "red" "green"))
  (func $pick (result $color) (canon lift (core func $i "pick")))
  (func $peek (param "c" (borrow $counter)) (result u32) (canon lift (core func $i "get")))
  ;; Exported functions must name the resource type they use, so they are
  ;; re-exported by a small component, as wit-component does it.
  (component $api
    (import "counter" (type $c (sub resource)))
    (import "other" (type $o (sub resource)))
    (export "other" (type $o))
    (import "add" (func $add (param "a" u32) (param "b" u32) (result u32)))
    (import "echo" (func $echo (param "s" string) (result string)))
    (import "echo-words" (func $echo-words (param "x" (list u32)) (result (list u32))))
    (import "[constructor]counter" (func $ctor (param "start" u32) (result (own $c))))
    (import "[method]counter.get" (func $get (param "self" (borrow $c)) (result u32)))
    (import "take" (func $take (param "c" (own $c)) (result u32)))
    (import "boom" (func $boom))
    (import "try-add" (func $try-add (param "a" u32) (param "b" u32) (result (result u32 (error string)))))
    (import "try-boom" (func $try-boom (result (result u32 (error string)))))
    (import "maybe-boom" (func $maybe-boom (result (result))))
    (import "try-take2" (func $try-take2 (param "a" (own $c)) (param "b" (own $c))
      (result (result u32 (error string)))))
    (type $color (enum "red" "green"))
    (import "color" (type $k (eq $color)))
    (import "pick" (func $pick (result $k)))
    (export $e "counter" (type $c))
    (export $ke "color" (type $k))
    (export "pick" (func $pick) (func (result $ke)))
    (export "add" (func $add))
    (export "echo" (func $echo))
    (export "echo-words" (func $echo-words))
    (export "[constructor]counter" (func $ctor) (func (param "start" u32) (result (own $e))))
    (export "[method]counter.get" (func $get) (func (param "self" (borrow $e)) (result u32)))
    (export "take" (func $take) (func (param "c" (own $e)) (result u32)))
    (export "boom" (func $boom))
    (export "try-add" (func $try-add))
    (export "try-boom" (func $try-boom))
    (export "maybe-boom" (func $maybe-boom))
    (export "try-take2" (func $try-take2)
      (func (param "a" (own $e)) (param "b" (own $e)) (result (result u32 (error string))))))
  (instance $api (instantiate $api
    (with "counter" (type $counter))
    (with "other" (type $other))
    (with "add" (func $add))
    (with "echo" (func $echo))
    (with "echo-words" (func $echo-words))
    (with "[constructor]counter" (func $ctor))
    (with "[method]counter.get" (func $get))
    (with "take" (func $take))
    (with "boom" (func $boom))
    (with "try-add" (func $try-add))
    (with "try-boom" (func $try-boom))
    (with "maybe-boom" (func $maybe-boom))
    (with "try-take2" (func $try-take2))
    (with "color" (type $color))
    (with "pick" (func $pick))))
  ;; A second interface that uses the first one's counter.
  (component $more
    (import "counter" (type $c (sub resource)))
    (import "peek" (func $peek (param "c" (borrow $c)) (result u32)))
    (export $e "counter" (type $c))
    (export "peek" (func $peek) (func (param "c" (borrow $e)) (result u32))))
  (instance $more (instantiate $more (with "counter" (type $counter)) (with "peek" (func $peek))))
  (export "test:link/more" (instance $more))
  (export "test:link/api" (instance $api))
)
"#;

/// The caller: imports the provider's API (`imports` lists which parts) and
/// exports tests that use it.
fn caller(imports: &str, module: &str, exports: &str) -> String {
    format!(
        r#"
(component
  (import "test:link/api" (instance $api
    (export "counter" (type $counter (sub resource)))
    {imports}
  ))
  (alias export $api "counter" (type $counter))
  {module}
  {exports}
)
"#
    )
}

const CALLER_IMPORTS: &str = r#"
    (export "add" (func (param "a" u32) (param "b" u32) (result u32)))
    (export "echo" (func (param "s" string) (result string)))
    (export "echo-words" (func (param "x" (list u32)) (result (list u32))))
    (export "[constructor]counter" (func (param "start" u32) (result (own $counter))))
    (export "[method]counter.get" (func (param "self" (borrow $counter)) (result u32)))
    (export "take" (func (param "c" (own $counter)) (result u32)))
    (export "boom" (func))
    (export "try-add" (func (param "a" u32) (param "b" u32) (result (result u32 (error string)))))
    (export "try-boom" (func (result (result u32 (error string)))))
    (export "maybe-boom" (func (result (result))))
    (export "try-take2" (func (param "a" (own $counter)) (param "b" (own $counter))
      (result (result u32 (error string)))))
    (type $color (enum "red" "green"))
    (export "color" (type $k (eq $color)))
    (export "pick" (func (result $k)))
"#;

const CALLER_MODULE: &str = r#"
  (core module $libc
    (memory (export "mem") 1)
    (global $bump (mut i32) (i32.const 1024))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $bump))
      (global.set $bump (i32.add (local.get $p) (i32.add (local.get 3) (i32.const 8))))
      (local.get $p)))
  (core instance $libc (instantiate $libc))
  (alias export $api "add" (func $add))
  (alias export $api "echo" (func $echo))
  (alias export $api "echo-words" (func $echo-words))
  (alias export $api "[constructor]counter" (func $ctor))
  (alias export $api "[method]counter.get" (func $get))
  (alias export $api "take" (func $take))
  (alias export $api "boom" (func $boom))
  (alias export $api "pick" (func $pick))
  (alias export $api "try-add" (func $try-add))
  (alias export $api "try-boom" (func $try-boom))
  (alias export $api "maybe-boom" (func $maybe-boom))
  (alias export $api "try-take2" (func $try-take2))
  (import "test:link/more" (instance $more
    (export "counter" (type (eq $counter)))
    (export "peek" (func (param "c" (borrow $counter)) (result u32)))))
  (alias export $more "peek" (func $peek))
  (core func $add (canon lower (func $add)))
  (core func $echo (canon lower (func $echo) (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $echo-words (canon lower (func $echo-words)
    (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $ctor (canon lower (func $ctor)))
  (core func $get (canon lower (func $get)))
  (core func $take (canon lower (func $take)))
  (core func $boom (canon lower (func $boom)))
  (core func $pick (canon lower (func $pick)))
  (core func $peek (canon lower (func $peek)))
  (core func $try-add (canon lower (func $try-add) (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $try-boom (canon lower (func $try-boom) (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $maybe-boom (canon lower (func $maybe-boom)))
  (core func $try-take2 (canon lower (func $try-take2) (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $drop (canon resource.drop $counter))
  (core module $m
    (import "libc" "mem" (memory 1))
    (import "api" "add" (func $add (param i32 i32) (result i32)))
    (import "api" "echo" (func $echo (param i32 i32 i32)))
    (import "api" "echo-words" (func $echo-words (param i32 i32 i32)))
    (import "api" "ctor" (func $ctor (param i32) (result i32)))
    (import "api" "get" (func $get (param i32) (result i32)))
    (import "api" "take" (func $take (param i32) (result i32)))
    (import "api" "boom" (func $boom))
    (import "api" "drop" (func $drop (param i32)))
    (import "api" "pick" (func $pick (result i32)))
    (import "api" "peek" (func $peek (param i32) (result i32)))
    (import "api" "try-add" (func $try-add (param i32 i32 i32)))
    (import "api" "try-boom" (func $try-boom (param i32)))
    (import "api" "maybe-boom" (func $maybe-boom (result i32)))
    (import "api" "try-take2" (func $try-take2 (param i32 i32 i32)))
    (global $kept (mut i32) (i32.const 0))
    (data (i32.const 100) "hello, link")
    (func (export "add") (result i32) (call $add (i32.const 2) (i32.const 40)))
    ;; Echo "hello, link" and return the length of what came back, if its
    ;; bytes match, else -1.
    (func (export "echo") (result i32)
      (local $p i32) (local $n i32) (local $i i32)
      (call $echo (i32.const 100) (i32.const 11) (i32.const 200))
      (local.set $p (i32.load (i32.const 200)))
      (local.set $n (i32.load (i32.const 204)))
      (block $bad
        (br_if $bad (i32.ne (local.get $n) (i32.const 11)))
        (loop $next
          (br_if $bad (i32.ne
            (i32.load8_u (i32.add (local.get $p) (local.get $i)))
            (i32.load8_u (i32.add (i32.const 100) (local.get $i)))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $n))))
        (return (local.get $n)))
      (i32.const -1))
    ;; Echo the first 3000 multiples of 65537 and return how many came back,
    ;; if they are the same, else -1.
    (func (export "echo-words") (result i32)
      (local $p i32) (local $n i32) (local $i i32)
      (loop $next
        (i32.store
          (i32.add (i32.const 20000) (i32.shl (local.get $i) (i32.const 2)))
          (i32.mul (local.get $i) (i32.const 65537)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $next (i32.lt_u (local.get $i) (i32.const 3000))))
      (call $echo-words (i32.const 20000) (i32.const 3000) (i32.const 200))
      (local.set $p (i32.load (i32.const 200)))
      (local.set $n (i32.load (i32.const 204)))
      (local.set $i (i32.const 0))
      (block $bad
        (br_if $bad (i32.ne (local.get $n) (i32.const 3000)))
        (loop $next
          (br_if $bad (i32.ne
            (i32.load (i32.add (local.get $p) (i32.shl (local.get $i) (i32.const 2))))
            (i32.mul (local.get $i) (i32.const 65537))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $n))))
        (return (local.get $n)))
      (i32.const -1))
    ;; Make counters 40 and 2, read both through borrows, give the first
    ;; back to the provider (`take`) and drop the second.
    (func (export "counters") (result i32)
      (local $a i32) (local $b i32) (local $sum i32)
      (local.set $a (call $ctor (i32.const 40)))
      (local.set $b (call $ctor (i32.const 2)))
      (local.set $sum (i32.add (call $get (local.get $a)) (call $get (local.get $b))))
      (local.set $sum (i32.add (local.get $sum) (call $take (local.get $a))))
      (call $drop (local.get $b))
      (local.get $sum))
    ;; Make `n` counters and keep them all.
    (func (export "hoard") (param $n i32)
      (loop $next
        (drop (call $ctor (i32.const 0)))
        (local.set $n (i32.sub (local.get $n) (i32.const 1)))
        (br_if $next (local.get $n))))
    ;; Use a handle that was never handed out.
    (func (export "forge") (result i32) (call $get (i32.const 7)))
    (func (export "boom") (call $boom))
    (func (export "pick") (result i32) (call $pick))
    ;; Make a counter through one interface and read it through the other.
    (func (export "peek") (result i32)
      (local $c i32) (local $v i32)
      (local.set $c (call $ctor (i32.const 7)))
      (local.set $v (call $peek (local.get $c)))
      (call $drop (local.get $c))
      (local.get $v))
    ;; The sum, or -1 for an error result.
    (func (export "try-add") (result i32)
      (call $try-add (i32.const 2) (i32.const 40) (i32.const 300))
      (if (result i32) (i32.load8_u (i32.const 300))
        (then (i32.const -1))
        (else (i32.load (i32.const 304)))))
    ;; 1 for an error result (its message is then `last-error`), 0 if not.
    (func (export "try-boom") (result i32)
      (call $try-boom (i32.const 300))
      (i32.load8_u (i32.const 300)))
    (func (export "last-error") (result i32) (i32.const 304))
    (func (export "maybe-boom") (result i32) (call $maybe-boom))
    ;; Make a counter, and keep it for `get-kept` and `drop-kept`.
    (func (export "keep") (global.set $kept (call $ctor (i32.const 5))))
    (func (export "get-kept") (result i32) (call $get (global.get $kept)))
    (func (export "drop-kept") (call $drop (global.get $kept)))
    ;; Give the kept counter and a new one to `try-take2`: 1 for an error
    ;; result (its message is then `last-error`), 0 if not.
    (func (export "take-both") (result i32)
      (call $try-take2 (global.get $kept) (call $ctor (i32.const 9)) (i32.const 300))
      (i32.load8_u (i32.const 300))))
  (core instance $i (instantiate $m
    (with "libc" (instance $libc))
    (with "api" (instance
      (export "add" (func $add))
      (export "echo" (func $echo))
      (export "echo-words" (func $echo-words))
      (export "ctor" (func $ctor))
      (export "get" (func $get))
      (export "take" (func $take))
      (export "boom" (func $boom))
      (export "drop" (func $drop))
      (export "pick" (func $pick))
      (export "peek" (func $peek))
      (export "try-add" (func $try-add))
      (export "try-boom" (func $try-boom))
      (export "maybe-boom" (func $maybe-boom))
      (export "try-take2" (func $try-take2))))))
"#;

const CALLER_EXPORTS: &str = r#"
  (func (export "add") (result u32) (canon lift (core func $i "add")))
  (func (export "echo") (result s32) (canon lift (core func $i "echo")))
  (func (export "echo-words") (result s32) (canon lift (core func $i "echo-words")))
  (func (export "counters") (result u32) (canon lift (core func $i "counters")))
  (func (export "hoard") (param "n" u32) (canon lift (core func $i "hoard")))
  (func (export "forge") (result u32) (canon lift (core func $i "forge")))
  (func (export "boom") (canon lift (core func $i "boom")))
  (func (export "pick") (result u32) (canon lift (core func $i "pick")))
  (func (export "peek") (result u32) (canon lift (core func $i "peek")))
  (func (export "try-add") (result s32) (canon lift (core func $i "try-add")))
  (func (export "try-boom") (result u32) (canon lift (core func $i "try-boom")))
  (func (export "last-error") (result string)
    (canon lift (core func $i "last-error") (memory (core memory $libc "mem"))))
  (func (export "maybe-boom") (result u32) (canon lift (core func $i "maybe-boom")))
  (func (export "keep") (canon lift (core func $i "keep")))
  (func (export "get-kept") (result u32) (canon lift (core func $i "get-kept")))
  (func (export "drop-kept") (canon lift (core func $i "drop-kept")))
  (func (export "take-both") (result u32) (canon lift (core func $i "take-both")))
"#;

struct Caller {
    links: Links<()>,
}

/// The host's clock, for the scheduler the tests run on.
struct HostClock(std::sync::OnceLock<Instant>);

impl Clock for HostClock {
    fn now_ns(&self) -> u64 {
        self.0.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }

    fn idle(&self, _until: Option<u64>) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

static CLOCK: HostClock = HostClock(std::sync::OnceLock::new());

/// Run `test` as a task on a scheduler of its own, with other tasks that it
/// spawns, until all are done.
fn run<F: Future<Output = Result<()>> + Send + 'static>(test: impl FnOnce(Handle) -> F) -> Result<()> {
    let mut scheduler = Scheduler::new(&CLOCK);
    let result = Arc::new(Mutex::new(None));
    let test = test(scheduler.handle());
    let out = result.clone();
    scheduler.handle().spawn(async move {
        *out.lock().unwrap() = Some(test.await);
    });
    scheduler.run();
    result.lock().unwrap().take().expect("the test did not finish")
}

fn engine() -> Engine {
    Engine::new(&squire_engine::Tier::Optimized.config(None).unwrap()).unwrap()
}

/// A store that lets guests run (the engine counts epochs).
fn store<T>(engine: &Engine, data: T) -> Store<T> {
    let mut store = Store::new(engine, data);
    store.set_epoch_deadline(u64::MAX);
    store
}

/// Instantiate the provider, which stays stopped if it traps.
async fn provider(engine: &Engine) -> Result<Arc<Callee<()>>> {
    let component = Component::new(engine, PROVIDER)?;
    let (store, instance) = instantiate(engine, &component).await?;
    Ok(Callee::new("provider", store, instance, &component, None, None))
}

/// A store with an instance of `component` in it.
async fn instantiate(engine: &Engine, component: &Component) -> Result<(Store<()>, Instance)> {
    let mut store = store(engine, ());
    let instance = Linker::new(engine)
        .instantiate_async(&mut store, component)
        .await?;
    Ok((store, instance))
}

/// Restarts a provider when it traps, compiled again (as the kernel does
/// once it has optimized code for it), and counts the restarts.
struct Restarter {
    engine: Engine,
    source: &'static str,
    restarts: Arc<AtomicUsize>,
}

impl Supervisor<()> for Restarter {
    fn trapped(&mut self, _: &wasmtime::Error) -> Next {
        Next::Now
    }

    fn restart(&mut self) -> Restarted<'_, ()> {
        Box::pin(async move {
            self.restarts.fetch_add(1, Ordering::Relaxed);
            let component = Component::new(&self.engine, self.source).map_err(|_| Next::Never)?;
            let started = instantiate(&self.engine, &component).await;
            let (store, instance) = started.map_err(|_| Next::Never)?;
            Ok((store, instance, component))
        })
    }

    fn ran(&mut self, _: std::result::Result<(), String>) {}
}

/// Instantiate a provider that restarts when it traps, and `caller` linked
/// to it, with a count of the restarts.
async fn restarting(
    scheduler: &Handle,
    caller: &str,
) -> Result<(Store<Caller>, Instance, ProviderId, Arc<AtomicUsize>)> {
    let engine = engine();
    let component = Component::new(&engine, PROVIDER)?;
    let (store, instance) = instantiate(&engine, &component).await?;
    let restarts = Arc::new(AtomicUsize::new(0));
    let supervisor = Restarter {
        engine: engine.clone(),
        source: PROVIDER,
        restarts: restarts.clone(),
    };
    let callee = Callee::new(
        "provider",
        store,
        instance,
        &component,
        Some(Box::new(supervisor)),
        None,
    );
    let (store, instance, id) = link_to(scheduler, &engine, callee, caller).await?;
    Ok((store, instance, id, restarts))
}

/// Instantiate the provider and `caller` linked to it.
async fn link(scheduler: &Handle, caller: &str) -> Result<(Store<Caller>, Instance, ProviderId)> {
    let engine = engine();
    link_to(scheduler, &engine, provider(&engine).await?, caller).await
}

/// Instantiate `caller` linked to `callee`.
async fn link_to(
    scheduler: &Handle,
    engine: &Engine,
    callee: Arc<Callee<()>>,
    caller: &str,
) -> Result<(Store<Caller>, Instance, ProviderId)> {
    link_counting(scheduler, engine, callee, caller, &Cleanups::default()).await
}

/// Like [`link_to`], counting the caller's cleanup in `cleanups`.
async fn link_counting(
    scheduler: &Handle,
    engine: &Engine,
    callee: Arc<Callee<()>>,
    caller: &str,
    cleanups: &Cleanups,
) -> Result<(Store<Caller>, Instance, ProviderId)> {
    let engine = engine.clone();
    let mut links = Links::new(scheduler.clone(), cleanups.clone());
    let id = links.add(callee);

    let caller = Component::new(&engine, caller)?;
    let mut linker = Linker::new(&engine);
    let imports: Vec<String> = caller
        .component_type()
        .imports(&engine)
        .map(|(name, _)| name.to_string())
        .collect();
    for interface in imports {
        links.link(&mut linker, &caller, &interface, id, |caller: &mut Caller| {
            &mut caller.links
        })?;
    }
    let mut store = store(&engine, Caller { links });
    let instance = linker.instantiate_async(&mut store, &caller).await?;
    Ok((store, instance, id))
}

fn full_caller() -> String {
    caller(CALLER_IMPORTS, CALLER_MODULE, CALLER_EXPORTS)
}

async fn call<P, R>(store: &mut Store<Caller>, instance: &Instance, name: &str, params: P) -> Result<R>
where
    P: wasmtime::component::ComponentNamedList + wasmtime::component::Lower + Send + Sync,
    R: wasmtime::component::ComponentNamedList + wasmtime::component::Lift + Send + Sync + 'static,
{
    instance
        .get_typed_func::<P, R>(&mut *store, name)?
        .call_async(&mut *store, params)
        .await
}

#[test]
fn calls_reach_the_provider() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _) = link(&scheduler, &full_caller()).await?;
        assert_eq!(call::<(), (u32,)>(&mut store, &instance, "add", ()).await?, (42,));
        Ok(())
    })
}

#[test]
fn lists_are_copied_both_ways() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _) = link(&scheduler, &full_caller()).await?;
        assert_eq!(
            call::<(), (i32,)>(&mut store, &instance, "echo-words", ()).await?,
            (3000,)
        );
        Ok(())
    })
}

#[test]
fn strings_are_copied_both_ways() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _) = link(&scheduler, &full_caller()).await?;
        assert_eq!(
            call::<(), (i32,)>(&mut store, &instance, "echo", ()).await?,
            (11,)
        );
        Ok(())
    })
}

#[test]
fn resources_stay_in_the_provider() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, id) = link(&scheduler, &full_caller()).await?;
        // 40 + 2 through borrows, then 40 back from `take`.
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "counters", ()).await?,
            (82,)
        );
        // `take` moved one counter to the provider and the caller dropped
        // the other, so the links hold none.
        assert_eq!(store.data().links.handles(id), 0);
        Ok(())
    })
}

#[test]
fn held_resources_are_counted_and_capped() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, id) = link(&scheduler, &full_caller()).await?;
        call::<(u32,), ()>(&mut store, &instance, "hoard", (3,)).await?;
        assert_eq!(store.data().links.handles(id), 3);
        let err = call::<(u32,), ()>(&mut store, &instance, "hoard", (MAX_HANDLES as u32,))
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("too many handles"), "{err:?}");
        Ok(())
    })
}

#[test]
fn forged_handles_trap() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _) = link(&scheduler, &full_caller()).await?;
        assert!(
            call::<(), (u32,)>(&mut store, &instance, "forge", ())
                .await
                .is_err()
        );
        Ok(())
    })
}

#[test]
fn a_provider_trap_fails_the_call() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _) = link(&scheduler, &full_caller()).await?;
        // `boom` returns nothing, so the caller has no error to get: it
        // traps too.
        let err = call::<(), ()>(&mut store, &instance, "boom", ())
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("provider trapped"), "{err:?}");
        assert!(format!("{err:?}").contains("unreachable"), "{err:?}");
        Ok(())
    })
}

#[test]
fn a_stopped_provider_fails_later_calls() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, id) = link(&scheduler, &full_caller()).await?;
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "try-boom", ()).await?,
            (1,)
        );
        assert_eq!(
            call::<(), (i32,)>(&mut store, &instance, "try-add", ()).await?,
            (-1,)
        );
        let callee = store.data().links.callee(id).clone();
        let mut live = callee.lock().await;
        assert!(live.running().is_none());
        assert!(
            live.stopped().starts_with("provider trapped: "),
            "{}",
            live.stopped()
        );
        assert_eq!(live.generation(), 1);
        drop(live);
        // `add` returns a plain number: the caller traps.
        let err = call::<(), (u32,)>(&mut store, &instance, "add", ())
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("provider trapped"), "{err:?}");
        Ok(())
    })
}

#[test]
fn functions_with_error_results_get_an_error_for_a_trap() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _, restarts) = restarting(&scheduler, &full_caller()).await?;
        assert_eq!(
            call::<(), (i32,)>(&mut store, &instance, "try-add", ()).await?,
            (42,)
        );
        // The caller survives, with the trap's message.
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "try-boom", ()).await?,
            (1,)
        );
        let (message,) = call::<(), (String,)>(&mut store, &instance, "last-error", ()).await?;
        assert!(message.starts_with("provider trapped: "), "{message}");
        assert!(message.contains("unreachable"), "{message}");
        // `result` with no error type gets an error with nothing in it.
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "maybe-boom", ()).await?,
            (1,)
        );
        assert_eq!(restarts.load(Ordering::Relaxed), 2);
        Ok(())
    })
}

#[test]
fn calls_to_an_empty_place_fail() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let component = Component::new(&engine, PROVIDER)?;
        let callee = Callee::empty("provider", &component, "there is no provider".into());
        assert_eq!(callee.stopped().as_deref(), Some("there is no provider"));
        // It links like the provider, resources and all.
        let (mut store, instance, id) = link_to(&scheduler, &engine, callee, &full_caller()).await?;
        let (failed,): (u32,) = call(&mut store, &instance, "try-boom", ()).await?;
        assert_eq!(failed, 1);
        let (message,): (String,) = call(&mut store, &instance, "last-error", ()).await?;
        assert_eq!(message, "there is no provider");
        let (failed,): (u32,) = call(&mut store, &instance, "maybe-boom", ()).await?;
        assert_eq!(failed, 1);
        assert_eq!(store.data().links.handles(id), 0);
        // A function that cannot fail traps the caller.
        let error = call::<_, (u32,)>(&mut store, &instance, "add", ())
            .await
            .unwrap_err();
        assert_eq!(error.root_cause().to_string(), "there is no provider");
        Ok(())
    })
}

/// An import that nothing provides is linked, and says so.
#[test]
fn calls_to_nothing_fail() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let caller = Component::new(&engine, full_caller())?;
        let mut linker = Linker::new(&engine);
        let mut links = Links::new(scheduler.clone(), Cleanups::default());
        for (interface, _) in caller.component_type().imports(&engine) {
            links.link_nothing(
                &mut linker,
                &caller,
                interface,
                "nothing provides it",
                |caller: &mut Caller| &mut caller.links,
            )?;
        }
        let mut store = store(&engine, Caller { links });
        let instance = linker.instantiate_async(&mut store, &caller).await?;
        let (failed,): (u32,) = call(&mut store, &instance, "try-boom", ()).await?;
        assert_eq!(failed, 1);
        let (message,): (String,) = call(&mut store, &instance, "last-error", ()).await?;
        assert_eq!(message, "nothing provides it");
        let (failed,): (u32,) = call(&mut store, &instance, "maybe-boom", ()).await?;
        assert_eq!(failed, 1);
        let error = call::<_, (u32,)>(&mut store, &instance, "add", ())
            .await
            .unwrap_err();
        assert_eq!(error.root_cause().to_string(), "nothing provides it");
        Ok(())
    })
}

/// Two imports share a resource type, and only one of them is provided.
#[test]
fn an_import_of_nothing_can_use_a_provided_resource() -> Result<()> {
    run(|scheduler| async move {
        const MORE: &str = "test:link/more";
        let engine = engine();
        let caller = Component::new(&engine, full_caller())?;
        for (provided, nothing) in [(API, MORE), (MORE, API)] {
            let mut linker = Linker::new(&engine);
            let mut links = Links::new(scheduler.clone(), Cleanups::default());
            let get: fn(&mut Caller) -> &mut Links<()> = |caller| &mut caller.links;
            let id = links.add(provider(&engine).await?);
            links.link(&mut linker, &caller, provided, id, get)?;
            links.link_nothing(&mut linker, &caller, nothing, "nothing provides it", get)?;
            let mut store = store(&engine, Caller { links });
            let instance = linker.instantiate_async(&mut store, &caller).await?;
            let counters = call::<(), (u32,)>(&mut store, &instance, "counters", ()).await;
            if provided == API {
                assert_eq!(counters?, (82,));
                assert_eq!(store.data().links.handles(id), 0);
            } else {
                assert_eq!(
                    counters.unwrap_err().root_cause().to_string(),
                    "nothing provides it"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn a_running_provider_is_not_stopped() -> Result<()> {
    run(|_| async move {
        let callee = provider(&engine()).await?;
        assert_eq!(callee.stopped(), None);
        let _busy = callee.lock().await;
        assert_eq!(callee.stopped(), None);
        Ok(())
    })
}

#[test]
fn an_empty_place_is_type_checked() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let component = Component::new(&engine, PROVIDER)?;
        let callee = Callee::empty("provider", &component, "there is no provider".into());
        let caller = caller(r#"(export "add" (func (param "a" u32) (result u32)))"#, "", "");
        let Err(error) = link_to(&scheduler, &engine, callee, &caller).await else {
            panic!("linked");
        };
        let error = error.to_string();
        assert!(
            error.contains("add in test:link/api has a different type"),
            "{error}"
        );
        Ok(())
    })
}

#[test]
fn a_restarted_provider_serves_later_calls() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, id, restarts) = restarting(&scheduler, &full_caller()).await?;
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "try-boom", ()).await?,
            (1,)
        );
        assert_eq!(restarts.load(Ordering::Relaxed), 1);
        let callee = store.data().links.callee(id).clone();
        assert_eq!(callee.lock().await.generation(), 1);
        assert_eq!(call::<(), (u32,)>(&mut store, &instance, "add", ()).await?, (42,));
        assert_eq!(
            call::<(), (i32,)>(&mut store, &instance, "try-add", ()).await?,
            (42,)
        );
        // Resources work in the fresh instance too.
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "counters", ()).await?,
            (82,)
        );
        assert_eq!(store.data().links.handles(id), 0);
        Ok(())
    })
}

#[test]
fn resources_are_gone_with_the_instance_that_trapped() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _, _) = restarting(&scheduler, &full_caller()).await?;
        call::<(), ()>(&mut store, &instance, "keep", ()).await?;
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "get-kept", ()).await?,
            (5,)
        );
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "try-boom", ()).await?,
            (1,)
        );
        // The kept counter was in the instance that trapped. `get` returns
        // a plain number, so using it traps the caller.
        let err = call::<(), (u32,)>(&mut store, &instance, "get-kept", ())
            .await
            .unwrap_err();
        assert!(
            format!("{err:?}").contains("the resource was in provider before it trapped"),
            "{err:?}"
        );
        Ok(())
    })
}

#[test]
fn a_call_with_a_resource_from_before_a_trap_fails_whole() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, id, _) = restarting(&scheduler, &full_caller()).await?;
        // Both counters go to the provider when it is running as before.
        call::<(), ()>(&mut store, &instance, "keep", ()).await?;
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "take-both", ()).await?,
            (0,)
        );
        assert_eq!(store.data().links.handles(id), 0);
        // After a trap, the kept counter is from before it: the call fails,
        // and the new counter, which the caller gave up, goes too.
        call::<(), ()>(&mut store, &instance, "keep", ()).await?;
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "try-boom", ()).await?,
            (1,)
        );
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "take-both", ()).await?,
            (1,)
        );
        let (message,) = call::<(), (String,)>(&mut store, &instance, "last-error", ()).await?;
        assert_eq!(message, "the resource was in provider before it trapped");
        assert_eq!(store.data().links.handles(id), 0);
        Ok(())
    })
}

#[test]
fn dropping_a_resource_from_an_instance_that_trapped_does_nothing() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, id, _) = restarting(&scheduler, &full_caller()).await?;
        call::<(), ()>(&mut store, &instance, "keep", ()).await?;
        assert_eq!(store.data().links.handles(id), 1);
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "try-boom", ()).await?,
            (1,)
        );
        call::<(), ()>(&mut store, &instance, "drop-kept", ()).await?;
        assert_eq!(store.data().links.handles(id), 0);
        assert_eq!(call::<(), (u32,)>(&mut store, &instance, "add", ()).await?, (42,));
        Ok(())
    })
}

#[test]
fn the_provider_can_be_called_directly() -> Result<()> {
    run(|scheduler| async move {
        let (store, _, id) = link(&scheduler, &full_caller()).await?;
        let callee = store.data().links.callee(id).clone();
        let mut live = callee.lock().await;
        assert_eq!(live.name(), "provider");
        let (provider_store, provider) = live.running().unwrap();
        let api = provider
            .get_export_index(&mut *provider_store, None, API)
            .unwrap();
        let add = provider
            .get_export_index(&mut *provider_store, Some(&api), "add")
            .unwrap();
        let add = provider.get_typed_func::<(u32, u32), (u32,)>(&mut *provider_store, &add)?;
        assert_eq!(add.call_async(&mut *provider_store, (1, 2)).await?, (3,));
        Ok(())
    })
}

/// Link `caller`, which should fail, and return the error.
fn link_error(caller: String) -> String {
    let err = run(|scheduler| async move {
        let err = link(&scheduler, &caller)
            .await
            .err()
            .expect("linking should fail");
        Err(err)
    })
    .unwrap_err();
    format!("{err:?}")
}

#[test]
fn imports_the_provider_lacks_fail_to_link() {
    let imports = r#"(export "missing" (func))"#;
    let module = r#"(alias export $api "missing" (func $missing)) (core func $missing (canon lower (func $missing)))
        (core module $m (import "" "f" (func)))
        (core instance $i (instantiate $m (with "" (instance (export "f" (func $missing))))))"#;
    let err = link_error(caller(imports, module, ""));
    assert!(err.contains("does not export missing"), "{err}");
}

#[test]
fn mismatched_types_fail_to_link() {
    // The caller thinks `add` takes one string.
    let imports = r#"(export "add" (func (param "s" string) (result u32)))"#;
    let module = r#"
      (core module $libc (memory (export "mem") 1)
        (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 1024)))
      (core instance $libc (instantiate $libc))
      (alias export $api "add" (func $add))
      (core func $add (canon lower (func $add) (memory (core memory $libc "mem"))))"#;
    let err = link_error(caller(imports, module, ""));
    assert!(err.contains("add in test:link/api has a different type"), "{err}");
}

#[test]
fn borrowing_what_the_provider_owns_fails_to_link() {
    // The caller would lend its counter to `take`, which the provider
    // consumes: the kernel would keep a handle to a resource that is gone.
    let imports = r#"(export "take" (func (param "c" (borrow $counter)) (result u32)))"#;
    let module = r#"(alias export $api "take" (func $take))
        (core func $take (canon lower (func $take)))"#;
    let err = link_error(caller(imports, module, ""));
    assert!(err.contains("different type"), "{err}");
}

#[test]
fn a_different_resource_fails_to_link() {
    // The caller would hand `take` an `other`, where the provider takes a
    // counter.
    let imports = r#"(export "other" (type $other (sub resource)))
        (export "take" (func (param "c" (own $other)) (result u32)))"#;
    let module = r#"(alias export $api "take" (func $take))
        (core func $take (canon lower (func $take)))"#;
    let err = link_error(caller(imports, module, ""));
    assert!(
        err.contains("take in test:link/api has a different type"),
        "{err}"
    );
}

#[test]
fn named_types_link() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _) = link(&scheduler, &full_caller()).await?;
        // "green", the second case.
        assert_eq!(call::<(), (u32,)>(&mut store, &instance, "pick", ()).await?, (1,));
        Ok(())
    })
}

#[test]
fn resources_shared_between_interfaces_link() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, id) = link(&scheduler, &full_caller()).await?;
        assert_eq!(call::<(), (u32,)>(&mut store, &instance, "peek", ()).await?, (7,));
        assert_eq!(store.data().links.handles(id), 0);
        Ok(())
    })
}

/// A caller can import an interface under a name of its own: the provider
/// exports it by the interface's.
#[test]
fn an_import_with_a_name_of_its_own_links() -> Result<()> {
    run(|scheduler| async move {
        let import = r#"(import "test:link/api" "#;
        let named = r#"(import "mine" (implements "test:link/api") "#;
        let caller = full_caller();
        assert!(caller.contains(import));
        let (mut store, instance, _) = link(&scheduler, &caller.replace(import, named)).await?;
        assert_eq!(call::<(), (u32,)>(&mut store, &instance, "add", ()).await?, (42,));
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "counters", ()).await?,
            (82,)
        );
        Ok(())
    })
}

#[test]
fn callers_share_a_callee() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let callee = provider(&engine).await?;
        let cleanups = Cleanups::default();
        let (mut a, a_instance, a_id) =
            link_counting(&scheduler, &engine, callee.clone(), &full_caller(), &cleanups).await?;
        let (mut b, b_instance, b_id) = link_to(&scheduler, &engine, callee.clone(), &full_caller()).await?;
        assert_eq!(Arc::strong_count(&callee), 3);
        call::<(u32,), ()>(&mut a, &a_instance, "hoard", (3,)).await?;
        assert_eq!(call::<(), (u32,)>(&mut b, &b_instance, "add", ()).await?, (42,));
        // Handles are each caller's own.
        assert_eq!(a.data().links.handles(a_id), 3);
        assert_eq!(b.data().links.handles(b_id), 0);
        // A caller that goes lets go of the callee, once a task has dropped
        // the resources it held.
        drop(a);
        assert_eq!(cleanups.pending(), 1);
        for _ in 0..100 {
            if cleanups.pending() == 0 {
                break;
            }
            squire_sched::yield_now().await;
        }
        assert_eq!(cleanups.pending(), 0);
        assert_eq!(Arc::strong_count(&callee), 2);
        assert_eq!(call::<(), (u32,)>(&mut b, &b_instance, "add", ()).await?, (42,));
        Ok(())
    })
}

#[test]
fn the_same_callee_gets_the_same_id() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let callee = provider(&engine).await?;
        let mut links = Links::<()>::new(scheduler, Cleanups::default());
        let a = links.add(callee.clone());
        assert_eq!(links.add(callee), a);
        assert_ne!(links.add(provider(&engine).await?), a);
        Ok(())
    })
}

#[test]
fn a_busy_callee_waits_its_turn() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let callee = provider(&engine).await?;
        let (mut store, instance, _) = link_to(&scheduler, &engine, callee.clone(), &full_caller()).await?;
        let busy = callee.try_lock()?;
        // Linking another caller does not wait for the busy callee.
        link_to(&scheduler, &engine, callee.clone(), &full_caller()).await?;
        let Err(err) = callee.try_lock() else {
            panic!("the store is in use");
        };
        assert!(format!("{err:?}").contains("busy"), "{err:?}");
        // A call through a link waits until the store is free again.
        let done = Arc::new(Mutex::new(None));
        let out = done.clone();
        scheduler.spawn(async move {
            let result = call::<(), (u32,)>(&mut store, &instance, "add", ()).await;
            *out.lock().unwrap() = Some(result.map(|(n,)| n).map_err(|e| format!("{e:?}")));
        });
        for _ in 0..3 {
            squire_sched::yield_now().await;
        }
        assert!(done.lock().unwrap().is_none(), "the call did not wait");
        drop(busy);
        while done.lock().unwrap().is_none() {
            squire_sched::yield_now().await;
        }
        assert_eq!(done.lock().unwrap().take(), Some(Ok(42)));
        Ok(())
    })
}

/// A provider of `interface`: a `counter`, and two async functions, `make`,
/// which makes one, and `take`, which consumes one and gives its value.
fn async_provider(interface: &str) -> String {
    format!(
        r#"
(component
  (type $counter (resource (rep i32)))
  (core func $new (canon resource.new $counter))
  (core func $rep (canon resource.rep $counter))
  (core func $drop (canon resource.drop $counter))
  (core module $m
    (import "" "new" (func $new (param i32) (result i32)))
    (import "" "rep" (func $rep (param i32) (result i32)))
    (import "" "drop" (func $drop (param i32)))
    (func (export "make") (param i32) (result i32) (call $new (local.get 0)))
    (func (export "take") (param i32) (result i32)
      (call $rep (local.get 0))
      (call $drop (local.get 0))))
  (core instance $i (instantiate $m
    (with "" (instance
      (export "new" (func $new))
      (export "rep" (func $rep))
      (export "drop" (func $drop))))))
  (func $make async (param "start" u32) (result (own $counter)) (canon lift (core func $i "make")))
  (func $take async (param "c" (own $counter)) (result u32) (canon lift (core func $i "take")))
  (component $api
    (import "counter" (type $c (sub resource)))
    (import "make" (func $make async (param "start" u32) (result (own $c))))
    (import "take" (func $take async (param "c" (own $c)) (result u32)))
    (export $e "counter" (type $c))
    (export "make" (func $make) (func async (param "start" u32) (result (own $e))))
    (export "take" (func $take) (func async (param "c" (own $e)) (result u32))))
  (instance $api (instantiate $api
    (with "counter" (type $counter))
    (with "make" (func $make))
    (with "take" (func $take))))
  (export "{interface}" (instance $api))
)
"#
    )
}

/// Calls `test:link/a`, which must take its time, and uses `test:link/b`
/// while that call is under way: it notes b's counter, then a's.
const ASYNC_CALLER: &str = r#"
(component
  (import "test:link/a" (instance $a
    (export "counter" (type $counter (sub resource)))
    (export "make" (func async (param "start" u32) (result (own $counter))))
    (export "take" (func async (param "c" (own $counter)) (result u32)))))
  (import "test:link/b" (instance $b
    (export "counter" (type $counter (sub resource)))
    (export "make" (func async (param "start" u32) (result (own $counter))))
    (export "take" (func async (param "c" (own $counter)) (result u32)))))
  (import "note" (func $note (param "n" u32)))
  (core module $libc (memory (export "mem") 1))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "mem" (core memory $mem))
  (alias export $a "make" (func $make-a))
  (alias export $a "take" (func $take-a))
  (alias export $b "make" (func $make-b))
  (alias export $b "take" (func $take-b))
  (core func $make-a (canon lower (func $make-a) async (memory $mem)))
  (core func $take-a (canon lower (func $take-a) async (memory $mem)))
  (core func $make-b (canon lower (func $make-b) async (memory $mem)))
  (core func $take-b (canon lower (func $take-b) async (memory $mem)))
  (core func $note (canon lower (func $note)))
  (core func $set-new (canon waitable-set.new))
  (core func $set-wait (canon waitable-set.wait (memory $mem)))
  (core func $join (canon waitable.join))
  (core func $subtask-drop (canon subtask.drop))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "make-a" (func $make-a (param i32 i32) (result i32)))
    (import "" "take-a" (func $take-a (param i32 i32) (result i32)))
    (import "" "make-b" (func $make-b (param i32 i32) (result i32)))
    (import "" "take-b" (func $take-b (param i32 i32) (result i32)))
    (import "" "note" (func $note (param i32)))
    (import "" "set-new" (func $set-new (result i32)))
    (import "" "set-wait" (func $set-wait (param i32 i32) (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "subtask-drop" (func $subtask-drop (param i32)))
    (global $set (mut i32) (i32.const 0))
    ;; Wait until the call with this status (state | subtask << 4) returned.
    (func $finish (param $status i32)
      (local $subtask i32)
      (if (i32.eq (i32.and (local.get $status) (i32.const 15)) (i32.const 2)) (then (return)))
      (local.set $subtask (i32.shr_u (local.get $status) (i32.const 4)))
      (call $join (local.get $subtask) (global.get $set))
      (loop $more
        (drop (call $set-wait (global.get $set) (i32.const 100)))
        (br_if $more (i32.ne (i32.load (i32.const 104)) (i32.const 2))))
      (call $subtask-drop (local.get $subtask)))
    (func (export "run")
      (local $a i32)
      (global.set $set (call $set-new))
      (local.set $a (call $make-a (i32.const 40) (i32.const 0)))
      (call $finish (call $make-b (i32.const 2) (i32.const 8)))
      (call $finish (call $take-b (i32.load (i32.const 8)) (i32.const 8)))
      (call $note (i32.load (i32.const 8)))
      (call $finish (local.get $a))
      (call $finish (call $take-a (i32.load (i32.const 0)) (i32.const 0)))
      (call $note (i32.load (i32.const 0)))))
  (core instance $i (instantiate $m
    (with "" (instance
      (export "mem" (memory $mem))
      (export "make-a" (func $make-a))
      (export "take-a" (func $take-a))
      (export "make-b" (func $make-b))
      (export "take-b" (func $take-b))
      (export "note" (func $note))
      (export "set-new" (func $set-new))
      (export "set-wait" (func $set-wait))
      (export "join" (func $join))
      (export "subtask-drop" (func $subtask-drop))))))
  (func (export "run") async (canon lift (core func $i "run")))
)
"#;

#[test]
fn calls_of_async_functions_overlap() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let mut links = Links::new(scheduler.clone(), Cleanups::default());
        let caller = Component::new(&engine, ASYNC_CALLER)?;
        let mut linker = Linker::<Caller>::new(&engine);
        let mut callees = Vec::new();
        for interface in ["test:link/a", "test:link/b"] {
            let component = Component::new(&engine, async_provider(interface))?;
            let (store, instance) = instantiate(&engine, &component).await?;
            let callee = Callee::new(interface, store, instance, &component, None, None);
            let id = links.add(callee.clone());
            links.link(&mut linker, &caller, interface, id, |caller: &mut Caller| {
                &mut caller.links
            })?;
            callees.push((id, callee));
        }
        let notes = Arc::new(Mutex::new(Vec::new()));
        let noted = notes.clone();
        linker.root().func_wrap("note", move |_, (n,): (u32,)| {
            noted.lock().unwrap().push(n);
            Ok(())
        })?;
        let mut store = store(&engine, Caller { links });
        let instance = linker.instantiate_async(&mut store, &caller).await?;

        // While a is busy, the calls to b are made and return.
        let slow = callees[0].1.clone();
        let busy = slow.try_lock()?;
        let done = Arc::new(Mutex::new(None));
        let out = done.clone();
        scheduler.spawn(async move {
            let result = call::<(), ()>(&mut store, &instance, "run", ()).await;
            let links = &store.data().links;
            let held: Vec<_> = callees.iter().map(|&(id, _)| links.handles(id)).collect();
            *out.lock().unwrap() = Some(result.map(|()| held).map_err(|e| format!("{e:?}")));
        });
        for _ in 0..1000 {
            squire_sched::yield_now().await;
        }
        assert_eq!(*notes.lock().unwrap(), [2]);
        assert!(done.lock().unwrap().is_none(), "the call to a did not wait");
        drop(busy);
        while done.lock().unwrap().is_none() {
            squire_sched::yield_now().await;
        }
        assert_eq!(done.lock().unwrap().take(), Some(Ok(vec![0, 0])));
        assert_eq!(*notes.lock().unwrap(), [2, 40]);
        Ok(())
    })
}

/// A provider that serves many calls at once: `hold`, which is async, waits
/// until `raise` gave it a number, and makes a new counter, its value that
/// of the one it was lent and the number together. `drops` says how many
/// counters dropped, and `boom` traps.
const SERVER: &str = r#"
(component
  (core module $state
    (global (export "raised") (mut i32) (i32.const 0))
    (global $drops (mut i32) (i32.const 0))
    (func (export "dtor") (param i32) (global.set $drops (i32.add (global.get $drops) (i32.const 1))))
    (func (export "drops") (result i32) (global.get $drops))
    (func (export "boom") unreachable))
  (core instance $state (instantiate $state))
  (type $counter (resource (rep i32) (dtor (core func $state "dtor"))))
  (core func $new (canon resource.new $counter))
  (core func $rep (canon resource.rep $counter))
  (core func $drop (canon resource.drop $counter))
  (core func $get (canon context.get i32 0))
  (core func $set (canon context.set i32 0))
  (core func $return (canon task.return (result (own $counter))))
  (core module $m
    (import "state" "raised" (global $raised (mut i32)))
    (import "" "new" (func $new (param i32) (result i32)))
    (import "" "rep" (func $rep (param i32) (result i32)))
    (import "" "drop" (func $drop (param i32)))
    (import "" "get" (func $get (result i32)))
    (import "" "set" (func $set (param i32)))
    (import "" "return" (func $return (param i32)))
    (func (export "make") (param i32) (result i32) (call $new (local.get 0)))
    (func (export "take") (param i32) (result i32)
      (call $rep (local.get 0))
      (call $drop (local.get 0)))
    (func (export "raise") (param i32) (global.set $raised (local.get 0)))
    ;; Look, or let others run first (1).
    (func $look (result i32)
      (if (i32.eqz (global.get $raised)) (then (return (i32.const 1))))
      (call $return (call $new (i32.add (call $get) (global.get $raised))))
      (i32.const 0))
    (func (export "hold") (param i32) (result i32) (call $set (local.get 0)) (call $look))
    (func (export "held") (param i32 i32 i32) (result i32) (call $look)))
  (core instance $i (instantiate $m
    (with "state" (instance $state))
    (with "" (instance
      (export "new" (func $new))
      (export "rep" (func $rep))
      (export "drop" (func $drop))
      (export "get" (func $get))
      (export "set" (func $set))
      (export "return" (func $return))))))
  (func $make (param "n" u32) (result (own $counter)) (canon lift (core func $i "make")))
  (func $take (param "c" (own $counter)) (result u32) (canon lift (core func $i "take")))
  (func $hold async (param "c" (borrow $counter)) (result (own $counter))
    (canon lift (core func $i "hold") async (callback (core func $i "held"))))
  (func $raise (param "n" u32) (canon lift (core func $i "raise")))
  (func $drops (result u32) (canon lift (core func $state "drops")))
  (func $boom (canon lift (core func $state "boom")))
  (component $api
    (import "counter" (type $c (sub resource)))
    (import "make" (func $make (param "n" u32) (result (own $c))))
    (import "take" (func $take (param "c" (own $c)) (result u32)))
    (import "hold" (func $hold async (param "c" (borrow $c)) (result (own $c))))
    (import "raise" (func $raise (param "n" u32)))
    (import "drops" (func $drops (result u32)))
    (import "boom" (func $boom))
    (export $e "counter" (type $c))
    (export "make" (func $make) (func (param "n" u32) (result (own $e))))
    (export "take" (func $take) (func (param "c" (own $e)) (result u32)))
    (export "hold" (func $hold) (func async (param "c" (borrow $e)) (result (own $e))))
    (export "raise" (func $raise))
    (export "drops" (func $drops))
    (export "boom" (func $boom)))
  (instance $api (instantiate $api
    (with "counter" (type $counter))
    (with "make" (func $make))
    (with "take" (func $take))
    (with "hold" (func $hold))
    (with "raise" (func $raise))
    (with "drops" (func $drops))
    (with "boom" (func $boom))))
  (export "test:link/server" (instance $api))
)
"#;

/// Its `hold` makes a counter, holds it, and takes what that gives; `both`
/// calls the server's `raise` itself while its call of `hold` is under way;
/// `flood` starts as many as it is told, and waits for none; `cancel`
/// cancels one, then drops the counter that it lent (0) or gives it away
/// (1), and calls `raise`. The others call
/// the server's.
const SERVER_CALLER: &str = r#"
(component
  (import "test:link/server" (instance $s
    (export "counter" (type $counter (sub resource)))
    (export "make" (func (param "n" u32) (result (own $counter))))
    (export "take" (func (param "c" (own $counter)) (result u32)))
    (export "hold" (func async (param "c" (borrow $counter)) (result (own $counter))))
    (export "raise" (func (param "n" u32)))
    (export "drops" (func (result u32)))
    (export "boom" (func))))
  (alias export $s "counter" (type $counter))
  (core func $make (canon lower (func $s "make")))
  (core func $take (canon lower (func $s "take")))
  (core func $hold (canon lower (func $s "hold")))
  (core func $raise (canon lower (func $s "raise")))
  (core func $drops (canon lower (func $s "drops")))
  (core func $boom (canon lower (func $s "boom")))
  (core func $drop (canon resource.drop $counter))
  (core module $libc (memory (export "mem") 1))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "mem" (core memory $mem))
  (core func $start (canon lower (func $s "hold") async (memory $mem)))
  (core func $set-new (canon waitable-set.new))
  (core func $set-wait (canon waitable-set.wait (memory $mem)))
  (core func $join (canon waitable.join))
  (core func $subtask-drop (canon subtask.drop))
  (core func $subtask-cancel (canon subtask.cancel))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "start" (func $start (param i32 i32) (result i32)))
    (import "" "set-new" (func $set-new (result i32)))
    (import "" "set-wait" (func $set-wait (param i32 i32) (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "subtask-drop" (func $subtask-drop (param i32)))
    (import "" "subtask-cancel" (func $subtask-cancel (param i32) (result i32)))
    (import "" "make" (func $make (param i32) (result i32)))
    (import "" "take" (func $take (param i32) (result i32)))
    (import "" "hold" (func $hold (param i32) (result i32)))
    (import "" "raise" (func $raise (param i32)))
    (import "" "drops" (func $drops (result i32)))
    (import "" "boom" (func $boom))
    (import "" "drop" (func $drop (param i32)))
    (func (export "hold") (param i32) (result i32)
      (local $c i32) (local $made i32)
      (local.set $c (call $make (local.get 0)))
      (local.set $made (call $hold (local.get $c)))
      (call $drop (local.get $c))
      (call $take (local.get $made)))
    (func (export "both") (param i32) (result i32)
      (local $c i32) (local $set i32) (local $call i32)
      (local.set $c (call $make (local.get 0)))
      ;; Its status: started (1), and the subtask above the lowest 4 bits.
      (local.set $call (i32.shr_u (call $start (local.get $c) (i32.const 0)) (i32.const 4)))
      (call $raise (i32.const 10))
      (local.set $set (call $set-new))
      (call $join (local.get $call) (local.get $set))
      (loop $more
        (drop (call $set-wait (local.get $set) (i32.const 100)))
        (br_if $more (i32.ne (i32.load (i32.const 104)) (i32.const 2))))
      (call $subtask-drop (local.get $call))
      (call $drop (local.get $c))
      (call $take (i32.load (i32.const 0))))
    (func (export "cancel") (param i32)
      (local $c i32) (local $call i32)
      (local.set $c (call $make (i32.const 1)))
      (local.set $call (i32.shr_u (call $start (local.get $c) (i32.const 0)) (i32.const 4)))
      ;; Once this returns, the server has started it.
      (drop (call $drops))
      (drop (call $subtask-cancel (local.get $call)))
      (call $subtask-drop (local.get $call))
      (if (local.get 0)
        (then (drop (call $take (local.get $c))))
        (else (call $drop (local.get $c))))
      (call $raise (i32.const 10)))
    (func (export "flood") (param i32)
      (local $c i32)
      (local.set $c (call $make (i32.const 0)))
      (loop $more
        (drop (call $start (local.get $c) (i32.const 0)))
        (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
        (br_if $more (local.get 0)))
      (call $raise (i32.const 0)))
    (export "raise" (func $raise))
    (export "drops" (func $drops))
    (export "boom" (func $boom)))
  (core instance $i (instantiate $m
    (with "" (instance
      (export "mem" (memory $mem))
      (export "start" (func $start))
      (export "set-new" (func $set-new))
      (export "set-wait" (func $set-wait))
      (export "join" (func $join))
      (export "subtask-drop" (func $subtask-drop))
      (export "subtask-cancel" (func $subtask-cancel))
      (export "make" (func $make))
      (export "take" (func $take))
      (export "hold" (func $hold))
      (export "raise" (func $raise))
      (export "drops" (func $drops))
      (export "boom" (func $boom))
      (export "drop" (func $drop))))))
  (func (export "hold") async (param "n" u32) (result u32) (canon lift (core func $i "hold")))
  (func (export "both") async (param "n" u32) (result u32) (canon lift (core func $i "both")))
  (func (export "cancel") async (param "n" u32) (canon lift (core func $i "cancel")))
  (func (export "flood") async (param "n" u32) (canon lift (core func $i "flood")))
  (func (export "raise") (param "n" u32) (canon lift (core func $i "raise")))
  (func (export "drops") (result u32) (canon lift (core func $i "drops")))
  (func (export "boom") (canon lift (core func $i "boom")))
)
"#;

/// The server, which restarts when it traps.
async fn server(engine: &Engine) -> Result<Arc<Callee<()>>> {
    let component = Component::new(engine, SERVER)?;
    let (store, instance) = instantiate(engine, &component).await?;
    let supervisor = Restarter {
        engine: engine.clone(),
        source: SERVER,
        restarts: Arc::default(),
    };
    Ok(Callee::new(
        "server",
        store,
        instance,
        &component,
        Some(Box::new(supervisor)),
        None,
    ))
}

type Outcome = Arc<Mutex<Option<std::result::Result<u32, String>>>>;

/// Have a caller of its own call `hold` with `n`, in a task: what comes of
/// it, once it is done.
async fn hold(scheduler: &Handle, engine: &Engine, server: &Arc<Callee<()>>, n: u32) -> Result<Outcome> {
    let (mut store, instance, _) = link_to(scheduler, engine, server.clone(), SERVER_CALLER).await?;
    let outcome = Outcome::default();
    let out = outcome.clone();
    scheduler.spawn(async move {
        let result = call::<(u32,), (u32,)>(&mut store, &instance, "hold", (n,)).await;
        *out.lock().unwrap() = Some(result.map(|(n,)| n).map_err(|e| format!("{e:?}")));
    });
    Ok(outcome)
}

/// Let the other tasks run for a while.
async fn a_while() {
    for _ in 0..100 {
        squire_sched::yield_now().await;
    }
}

#[test]
fn a_callee_with_async_functions_serves_many_calls_at_once() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let server = server(&engine).await?;
        let mut held = Vec::new();
        for n in 1..=300 {
            held.push(hold(&scheduler, &engine, &server, n).await?);
        }
        a_while().await;
        assert!(held.iter().all(|held| held.lock().unwrap().is_none()));
        assert!(server.try_lock().is_err(), "it is serving");
        // A call that is not async is served meanwhile too.
        let (mut store, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        call::<(u32,), ()>(&mut store, &instance, "raise", (1000,)).await?;
        for (held, n) in held.iter().zip(1..) {
            while held.lock().unwrap().is_none() {
                squire_sched::yield_now().await;
            }
            assert_eq!(held.lock().unwrap().take(), Some(Ok(1000 + n)));
        }
        // Done with all, it can be called directly, and called again.
        assert!(server.try_lock().is_ok());
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "drops", ()).await?,
            (600,)
        );
        Ok(())
    })
}

#[test]
fn a_trap_fails_every_call_being_served() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let server = server(&engine).await?;
        let held = [
            hold(&scheduler, &engine, &server, 1).await?,
            hold(&scheduler, &engine, &server, 2).await?,
        ];
        let (mut store, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        a_while().await;
        let error = call::<(), ()>(&mut store, &instance, "boom", ())
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains("server trapped: "), "{error:?}");
        a_while().await;
        for held in held {
            let error = held.lock().unwrap().take().expect("it failed").unwrap_err();
            assert!(error.contains("server trapped: "), "{error}");
        }
        // The instance in its place serves later calls.
        let held = hold(&scheduler, &engine, &server, 3).await?;
        let (mut store, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        call::<(u32,), ()>(&mut store, &instance, "raise", (10,)).await?;
        a_while().await;
        assert_eq!(held.lock().unwrap().take(), Some(Ok(13)));
        Ok(())
    })
}

/// A caller that goes while a call of its is served takes nothing with it:
/// the call ends, and then what the caller lent it, and what it returns,
/// drop.
#[test]
fn a_call_outlives_its_caller() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let server = server(&engine).await?;
        let (mut gone, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        {
            let mut held = Box::pin(call::<(u32,), (u32,)>(&mut gone, &instance, "hold", (1,)));
            for _ in 0..100 {
                let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(held.as_mut().poll(cx))).await;
                assert!(polled.is_pending());
                squire_sched::yield_now().await;
            }
        }
        drop(gone);
        a_while().await;
        let (mut store, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "drops", ()).await?,
            (0,)
        );
        call::<(u32,), ()>(&mut store, &instance, "raise", (10,)).await?;
        a_while().await;
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "drops", ()).await?,
            (2,)
        );
        Ok(())
    })
}

/// A caller waits as a whole for a call that is not async, while a call of
/// its own that was made before goes on.
#[test]
fn a_caller_can_call_a_callee_that_serves_it() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let server = server(&engine).await?;
        let (mut store, instance, _) = link_to(&scheduler, &engine, server, SERVER_CALLER).await?;
        assert_eq!(
            call::<(u32,), (u32,)>(&mut store, &instance, "both", (5,)).await?,
            (15,)
        );
        Ok(())
    })
}

#[test]
fn calls_under_way_are_capped() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let server = server(&engine).await?;
        for (calls, fails) in [(MAX_CALLS as u32, false), (MAX_CALLS as u32 + 1, true)] {
            let (mut store, instance, _) =
                link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
            let mut flood = Box::pin(call::<(u32,), ()>(&mut store, &instance, "flood", (calls,)));
            let mut failed = None;
            for _ in 0..100_000 {
                match std::future::poll_fn(|cx| std::task::Poll::Ready(flood.as_mut().poll(cx))).await {
                    std::task::Poll::Ready(Err(error)) => {
                        failed = Some(format!("{error:?}"));
                        break;
                    }
                    std::task::Poll::Ready(Ok(())) => break,
                    std::task::Poll::Pending => squire_sched::yield_now().await,
                }
            }
            assert_eq!(failed.is_some(), fails, "{calls}: {failed:?}");
            if let Some(error) = failed {
                assert!(error.contains("too many calls at once"), "{error}");
            }
        }
        // They end, though their callers are gone.
        let (mut store, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        call::<(u32,), ()>(&mut store, &instance, "raise", (10,)).await?;
        while server.try_lock().is_err() {
            squire_sched::yield_now().await;
        }
        Ok(())
    })
}

/// The server is still busy with a call that its caller cancelled, and with
/// what that call was lent.
#[test]
fn a_cancelled_call_goes_on() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let server = server(&engine).await?;
        let held = hold(&scheduler, &engine, &server, 1).await?;
        a_while().await;
        let (mut store, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        let error = call::<(u32,), ()>(&mut store, &instance, "cancel", (1,)).await;
        let error = format!("{:?}", error.unwrap_err());
        assert!(error.contains("still lent"), "{error}");
        // That is no trap of the server's.
        assert!(held.lock().unwrap().is_none());
        let (mut store, instance, _) = link_to(&scheduler, &engine, server.clone(), SERVER_CALLER).await?;
        call::<(u32,), ()>(&mut store, &instance, "cancel", (0,)).await?;
        a_while().await;
        assert_eq!(held.lock().unwrap().take(), Some(Ok(11)));
        // Of each of the three calls: what it lent, and what came back.
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "drops", ()).await?,
            (6,)
        );
        Ok(())
    })
}

/// A callee nobody holds ends, with the calls it is serving.
#[test]
fn a_callee_ends_with_its_last_holder() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let ended = Arc::new(());
        let component = Component::new(&engine, SERVER)?;
        let mut provider = store(&engine, ended.clone());
        let instance = Linker::new(&engine)
            .instantiate_async(&mut provider, &component)
            .await?;
        let server = Callee::new("server", provider, instance, &component, None, None);
        let mut links = Links::new(scheduler.clone(), Cleanups::default());
        let id = links.add(server);
        let caller = Component::new(&engine, SERVER_CALLER)?;
        let mut linker = Linker::new(&engine);
        links.link(
            &mut linker,
            &caller,
            "test:link/server",
            id,
            |links: &mut Links<_>| links,
        )?;
        let mut store = store(&engine, links);
        let instance = linker.instantiate_async(&mut store, &caller).await?;
        let hold = instance.get_typed_func::<(u32,), (u32,)>(&mut store, "hold")?;
        {
            let mut held = Box::pin(hold.call_async(&mut store, (1,)));
            for _ in 0..100 {
                let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(held.as_mut().poll(cx))).await;
                assert!(polled.is_pending());
                squire_sched::yield_now().await;
            }
        }
        assert_eq!(Arc::strong_count(&ended), 2);
        drop(store);
        drop(linker);
        a_while().await;
        assert_eq!(Arc::strong_count(&ended), 1);
        Ok(())
    })
}

/// A provider of `test:link/counters`, a counter that has a method, and of
/// `test:link/shelf`, functions that use it. Its counters count from `base`.
fn shelf(base: u32) -> String {
    format!(
        r#"
(component
  (type $counter (resource (rep i32)))
  (core func $new (canon resource.new $counter))
  (core func $drop (canon resource.drop $counter))
  (core module $m
    (import "" "new" (func $new (param i32) (result i32)))
    (import "" "drop" (func $drop (param i32)))
    (memory (export "mem") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 1024))
    (func (export "make") (param i32) (result i32) (call $new (local.get 0)))
    (func (export "get") (param i32) (result i32) (i32.add (local.get 0) (i32.const {base})))
    (func (export "take") (param i32) (result i32)
      (call $drop (local.get 0))
      (i32.store8 (i32.const 16) (i32.const 0))
      (i32.store (i32.const 20) (i32.const {base}))
      (i32.const 16))
    (func (export "boom") (result i32) unreachable))
  (core instance $i (instantiate $m
    (with "" (instance (export "new" (func $new)) (export "drop" (func $drop))))))
  (alias core export $i "mem" (core memory $mem))
  (alias core export $i "realloc" (core func $realloc))
  (func $make (param "n" u32) (result (own $counter)) (canon lift (core func $i "make")))
  (func $get (param "self" (borrow $counter)) (result u32) (canon lift (core func $i "get")))
  (func $take (param "c" (own $counter)) (result (result u32 (error string)))
    (canon lift (core func $i "take") (memory $mem) (realloc $realloc)))
  (func $boom (result (result u32 (error string)))
    (canon lift (core func $i "boom") (memory $mem) (realloc $realloc)))
  (component $counters
    (import "counter" (type $c (sub resource)))
    (import "get" (func $get (param "self" (borrow $c)) (result u32)))
    (export $e "counter" (type $c))
    (export "[method]counter.get" (func $get) (func (param "self" (borrow $e)) (result u32))))
  (instance $counters (instantiate $counters (with "counter" (type $counter)) (with "get" (func $get))))
  (component $shelf
    (import "counter" (type $c (sub resource)))
    (import "make" (func $make (param "n" u32) (result (own $c))))
    (import "take" (func $take (param "c" (own $c)) (result (result u32 (error string)))))
    (import "boom" (func $boom (result (result u32 (error string)))))
    (export $e "counter" (type $c))
    (export "make" (func $make) (func (param "n" u32) (result (own $e))))
    (export "take" (func $take) (func (param "c" (own $e)) (result (result u32 (error string)))))
    (export "boom" (func $boom)))
  (instance $shelf (instantiate $shelf
    (with "counter" (type $counter))
    (with "make" (func $make))
    (with "take" (func $take))
    (with "boom" (func $boom))))
  (export "test:link/counters" (instance $counters))
  (export "test:link/shelf" (instance $shelf))
)
"#
    )
}

/// A caller of every provider of `test:link/shelf`: `count` is how many run,
/// `name` the name of number `i`, `get` what a counter `n` of number `i`
/// says, `give` 0 if number `to` takes a counter that number `from` made (1
/// if it gets an error), `boom` 1 if a call in number `i` fails, and `hoard`
/// keeps a counter of each.
const EVERY: &str = r#"
(component
  (import "test:link/counters" (instance $counters
    (export "counter" (type $counter (sub resource)))
    (export "[method]counter.get" (func (param "self" (borrow $counter)) (result u32)))))
  (alias export $counters "counter" (type $counter))
  (import "shelves" (instance $shelves
    (export "counter" (type $c (eq $counter)))
    (export "shelf" (type $s (sub resource)))
    (export "[static]shelf.providers" (func (result (list (own $s)))))
    (export "[method]shelf.provider-name" (func (param "self" (borrow $s)) (result string)))
    (export "[method]shelf.make" (func (param "self" (borrow $s)) (param "n" u32) (result (own $c))))
    (export "[method]shelf.take" (func (param "self" (borrow $s)) (param "c" (own $c))
      (result (result u32 (error string)))))
    (export "[method]shelf.boom" (func (param "self" (borrow $s)) (result (result u32 (error string)))))))
  (alias export $shelves "shelf" (type $shelf))
  (core module $libc
    (memory (export "mem") 1)
    (global $bump (mut i32) (i32.const 1024))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $bump))
      (global.set $bump (i32.add (local.get $p) (i32.and (i32.add (local.get 3) (i32.const 15)) (i32.const -8))))
      (local.get $p)))
  (core instance $libc (instantiate $libc))
  (core func $get (canon lower (func $counters "[method]counter.get")))
  (core func $all (canon lower (func $shelves "[static]shelf.providers")
    (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $name (canon lower (func $shelves "[method]shelf.provider-name")
    (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $make (canon lower (func $shelves "[method]shelf.make")))
  (core func $take (canon lower (func $shelves "[method]shelf.take")
    (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $boom (canon lower (func $shelves "[method]shelf.boom")
    (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $drop (canon resource.drop $counter))
  (core func $drop-shelf (canon resource.drop $shelf))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "get" (func $get (param i32) (result i32)))
    (import "" "all" (func $all (param i32)))
    (import "" "name" (func $name (param i32 i32)))
    (import "" "make" (func $make (param i32 i32) (result i32)))
    (import "" "take" (func $take (param i32 i32 i32)))
    (import "" "boom" (func $boom (param i32 i32)))
    (import "" "drop" (func $drop (param i32)))
    (import "" "drop-shelf" (func $drop-shelf (param i32)))
    ;; Number `i`, with the others dropped.
    (func $shelf (param $i i32) (result i32)
      (local $n i32) (local $p i32) (local $k i32) (local $it i32) (local $found i32)
      (call $all (i32.const 200))
      (local.set $p (i32.load (i32.const 200)))
      (local.set $n (i32.load (i32.const 204)))
      (block $done
        (loop $next
          (br_if $done (i32.eq (local.get $k) (local.get $n)))
          (local.set $it (i32.load (i32.add (local.get $p) (i32.shl (local.get $k) (i32.const 2)))))
          (if (i32.eq (local.get $k) (local.get $i))
            (then (local.set $found (local.get $it)))
            (else (call $drop-shelf (local.get $it))))
          (local.set $k (i32.add (local.get $k) (i32.const 1)))
          (br $next)))
      (local.get $found))
    (func (export "count") (result i32)
      (drop (call $shelf (i32.const -1)))
      (i32.load (i32.const 204)))
    (func (export "name") (param i32) (result i32)
      (local $s i32)
      (local.set $s (call $shelf (local.get 0)))
      (call $name (local.get $s) (i32.const 300))
      (call $drop-shelf (local.get $s))
      (i32.const 300))
    (func $new (param $i i32) (param $n i32) (result i32)
      (local $s i32) (local $c i32)
      (local.set $s (call $shelf (local.get $i)))
      (local.set $c (call $make (local.get $s) (local.get $n)))
      (call $drop-shelf (local.get $s))
      (local.get $c))
    (func (export "get") (param $i i32) (param $n i32) (result i32)
      (local $c i32) (local $v i32)
      (local.set $c (call $new (local.get $i) (local.get $n)))
      (local.set $v (call $get (local.get $c)))
      (call $drop (local.get $c))
      (local.get $v))
    (func (export "give") (param $from i32) (param $to i32) (result i32)
      (local $s i32)
      (local.set $s (call $shelf (local.get $to)))
      (call $take (local.get $s) (call $new (local.get $from) (i32.const 1)) (i32.const 400))
      (call $drop-shelf (local.get $s))
      (i32.load8_u (i32.const 400)))
    (func (export "boom") (param $i i32) (result i32)
      (local $s i32)
      (local.set $s (call $shelf (local.get $i)))
      (call $boom (local.get $s) (i32.const 400))
      (call $drop-shelf (local.get $s))
      (i32.load8_u (i32.const 400)))
    (func (export "hoard")
      (drop (call $new (i32.const 0) (i32.const 1)))
      (drop (call $new (i32.const 1) (i32.const 1)))))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $libc "mem"))
    (export "get" (func $get))
    (export "all" (func $all))
    (export "name" (func $name))
    (export "make" (func $make))
    (export "take" (func $take))
    (export "boom" (func $boom))
    (export "drop" (func $drop))
    (export "drop-shelf" (func $drop-shelf))))))
  (func (export "count") (result u32) (canon lift (core func $i "count")))
  (func (export "name") (param "i" u32) (result string)
    (canon lift (core func $i "name") (memory (core memory $libc "mem"))))
  (func (export "get") (param "i" u32) (param "n" u32) (result u32) (canon lift (core func $i "get")))
  (func (export "give") (param "from" u32) (param "to" u32) (result u32) (canon lift (core func $i "give")))
  (func (export "boom") (param "i" u32) (result u32) (canon lift (core func $i "boom")))
  (func (export "hoard") (canon lift (core func $i "hoard"))))
"#;

const COUNTERS: &str = "test:link/counters";
const SHELF: &str = "test:link/shelf";

/// Instantiate [`EVERY`] with the providers `red`, whose counters count from
/// 100, `blue`, from 200, and `gone`, an empty place.
async fn link_every(
    scheduler: &Handle,
    cleanups: &Cleanups,
) -> Result<(Store<Caller>, Instance, Vec<ProviderId>)> {
    let engine = engine();
    let mut links = Links::new(scheduler.clone(), cleanups.clone());
    let mut each = Vec::new();
    for (name, base) in [("red", 100), ("blue", 200), ("gone", 300)] {
        let component = Component::new(&engine, shelf(base))?;
        let callee = if name == "gone" {
            Callee::empty(name, &component, "it is not there".into())
        } else {
            let (store, instance) = instantiate(&engine, &component).await?;
            Callee::new(name, store, instance, &component, None, None)
        };
        each.push((name.to_string(), links.add(callee)));
    }
    let ids: Vec<ProviderId> = each.iter().map(|&(_, id)| id).collect();
    let caller = Component::new(&engine, EVERY)?;
    let mut linker = Linker::new(&engine);
    let get: fn(&mut Caller) -> &mut Links<()> = |caller| &mut caller.links;
    links.link_every(&mut linker, &caller, "shelves", SHELF, &each, get)?;
    links.link_shared(&mut linker, &caller, COUNTERS, &ids, get)?;
    let mut store = store(&engine, Caller { links });
    let instance = linker.instantiate_async(&mut store, &caller).await?;
    Ok((store, instance, ids))
}

#[test]
fn every_provider_is_a_value() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, ids) = link_every(&scheduler, &Cleanups::default()).await?;
        // The one that is not there is left out.
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "count", ()).await?,
            (2,)
        );
        for (i, name) in ["red", "blue"].into_iter().enumerate() {
            let (named,): (String,) = call(&mut store, &instance, "name", (i as u32,)).await?;
            assert_eq!(named, name);
        }
        for id in ids {
            assert_eq!(store.data().links.handles(id), 0);
        }
        Ok(())
    })
}

#[test]
fn a_method_goes_to_the_provider_its_resource_is_in() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, ids) = link_every(&scheduler, &Cleanups::default()).await?;
        for (i, says) in [(0u32, 107), (1, 207), (0, 107)] {
            let (value,): (u32,) = call(&mut store, &instance, "get", (i, 7u32)).await?;
            assert_eq!(value, says);
        }
        call::<(), ()>(&mut store, &instance, "hoard", ()).await?;
        let held: Vec<usize> = ids.iter().map(|&id| store.data().links.handles(id)).collect();
        assert_eq!(held, [1, 1, 0]);
        Ok(())
    })
}

#[test]
fn a_provider_takes_no_resource_of_another() -> Result<()> {
    run(|scheduler| async move {
        let cleanups = Cleanups::default();
        let (mut store, instance, ids) = link_every(&scheduler, &cleanups).await?;
        for (from, to, failed) in [(0u32, 0u32, 0), (1, 1, 0), (0, 1, 1)] {
            let gave: (u32,) = call(&mut store, &instance, "give", (from, to)).await?;
            assert_eq!(gave, (failed,), "from {from} to {to}");
        }
        // Those that it gave up are dropped, by a task that is counted: the
        // caller could be stopped while their provider is busy.
        assert_eq!(cleanups.pending(), 1);
        a_while().await;
        assert_eq!(cleanups.pending(), 0);
        // Those that it gave up are gone either way.
        for id in ids {
            assert_eq!(store.data().links.handles(id), 0);
        }
        Ok(())
    })
}

#[test]
fn a_trap_in_one_provider_leaves_the_others() -> Result<()> {
    run(|scheduler| async move {
        let (mut store, instance, _) = link_every(&scheduler, &Cleanups::default()).await?;
        assert_eq!(
            call::<(u32,), (u32,)>(&mut store, &instance, "boom", (0,)).await?,
            (1,)
        );
        assert_eq!(
            call::<(), (u32,)>(&mut store, &instance, "count", ()).await?,
            (1,)
        );
        // Number 0 is the other one now.
        let (named,): (String,) = call(&mut store, &instance, "name", (0u32,)).await?;
        assert_eq!(named, "blue");
        assert_eq!(
            call::<(u32, u32), (u32,)>(&mut store, &instance, "get", (0, 1)).await?,
            (201,)
        );
        Ok(())
    })
}

/// What several providers serve has to say whose to call, and a resource
/// type's providers are the same wherever the caller imports it.
#[test]
fn shared_links_are_checked() -> Result<()> {
    run(|scheduler| async move {
        let engine = engine();
        let get: fn(&mut Caller) -> &mut Links<()> = |caller| &mut caller.links;
        let component = Component::new(&engine, shelf(0))?;
        let mut links = Links::new(scheduler.clone(), Cleanups::default());
        let mut ids = Vec::new();
        for name in ["red", "blue"] {
            ids.push(links.add(Callee::empty(name, &component, "it is not there".into())));
        }
        let free = r#"(component (import "test:link/shelf" (instance
            (export "boom" (func (result (result u32 (error string))))))))"#;
        let free = Component::new(&engine, free)?;
        let error = links
            .link_shared(&mut Linker::new(&engine), &free, SHELF, &ids, get)
            .unwrap_err();
        assert!(
            error.to_string().contains("nothing says whose to call"),
            "{error}"
        );

        let caller = Component::new(&engine, EVERY)?;
        let mut linker = Linker::new(&engine);
        links.link(&mut linker, &caller, COUNTERS, ids[0], get)?;
        let blue = [("blue".to_string(), ids[1])];
        let error = links
            .link_every(&mut linker, &caller, "shelves", SHELF, &blue, get)
            .unwrap_err();
        assert!(
            error.to_string().contains("comes from other providers"),
            "{error}"
        );
        Ok(())
    })
}
