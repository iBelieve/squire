//! Runs code that uses TLS and certificates on the host, compiled as for the
//! device: egress ([`Machine`]), over sockets of this machine, and a program
//! that checks certificates ([`Checker`]).

mod checker;
mod machine;

pub use checker::Checker;
pub use machine::{Connection, Machine};

use squire_engine::Tier;
use std::path::Path;
use wasmtime::Engine;
use wasmtime::component::Component;

/// The Squire package in `folder` of the repository.
fn compiled(folder: &str) -> (Engine, Component) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = lang::package::Source::load(&root.join(folder)).unwrap();
    let wasm = lang::wit::component(source, &root.join("wit")).unwrap();
    let engine = Engine::new(&Tier::Optimized.config(None).unwrap()).unwrap();
    let component = Component::new(&engine, wasm).unwrap();
    (engine, component)
}
