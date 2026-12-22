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

mod ids;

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
        compose(socket, plugs)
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

/// Plug the exports of `plugs` into the imports of `socket`, with
/// `wac-graph` (as `wac plug` does). The imports left open stay for what
/// they were for ([`ids`]).
fn compose(socket: Vec<u8>, plugs: Vec<Vec<u8>>) -> Result<Vec<u8>, String> {
    use wac_graph::{CompositionGraph, EncodeOptions, types::Package};
    use wasmparser::{Validator, WasmFeatures};

    let mut graph = CompositionGraph::new();
    let mut parts = Vec::new();
    let mut register = |name: &str, bytes: Vec<u8>| {
        parts.push(ids::of(&bytes).map_err(|e| format!("{name}: {e}"))?);
        let package = Package::from_bytes(name, None, bytes, graph.types_mut())
            .map_err(|e| format!("{name}: {e:#}"))?;
        graph
            .register_package(package)
            .map_err(|e| format!("{name}: {}", chain(&e)))
    };
    let socket = register("socket", socket)?;
    let plugs = plugs
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| register(&format!("plug {i}"), bytes))
        .collect::<Result<Vec<_>, _>>()?;
    wac_graph::plug(&mut graph, plugs, socket).map_err(|e| chain(&e))?;
    // Validated below instead, with the parser Wasmtime uses: wac-graph's is
    // older and does not know all that Squire's Wasmtime runs, such as
    // `v128.load` from a GC array.
    let options = EncodeOptions {
        validate: false,
        ..EncodeOptions::default()
    };
    let composed = graph.encode(options).map_err(|e| chain(&e))?;
    let composed = ids::keep(&composed, &parts)?;
    Validator::new_with_features(WasmFeatures::all())
        .validate_all(&composed)
        .map_err(|e| format!("the composed component is invalid: {e}"))?;
    Ok(composed)
}

/// An error and its causes, as one message.
fn chain(e: &dyn std::error::Error) -> String {
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        message += ": ";
        message += &cause.to_string();
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::{Tier, compile, compile_module, compose};
    use wac_graph::types::{Package, Types};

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
    fn plugs_fill_the_imports_they_export() {
        let composed = compose(wasm(SOCKET), vec![wasm(PLUG)]).unwrap();
        let mut types = Types::default();
        let package = Package::from_bytes("composed", None, composed, &mut types).unwrap();
        let world = &types[package.ty()];
        // `api` is linked inside; `log` is still needed from outside.
        assert_eq!(world.imports.keys().collect::<Vec<_>>(), ["test:x/log"]);
        assert_eq!(world.exports.keys().collect::<Vec<_>>(), ["g"]);
    }

    /// Like `SOCKET`, but its code comes from a core module it imports, as
    /// a TypeScript app imports its shared engine (`squire_runtime::shared`).
    const SHARING_SOCKET: &str = r#"(component
        (core type $engine (module (import "" "f" (func (result i32))) (export "g" (func (result i32)))))
        (import "shared-module-sha256-x00ff" (core module $engine (type $engine)))
        (import "test:x/api" (instance $api (export "f" (func (result u32)))))
        (alias export $api "f" (func $f))
        (core func $f (canon lower (func $f)))
        (core instance $i (instantiate $engine (with "" (instance (export "f" (func $f))))))
        (func (export "g") (result u32) (canon lift (core func $i "g"))))"#;

    #[test]
    fn composing_keeps_imports_of_shared_modules() {
        let composed = compose(wasm(SHARING_SOCKET), vec![wasm(PLUG)]).unwrap();
        let mut types = Types::default();
        let package = Package::from_bytes("composed", None, composed, &mut types).unwrap();
        let world = &types[package.ty()];
        assert_eq!(
            world.imports.keys().collect::<Vec<_>>(),
            ["shared-module-sha256-x00ff"]
        );
    }

    #[test]
    fn composing_keeps_what_imports_are_for() {
        let log = r#"(import "test:x/log" "#;
        let on = |id: &str| SOCKET.replace(log, &format!("{log}(external-id \"{id}\") "));
        let plug = |id: &str| {
            let import = format!(r#"(component (import "test:x/log" {id} (instance (export "log" (func))))"#);
            PLUG.replacen("(component", &import, 1)
        };
        let log_id = |wasm: &[u8]| super::ids::of(wasm).unwrap()["test:x/log"].clone();

        let composed = compose(wasm(&on("virtio:rng")), vec![wasm(PLUG)]).unwrap();
        assert_eq!(log_id(&composed).as_deref(), Some("virtio:rng"));
        Package::from_bytes("composed", None, composed, &mut Types::default()).unwrap();
        // A plug's, too.
        let import = r#"(component (import "tablet" (implements "test:x/log") (external-id "virtio:input")
            (instance (export "log" (func))))"#;
        let named = PLUG.replacen("(component", import, 1);
        let composed = compose(wasm(SOCKET), vec![wasm(&named)]).unwrap();
        assert_eq!(log_id(&composed), None);
        assert_eq!(
            super::ids::of(&composed).unwrap()["tablet"].as_deref(),
            Some("virtio:input")
        );

        // One import of the result cannot be for two things.
        let same = plug(r#"(external-id "virtio:rng")"#);
        let composed = compose(wasm(&on("virtio:rng")), vec![wasm(&same)]).unwrap();
        assert_eq!(log_id(&composed).as_deref(), Some("virtio:rng"));
        let err = compose(wasm(&on("virtio:blk")), vec![wasm(&same)]).unwrap_err();
        assert_eq!(
            err,
            "two of the components import test:x/log, one for virtio:blk and one for virtio:rng"
        );
        let err = compose(wasm(SOCKET), vec![wasm(&same)]).unwrap_err();
        assert!(err.contains("one for nothing in particular"), "{err}");
    }

    #[test]
    fn plugs_that_fit_nothing_are_an_error() {
        let err = compose(wasm(PLUG), vec![wasm(PLUG)]).unwrap_err();
        assert!(err.contains("no matching imports"), "{err}");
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
        let composed = compose(wasm(SOCKET), vec![wasm(ARRAY_PLUG)]).unwrap();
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

    #[test]
    fn composing_invalid_code_is_an_error() {
        // `f` returns an i64 where it promises an i32.
        let plug = PLUG.replace("i32.const 42", "i64.const 42");
        let err = compose(wasm(SOCKET), vec![wasm(&plug)]).unwrap_err();
        assert!(err.contains("type mismatch"), "{err}");
    }

    #[test]
    fn invalid_components_are_an_error() {
        let err = compose(b"not wasm".to_vec(), vec![]).unwrap_err();
        assert!(err.starts_with("socket: "), "{err}");
    }
}
