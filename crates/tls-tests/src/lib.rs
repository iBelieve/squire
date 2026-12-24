//! Runs code that uses TLS and certificates on the host, compiled as for the
//! device: egress ([`Machine`]), over sockets of this machine, and a program
//! that checks certificates ([`Checker`]). The signatures and roots are those of
//! egress, `egress-certificates`, built for the host.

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

/// Implements `squire:certificates` and the console for a type with a field `lines`
/// for what is printed, with the bindings in `$bindings`.
macro_rules! host {
    ($host:ty, $bindings:ident) => {
        const _: () = {
            use $bindings::squire::{certificates::roots, certificates::signatures, console::console};

            impl console::Host for $host {
                fn print(&mut self, line: String) {
                    self.lines.push(line);
                }
            }

            impl roots::Host for $host {
                fn named(&mut self, subject: Vec<u8>) -> Vec<roots::Authority> {
                    let found = egress_certificates::roots::named(&subject);
                    let ours = |one: egress_certificates::Authority| roots::Authority {
                        subject: one.subject,
                        key: one.key,
                        constraints: one.constraints,
                    };
                    found.into_iter().map(ours).collect()
                }
            }

            impl signatures::Host for $host {
                fn is_signed(
                    &mut self,
                    kind: signatures::Signature,
                    digest: signatures::Digest,
                    public: Vec<u8>,
                    message: Vec<u8>,
                    signature: Vec<u8>,
                ) -> bool {
                    use egress_certificates::{Digest, Signature};
                    let kind = match kind {
                        signatures::Signature::EcdsaP256 => Signature::EcdsaP256,
                        signatures::Signature::EcdsaP384 => Signature::EcdsaP384,
                        signatures::Signature::Ed25519 => Signature::Ed25519,
                        signatures::Signature::RsaPkcs1 => Signature::RsaPkcs1,
                        signatures::Signature::RsaPss => Signature::RsaPss,
                    };
                    let digest = match digest {
                        signatures::Digest::Sha256 => Digest::Sha256,
                        signatures::Digest::Sha384 => Digest::Sha384,
                        signatures::Digest::Sha512 => Digest::Sha512,
                    };
                    egress_certificates::signatures::is_signed(kind, digest, &public, &message, &signature)
                }
            }
        };
    };
}
use host;
