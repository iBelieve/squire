//! Runs code that uses TLS and certificates on the host, compiled as for the
//! device: egress ([`Machine`]), over sockets of this machine, and a program
//! that checks certificates ([`Checker`]). The cryptography is that of egress,
//! `egress-crypto`, built for the host.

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

/// Implements `squire:crypto` and the console for a type with a field `lines`
/// for what is printed, with the bindings in `$bindings`.
macro_rules! host {
    ($host:ty, $bindings:ident) => {
        const _: () = {
            use egress_crypto::math;
            use $bindings::squire::{console::console, crypto::crypto, crypto::roots};

            impl console::Host for $host {
                fn print(&mut self, line: String) {
                    self.lines.push(line);
                }
            }

            impl roots::Host for $host {
                fn named(&mut self, subject: Vec<u8>) -> Vec<roots::Authority> {
                    let found = egress_crypto::roots::named(&subject);
                    let ours = |one: egress_crypto::Authority| roots::Authority {
                        subject: one.subject,
                        key: one.key,
                        constraints: one.constraints,
                    };
                    found.into_iter().map(ours).collect()
                }
            }

            fn curve(curve: crypto::Curve) -> egress_crypto::Curve {
                match curve {
                    crypto::Curve::X25519 => egress_crypto::Curve::X25519,
                    crypto::Curve::P256 => egress_crypto::Curve::P256,
                }
            }

            fn aead(aead: crypto::Aead) -> egress_crypto::Aead {
                match aead {
                    crypto::Aead::Chacha20Poly1305 => egress_crypto::Aead::Chacha20Poly1305,
                    crypto::Aead::Aes128Gcm => egress_crypto::Aead::Aes128Gcm,
                    crypto::Aead::Aes256Gcm => egress_crypto::Aead::Aes256Gcm,
                }
            }

            impl crypto::Host for $host {
                fn public_key(&mut self, on: crypto::Curve, secret: Vec<u8>) -> Option<Vec<u8>> {
                    math::public_key(curve(on), &secret)
                }

                fn shared_secret(
                    &mut self,
                    on: crypto::Curve,
                    secret: Vec<u8>,
                    public: Vec<u8>,
                ) -> Option<Vec<u8>> {
                    math::shared_secret(curve(on), &secret, &public)
                }

                fn seal(
                    &mut self,
                    with: crypto::Aead,
                    key: Vec<u8>,
                    nonce: Vec<u8>,
                    extra: Vec<u8>,
                    data: Vec<u8>,
                ) -> Option<Vec<u8>> {
                    math::seal(aead(with), &key, &nonce, &extra, data)
                }

                fn open(
                    &mut self,
                    with: crypto::Aead,
                    key: Vec<u8>,
                    nonce: Vec<u8>,
                    extra: Vec<u8>,
                    sealed: Vec<u8>,
                ) -> Option<Vec<u8>> {
                    math::open(aead(with), &key, &nonce, &extra, sealed)
                }

                fn is_signed(
                    &mut self,
                    kind: crypto::Signature,
                    digest: crypto::Digest,
                    public: Vec<u8>,
                    message: Vec<u8>,
                    signature: Vec<u8>,
                ) -> bool {
                    use egress_crypto::{Digest, Signature};
                    let kind = match kind {
                        crypto::Signature::EcdsaP256 => Signature::EcdsaP256,
                        crypto::Signature::EcdsaP384 => Signature::EcdsaP384,
                        crypto::Signature::Ed25519 => Signature::Ed25519,
                        crypto::Signature::RsaPkcs1 => Signature::RsaPkcs1,
                        crypto::Signature::RsaPss => Signature::RsaPss,
                    };
                    let digest = match digest {
                        crypto::Digest::Sha256 => Digest::Sha256,
                        crypto::Digest::Sha384 => Digest::Sha384,
                        crypto::Digest::Sha512 => Digest::Sha512,
                    };
                    math::is_signed(kind, digest, &public, &message, &signature)
                }
            }
        };
    };
}
use host;
