//! The cryptography of egress's TLS ([`math`]) and the authorities it trusts
//! ([`roots`]), joined with the Squire package around it (`rust "crypto"` in
//! package.sqd) as `squire:crypto` (`system/crypto.sq`).
//!
//! All else of TLS is in Squire (`lib/tls`, `lib/x509`). These are here
//! because they have to take the same time whatever the keys are.

pub mod math;
pub mod roots;

wit_bindgen::generate!({
    inline: "
        package squire:egress-crypto;

        world joined {
          export squire:crypto/crypto@0.1.0;
          export squire:crypto/roots@0.1.0;
        }
    ",
    path: ["../../../wit/gen/squire-crypto.wit"],
    world: "squire:egress-crypto/joined",
    generate_all,
});

pub use exports::squire::crypto::crypto::{Aead, Curve, Digest, Signature};
pub use exports::squire::crypto::roots::Authority;

struct Joined;

impl exports::squire::crypto::crypto::Guest for Joined {
    fn public_key(curve: Curve, secret: Vec<u8>) -> Option<Vec<u8>> {
        math::public_key(curve, &secret)
    }

    fn shared_secret(curve: Curve, secret: Vec<u8>, public: Vec<u8>) -> Option<Vec<u8>> {
        math::shared_secret(curve, &secret, &public)
    }

    fn seal(aead: Aead, key: Vec<u8>, nonce: Vec<u8>, extra: Vec<u8>, data: Vec<u8>) -> Option<Vec<u8>> {
        math::seal(aead, &key, &nonce, &extra, data)
    }

    fn open(aead: Aead, key: Vec<u8>, nonce: Vec<u8>, extra: Vec<u8>, sealed: Vec<u8>) -> Option<Vec<u8>> {
        math::open(aead, &key, &nonce, &extra, sealed)
    }

    fn is_signed(
        kind: Signature,
        digest: Digest,
        public: Vec<u8>,
        message: Vec<u8>,
        signature: Vec<u8>,
    ) -> bool {
        math::is_signed(kind, digest, &public, &message, &signature)
    }
}

impl exports::squire::crypto::roots::Guest for Joined {
    fn named(subject: Vec<u8>) -> Vec<Authority> {
        roots::named(&subject)
    }
}

export!(Joined);

#[cfg(test)]
mod tests;
