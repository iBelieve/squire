//! Squire's on-device compiler: Wasmtime's compilers, Cranelift and Winch,
//! built as a WebAssembly component.
//!
//! It exports three functions (`wit/compiler.wit`): `compile-component`
//! turns a WebAssembly component into Wasmtime's precompiled format, as
//! native code from Winch (quick to compile) or Cranelift (quick to run), or
//! as Pulley bytecode, with the engine configuration the kernel runs that
//! tier with (`squire_engine::Tier`); `compile-module` does the same for a
//! core module that components share (a JavaScript engine); `compose` links
//! components into one, so that their calls to each other need no kernel
//! code (milestone 4).
//!
//! The boot image carries this component already compiled to native
//! aarch64 code, and to Pulley to compare with (by `tools/mkimage`, the one
//! host compilation step), and the kernel uses it to compile everything else
//! on the device (milestone 7: native, it compiles about 17 times faster
//! than interpreted). It is built for
//! `wasm32-unknown-unknown`, so it imports nothing: no WASI, no clock, no
//! filesystem. A pure function from bytes to bytes.

#[cfg(target_family = "wasm")]
mod runtime_hooks;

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
    fn compile_component(wasm: Vec<u8>, tier: Tier, target: String) -> Result<Vec<u8>, String> {
        compile(&wasm, tier, &target)
    }

    fn compile_module(wasm: Vec<u8>, tier: Tier, target: String) -> Result<Vec<u8>, String> {
        compile_module(&wasm, tier, &target)
    }

    fn compose(socket: Vec<u8>, plugs: Vec<Vec<u8>>) -> Result<Vec<u8>, String> {
        squire_compose::compose(socket, plugs)
    }
}

export!(Compiler);

/// Compile the component `wasm` to code of `tier` for `target`.
fn compile(wasm: &[u8], tier: Tier, target: &str) -> Result<Vec<u8>, String> {
    engine(tier, target)?
        .precompile_component(wasm)
        .map_err(|e| format!("{e:?}"))
}

/// Compile the core module `wasm` to code of `tier` for `target`.
fn compile_module(wasm: &[u8], tier: Tier, target: &str) -> Result<Vec<u8>, String> {
    engine(tier, target)?
        .precompile_module(wasm)
        .map_err(|e| format!("{e:?}"))
}

/// An engine that compiles to code of `tier` for `target`.
fn engine(tier: Tier, target: &str) -> Result<wasmtime::Engine, String> {
    timing::set_thread_profiler(Box::new(NoTiming));
    let tier = match tier {
        Tier::Pulley => squire_engine::Tier::Pulley,
        Tier::Baseline => squire_engine::Tier::Baseline,
        Tier::Optimized => squire_engine::Tier::Optimized,
    };
    let config = tier.config(Some(target)).map_err(|e| format!("{e:?}"))?;
    wasmtime::Engine::new(&config).map_err(|e| format!("{e:?}"))
}

#[cfg(test)]
mod tests {
    use super::{Tier, compile, compile_module};

    /// Exports `test:x/api` with `f: func() -> u32`.
    const PLUG: &str = r#"(component
        (core module $m (func (export "f") (result i32) (i32.const 42)))
        (core instance $i (instantiate $m))
        (func $f (result u32) (canon lift (core func $i "f")))
        (instance $api (export "f" (func $f)))
        (export "test:x/api" (instance $api)))"#;

    /// Imports `test:x/api` and `test:x/log`, exports `g`, which calls `f`.
    const SOCKET: &str = r#"(component
        (import "test:x/api" (instance $api (export "f" (func (result u32)))))
        (import "test:x/log" (instance $log (export "log" (func))))
        (alias export $api "f" (func $f))
        (core func $f (canon lower (func $f)))
        (core module $m (import "" "f" (func $f (result i32)))
            (func (export "g") (result i32) (call $f)))
        (core instance $i (instantiate $m (with "" (instance (export "f" (func $f))))))
        (func (export "g") (result u32) (canon lift (core func $i "g"))))"#;

    fn wasm(wat: &str) -> Vec<u8> {
        wat::parse_str(wat).unwrap()
    }

    #[test]
    fn every_tier_compiles_for_the_device() {
        for tier in [Tier::Pulley, Tier::Baseline, Tier::Optimized] {
            let code = compile(&wasm(PLUG), tier, squire_engine::DEVICE_TARGET).unwrap();
            assert!(!code.is_empty());
        }
    }

    /// A component whose core module uses the GC proposal: a struct.
    const GC: &str = r#"(component
        (core module $m
            (type $pair (struct (field i32) (field i32)))
            (func (export "f") (result i32)
                (struct.get $pair 1 (struct.new $pair (i32.const 1) (i32.const 42)))))
        (core instance $i (instantiate $m))
        (func (export "f") (result u32) (canon lift (core func $i "f"))))"#;

    #[test]
    fn gc_code_compiles_with_cranelift_and_pulley_but_not_winch() {
        for tier in [Tier::Pulley, Tier::Optimized] {
            let code = compile(&wasm(GC), tier, squire_engine::DEVICE_TARGET).unwrap();
            assert!(!code.is_empty());
        }
        // The runtime then compiles it with Cranelift instead.
        let err = compile(&wasm(GC), Tier::Baseline, squire_engine::DEVICE_TARGET).unwrap_err();
        assert!(err.contains("without the gc feature"), "{err}");
    }

    /// `PLUG`, reading its number with a load from a GC array
    /// (multibyte-array-access), as compiled Squire code copies bytes.
    const ARRAY_PLUG: &str = r#"(component
        (core module $m
            (type $bytes (array (mut i8)))
            (func (export "f") (result i32)
                (i32.load (type $bytes) (array.new_default $bytes (i32.const 4)) (i32.const 0))))
        (core instance $i (instantiate $m))
        (func $f (result u32) (canon lift (core func $i "f")))
        (instance $api (export "f" (func $f)))
        (export "test:x/api" (instance $api)))"#;

    #[test]
    fn components_that_load_from_arrays_compose_and_compile() {
        let composed = squire_compose::compose(wasm(SOCKET), vec![wasm(ARRAY_PLUG)]).unwrap();
        for tier in [Tier::Pulley, Tier::Optimized] {
            let code = compile(&composed, tier, squire_engine::DEVICE_TARGET).unwrap();
            assert!(!code.is_empty());
        }
    }

    #[test]
    fn modules_compile_for_the_device_and_components_import_them() {
        let module = wasm(r#"(module (func (export "f") (result i32) (i32.const 42)))"#);
        for tier in [Tier::Pulley, Tier::Baseline, Tier::Optimized] {
            let code = compile_module(&module, tier, squire_engine::DEVICE_TARGET).unwrap();
            assert!(!code.is_empty());
        }
        // A component is not a module.
        let err = compile_module(&wasm(PLUG), Tier::Baseline, squire_engine::DEVICE_TARGET).unwrap_err();
        assert!(!err.is_empty());
    }
}
