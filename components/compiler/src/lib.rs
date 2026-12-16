//! Squire's on-device compiler: Wasmtime's Cranelift-based compiler, built
//! as a WebAssembly component.
//!
//! It exports one function (`wit/compiler.wit`) that turns a WebAssembly
//! component into Wasmtime's precompiled format, targeting Pulley bytecode,
//! with the engine configuration the kernel runs (`squire_engine::config`).
//!
//! The boot image carries this component already compiled to Pulley (by
//! `tools/mkimage`, the one host compilation step), and the kernel uses it to
//! compile everything else on the device. It is built for
//! `wasm32-unknown-unknown`, so it imports nothing: no WASI, no clock, no
//! filesystem. A pure function from bytes to bytes.

use cranelift_codegen::timing::{self, Pass, Profiler};
use std::any::Any;

wit_bindgen::generate!({ path: "../../wit/compiler.wit" });

/// Cranelift times its passes by default, which reads a clock that
/// `wasm32-unknown-unknown` lacks (it panics). This profiler does nothing.
struct NoTiming;

impl Profiler for NoTiming {
    fn start_pass(&self, _pass: Pass) -> Box<dyn Any> {
        Box::new(())
    }
}

struct Compiler;

impl Guest for Compiler {
    fn compile_component(wasm: Vec<u8>) -> Result<Vec<u8>, String> {
        timing::set_thread_profiler(Box::new(NoTiming));
        let engine = wasmtime::Engine::new(&squire_engine::config()).map_err(|e| format!("{e:?}"))?;
        engine.precompile_component(&wasm).map_err(|e| format!("{e:?}"))
    }
}

export!(Compiler);
