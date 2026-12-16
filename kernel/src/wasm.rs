//! The WebAssembly runtime: Wasmtime, running Pulley bytecode.
//!
//! Nothing is compiled on a host except the compiler itself. At boot the
//! kernel loads the compiler component, which the boot image carries already
//! compiled to Pulley, and has it compile every `.wasm` module in the image
//! on the device. Then it runs each module with one host function:
//!
//! ```wit
//! squire.log(ptr: i32, len: i32)   // print a UTF-8 line from linear memory
//! ```

use crate::timer;
use alloc::string::String;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use spin::Once;
use squire_kernel::bootimage::BootImage;
use wasmtime::component::{Component, Linker as ComponentLinker};
use wasmtime::{Caller, Engine, Extern, Linker, Module, Result, Store, UpdateDeadline};

wasmtime::component::bindgen!({ path: "../wit/compiler.wit" });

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

fn millis_since(start: u64) -> u64 {
    (timer::counter() - start) * 1000 / timer::counter_freq()
}

/// Compile and run every module in `apps/` of the boot image.
pub fn run_boot_image(image: BootImage<'_>) -> Result<()> {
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
    let mut store = Store::new(engine, ());
    count_epochs(&mut store);
    let compiler = Compiler::instantiate(&mut store, &component, &ComponentLinker::new(engine))?;
    println!(
        "wasm: loaded the compiler component ({} KiB of Pulley bytecode) in {} ms",
        cwasm.len() >> 10,
        millis_since(start)
    );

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
        let compiled = compiler
            .call_compile(&mut store, file.data)?
            .map_err(|e| wasmtime::format_err!("compiling {name}: {e}"))?;
        println!(
            "wasm: compiled {name}.wasm ({} bytes) on the device in {} ms ({} epoch ticks)",
            file.data.len(),
            millis_since(start),
            YIELDS.load(Ordering::Relaxed) - yields,
        );

        // SAFETY: as above, but this code comes from the compiler component.
        // Pulley bytecode is trusted like native code, so the compiler is
        // part of the trusted computing base (see the planning doc).
        let module = unsafe { Module::deserialize(engine, &compiled)? };
        run_module(name, &module)?;
    }
    Ok(())
}

/// Per-instance state: the module's name, for log lines.
struct App {
    name: String,
}

/// Instantiate `module` with the `squire.log` host function and call its
/// `run` export.
fn run_module(name: &str, module: &Module) -> Result<()> {
    let engine = engine();
    let mut linker = Linker::<App>::new(engine);
    linker.func_wrap("squire", "log", log)?;
    let mut store = Store::new(engine, App { name: name.into() });
    count_epochs(&mut store);
    let instance = linker.instantiate(&mut store, module)?;
    let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;
    run.call(&mut store, ())?;
    println!("wasm: {name} finished");
    Ok(())
}

/// `squire.log(ptr, len)`: print `len` bytes of UTF-8 at `ptr` in the
/// caller's exported memory.
fn log(mut caller: Caller<'_, App>, ptr: u32, len: u32) -> Result<()> {
    let Some(Extern::Memory(memory)) = caller.get_export("memory") else {
        wasmtime::bail!("squire.log: the module exports no memory");
    };
    let (start, len) = (ptr as usize, len as usize);
    let (data, app) = memory.data_and_store_mut(&mut caller);
    let Some(bytes) = start.checked_add(len).and_then(|end| data.get(start..end)) else {
        wasmtime::bail!("squire.log: {ptr:#x}+{len} is outside linear memory");
    };
    match core::str::from_utf8(bytes) {
        Ok(text) => println!("[{}] {text}", app.name),
        Err(_) => println!("[{}] {}", app.name, String::from_utf8_lossy(bytes)),
    }
    Ok(())
}
