//! Kernel links between two small components written in the component
//! model's text format: a provider exporting `test:link/api` and a caller
//! importing it.

use squire_link::{Callee, Cleanups, Links, MAX_HANDLES, ProviderId};
use squire_sched::{Clock, Handle, Scheduler};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, Result, Store};

const API: &str = "test:link/api";

/// The provider: `add`, `echo`, a `counter` resource whose representation
/// is its value, `take` (which consumes a counter) and `boom`, which traps.
const PROVIDER: &str = r#"
(component
  (type $counter (resource (rep i32)))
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
  (func $ctor (param "start" u32) (result (own $counter)) (canon lift (core func $i "new")))
  (func $get (param "self" (borrow $counter)) (result u32) (canon lift (core func $i "get")))
  (func $take (param "c" (own $counter)) (result u32) (canon lift (core func $i "take")))
  (func $boom (canon lift (core func $i "boom")))
  (type $color (enum "red" "green"))
  (func $pick (result $color) (canon lift (core func $i "pick")))
  (func $peek (param "c" (borrow $counter)) (result u32) (canon lift (core func $i "get")))
  ;; Exported functions must name the resource type they use, so they are
  ;; re-exported by a small component, as wit-component does it.
  (component $api
    (import "counter" (type $c (sub resource)))
    (import "add" (func $add (param "a" u32) (param "b" u32) (result u32)))
    (import "echo" (func $echo (param "s" string) (result string)))
    (import "[constructor]counter" (func $ctor (param "start" u32) (result (own $c))))
    (import "[method]counter.get" (func $get (param "self" (borrow $c)) (result u32)))
    (import "take" (func $take (param "c" (own $c)) (result u32)))
    (import "boom" (func $boom))
    (type $color (enum "red" "green"))
    (import "color" (type $k (eq $color)))
    (import "pick" (func $pick (result $k)))
    (export $e "counter" (type $c))
    (export $ke "color" (type $k))
    (export "pick" (func $pick) (func (result $ke)))
    (export "add" (func $add))
    (export "echo" (func $echo))
    (export "[constructor]counter" (func $ctor) (func (param "start" u32) (result (own $e))))
    (export "[method]counter.get" (func $get) (func (param "self" (borrow $e)) (result u32)))
    (export "take" (func $take) (func (param "c" (own $e)) (result u32)))
    (export "boom" (func $boom)))
  (instance $api (instantiate $api
    (with "counter" (type $counter))
    (with "add" (func $add))
    (with "echo" (func $echo))
    (with "[constructor]counter" (func $ctor))
    (with "[method]counter.get" (func $get))
    (with "take" (func $take))
    (with "boom" (func $boom))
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
    (export "[constructor]counter" (func (param "start" u32) (result (own $counter))))
    (export "[method]counter.get" (func (param "self" (borrow $counter)) (result u32)))
    (export "take" (func (param "c" (own $counter)) (result u32)))
    (export "boom" (func))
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
  (alias export $api "[constructor]counter" (func $ctor))
  (alias export $api "[method]counter.get" (func $get))
  (alias export $api "take" (func $take))
  (alias export $api "boom" (func $boom))
  (alias export $api "pick" (func $pick))
  (import "test:link/more" (instance $more
    (export "counter" (type (eq $counter)))
    (export "peek" (func (param "c" (borrow $counter)) (result u32)))))
  (alias export $more "peek" (func $peek))
  (core func $add (canon lower (func $add)))
  (core func $echo (canon lower (func $echo) (memory (core memory $libc "mem")) (realloc (core func $libc "realloc"))))
  (core func $ctor (canon lower (func $ctor)))
  (core func $get (canon lower (func $get)))
  (core func $take (canon lower (func $take)))
  (core func $boom (canon lower (func $boom)))
  (core func $pick (canon lower (func $pick)))
  (core func $peek (canon lower (func $peek)))
  (core func $drop (canon resource.drop $counter))
  (core module $m
    (import "libc" "mem" (memory 1))
    (import "api" "add" (func $add (param i32 i32) (result i32)))
    (import "api" "echo" (func $echo (param i32 i32 i32)))
    (import "api" "ctor" (func $ctor (param i32) (result i32)))
    (import "api" "get" (func $get (param i32) (result i32)))
    (import "api" "take" (func $take (param i32) (result i32)))
    (import "api" "boom" (func $boom))
    (import "api" "drop" (func $drop (param i32)))
    (import "api" "pick" (func $pick (result i32)))
    (import "api" "peek" (func $peek (param i32) (result i32)))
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
      (local.get $v)))
  (core instance $i (instantiate $m
    (with "libc" (instance $libc))
    (with "api" (instance
      (export "add" (func $add))
      (export "echo" (func $echo))
      (export "ctor" (func $ctor))
      (export "get" (func $get))
      (export "take" (func $take))
      (export "boom" (func $boom))
      (export "drop" (func $drop))
      (export "pick" (func $pick))
      (export "peek" (func $peek))))))
"#;

const CALLER_EXPORTS: &str = r#"
  (func (export "add") (result u32) (canon lift (core func $i "add")))
  (func (export "echo") (result s32) (canon lift (core func $i "echo")))
  (func (export "counters") (result u32) (canon lift (core func $i "counters")))
  (func (export "hoard") (param "n" u32) (canon lift (core func $i "hoard")))
  (func (export "forge") (result u32) (canon lift (core func $i "forge")))
  (func (export "boom") (canon lift (core func $i "boom")))
  (func (export "pick") (result u32) (canon lift (core func $i "pick")))
  (func (export "peek") (result u32) (canon lift (core func $i "peek")))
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
    Engine::new(&squire_engine::config()).unwrap()
}

/// A store that lets guests run (the engine counts epochs).
fn store<T>(engine: &Engine, data: T) -> Store<T> {
    let mut store = Store::new(engine, data);
    store.set_epoch_deadline(u64::MAX);
    store
}

/// Instantiate the provider.
async fn provider(engine: &Engine) -> Result<Arc<Callee<()>>> {
    let component = Component::new(engine, PROVIDER)?;
    let mut provider_store = store(engine, ());
    let provider = Linker::new(engine)
        .instantiate_async(&mut provider_store, &component)
        .await?;
    Ok(Callee::new(provider_store, provider, &component))
}

/// Instantiate the provider and `caller` linked to it.
async fn link(
    scheduler: &Handle,
    caller: &str,
) -> Result<(Store<Caller>, wasmtime::component::Instance, ProviderId)> {
    let engine = engine();
    link_to(scheduler, &engine, provider(&engine).await?, caller).await
}

/// Instantiate `caller` linked to `callee`.
async fn link_to(
    scheduler: &Handle,
    engine: &Engine,
    callee: Arc<Callee<()>>,
    caller: &str,
) -> Result<(Store<Caller>, wasmtime::component::Instance, ProviderId)> {
    link_counting(scheduler, engine, callee, caller, &Cleanups::default()).await
}

/// Like [`link_to`], counting the caller's cleanup in `cleanups`.
async fn link_counting(
    scheduler: &Handle,
    engine: &Engine,
    callee: Arc<Callee<()>>,
    caller: &str,
    cleanups: &Cleanups,
) -> Result<(Store<Caller>, wasmtime::component::Instance, ProviderId)> {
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

async fn call<P, R>(
    store: &mut Store<Caller>,
    instance: &wasmtime::component::Instance,
    name: &str,
    params: P,
) -> Result<R>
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
        let err = call::<(), ()>(&mut store, &instance, "boom", ())
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("unreachable"), "{err:?}");
        Ok(())
    })
}

#[test]
fn the_provider_can_be_called_directly() -> Result<()> {
    run(|scheduler| async move {
        let (store, _, id) = link(&scheduler, &full_caller()).await?;
        let callee = store.data().links.callee(id).clone();
        let provider = callee.instance();
        let mut provider_store = callee.store().await;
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
        let busy = callee.try_store()?;
        // Linking another caller does not wait for the busy callee.
        link_to(&scheduler, &engine, callee.clone(), &full_caller()).await?;
        let Err(err) = callee.try_store() else {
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
