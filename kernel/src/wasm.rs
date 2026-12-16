//! The WebAssembly runtime: Wasmtime, running Pulley bytecode.
//!
//! Nothing is compiled on a host except the compiler itself. At boot the
//! kernel loads the compiler component, which the boot image carries already
//! compiled to Pulley, and has it compile every app in the image on the
//! device. Apps are components in the `squire:console/app` world
//! (`wit/console.wit`): the kernel provides their one import, the console,
//! and calls their `run` export.

use crate::timer;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use spin::Once;
use squire_kernel::bootimage::BootImage;
use squire_kernel::console::Untrusted;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Engine, Result, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline};

/// Bindings for the compiler component (`wit/compiler.wit`).
mod compiler {
    wasmtime::component::bindgen!({ path: "../wit/compiler.wit" });
}

/// Bindings for apps (`wit/console.wit`).
mod console {
    wasmtime::component::bindgen!({ path: "../wit/console.wit", world: "app" });
}

/// The one engine. The timer interrupt bumps its epoch.
static ENGINE: Once<Engine> = Once::new();

/// Epoch deadlines reached by guests, counted for the console log. A guest
/// that reaches its deadline is where a scheduler will preempt it later
/// (milestone 6); for now it just carries on.
static YIELDS: AtomicU64 = AtomicU64::new(0);

// Wasmtime's platform interface for `no_std` embedders (declared in
// wasmtime's `runtime/vm/sys/custom/capi.rs`; the C header is
// `wasmtime-platform.h`). Without virtual memory or signals-based traps it
// only needs thread-local storage: slot 0 for the runtime and slot 1 for
// component-model async state. The kernel runs WebAssembly on one core and
// never from an interrupt handler, so plain globals will do.
static TLS: [AtomicPtr<u8>; 2] = [const { AtomicPtr::new(core::ptr::null_mut()) }; 2];

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    TLS[slot].load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    TLS[slot].store(ptr, Ordering::Relaxed);
}

/// Create the engine.
pub fn init() {
    ENGINE.call_once(|| match Engine::new(&squire_engine::config()) {
        Ok(engine) => engine,
        Err(e) => panic!("cannot create the Wasmtime engine: {e:?}"),
    });
    println!("wasm: Wasmtime engine ready, target {}", squire_engine::TARGET);
}

/// Called from the timer interrupt: advance the epoch, so running guests
/// reach their deadlines. Only touches an atomic counter.
pub fn tick() {
    if let Some(engine) = ENGINE.get() {
        engine.increment_epoch();
    }
}

fn engine() -> &'static Engine {
    ENGINE.get().expect("wasm::init not called")
}

/// Let a store's guests run indefinitely, counting each epoch they cross.
fn count_epochs<T: 'static>(store: &mut Store<T>) {
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|_| {
        YIELDS.fetch_add(1, Ordering::Relaxed);
        Ok(UpdateDeadline::Continue(1))
    });
}

/// Limits for a store, so a guest cannot run the kernel heap dry: Wasmtime
/// allocates linear memories and tables on the heap, and an allocation
/// failure there panics the kernel. With `memory_may_move`, growing a
/// memory briefly needs its old and new size at once.
fn limits(memory_size: usize) -> StoreLimits {
    StoreLimitsBuilder::new()
        .memory_size(memory_size)
        .memories(4)
        .instances(32)
        .tables(32)
        .table_elements(1 << 16)
        .build()
}

/// The compiler's memory limit. It is trusted code, but its input is not.
const COMPILER_MEMORY: usize = 256 << 20;

/// Each app's memory limit.
const APP_MEMORY: usize = 64 << 20;

/// Print `text` from (or about) an app, one console line per line of text,
/// each shown safely ([`Untrusted`]).
fn report(prefix: &str, text: &str) {
    let mut lines = text.lines();
    println!("{prefix}{}", Untrusted(lines.next().unwrap_or("")));
    for line in lines {
        println!("    {}", Untrusted(line));
    }
}

fn millis_since(start: u64) -> u64 {
    (timer::counter() - start) * 1000 / timer::counter_freq()
}

/// Compile and run every app in `apps/` of the boot image, passing each
/// `args` after its name. An app that fails or traps is reported on the
/// console and does not stop the others; only a broken boot image or
/// compiler is an error.
pub fn run_boot_image(image: BootImage<'_>, args: &[&str]) -> Result<()> {
    let engine = engine();

    let start = timer::counter();
    let Some(cwasm) = image.file("compiler.cwasm").map_err(wasmtime::Error::msg)? else {
        wasmtime::bail!("the boot image has no compiler.cwasm");
    };
    // SAFETY: deserializing trusts the bytes to be Wasmtime output for this
    // engine. The compiler was precompiled by `tools/mkimage` with the same
    // Wasmtime version and `squire_engine::config()`, and the boot image is
    // as trusted as the kernel itself.
    let component = unsafe { Component::deserialize(engine, cwasm)? };
    let mut store = Store::new(engine, limits(COMPILER_MEMORY));
    store.limiter(|limits| limits);
    count_epochs(&mut store);
    let compiler = compiler::Compiler::instantiate(&mut store, &component, &Linker::new(engine))?;
    println!(
        "wasm: loaded the compiler component ({} KiB of Pulley bytecode) in {} ms",
        cwasm.len() >> 10,
        millis_since(start)
    );

    let mut linker = Linker::<Console>::new(engine);
    console::App::add_to_linker::<_, HasSelf<_>>(&mut linker, |console| console)?;

    for file in image.files() {
        let file = file.map_err(wasmtime::Error::msg)?;
        let Some(name) = file
            .name
            .strip_prefix("apps/")
            .and_then(|n| n.strip_suffix(".wasm"))
        else {
            continue;
        };

        let start = timer::counter();
        let yields = YIELDS.load(Ordering::Relaxed);
        let compiled = match compiler.call_compile_component(&mut store, file.data)? {
            Ok(compiled) => compiled,
            Err(e) => {
                report(&format!("wasm: cannot compile {name}.wasm: "), &e);
                continue;
            }
        };
        println!(
            "wasm: compiled {name}.wasm ({} bytes) on the device in {} ms ({} epoch ticks)",
            file.data.len(),
            millis_since(start),
            YIELDS.load(Ordering::Relaxed) - yields,
        );

        // SAFETY: as above, but this code comes from the compiler component.
        // Pulley bytecode is trusted like native code, so the compiler is
        // part of the trusted computing base (see the planning doc).
        let component = unsafe { Component::deserialize(engine, &compiled)? };
        match run_app(name, &component, &linker, args) {
            Ok(Ok(())) => println!("wasm: {name} finished"),
            Ok(Err(message)) => report(&format!("wasm: {name} failed: "), &message),
            Err(e) => report(&format!("wasm: {name} trapped: "), &format!("{e:?}")),
        }
    }
    Ok(())
}

/// Instantiate the app `component` in its own store and call its `run`
/// export with `name` and `args` as its arguments. The outer error is a trap
/// (or a failure to instantiate), the inner one the app's own error message.
fn run_app(
    name: &str,
    component: &Component,
    linker: &Linker<Console>,
    args: &[&str],
) -> Result<Result<(), String>> {
    let console = Console {
        name: name.into(),
        limits: limits(APP_MEMORY),
    };
    let mut store = Store::new(engine(), console);
    store.limiter(|console| &mut console.limits);
    count_epochs(&mut store);
    let app = console::App::instantiate(&mut store, component, linker)?;
    let argv: Vec<String> = core::iter::once(name)
        .chain(args.iter().copied())
        .map(ToString::to_string)
        .collect();
    app.call_run(&mut store, &argv)
}

/// The host side of `squire:console/console` for one app instance: lines go
/// to the serial console, labeled with the app's name.
struct Console {
    name: String,
    limits: StoreLimits,
}

impl console::squire::console::console::Host for Console {
    fn print(&mut self, line: String) {
        println!("[{}] {}", self.name, Untrusted(&line));
    }
}
