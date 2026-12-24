//! Whom egress's TLS trusts ([`roots`]), and whether they signed something
//! ([`signatures`]): joined with the Squire package around it (`rust
//! "certificates"` in package.sqd) as `squire:certificates`
//! (`system/certificates.sq`).
//!
//! All else of TLS is in Squire (`lib/tls`, `lib/x509`, `lib/crypto`).

pub mod roots;
pub mod signatures;

wit_bindgen::generate!({
    inline: "
        package squire:egress-certificates;

        world joined {
          export squire:certificates/signatures@0.1.0;
          export squire:certificates/roots@0.1.0;
        }
    ",
    path: ["../../../wit/gen/squire-certificates.wit"],
    world: "squire:egress-certificates/joined",
    generate_all,
});

pub use exports::squire::certificates::roots::Authority;
pub use exports::squire::certificates::signatures::{Digest, Signature};

struct Joined;

impl exports::squire::certificates::signatures::Guest for Joined {
    fn is_signed(
        kind: Signature,
        digest: Digest,
        public: Vec<u8>,
        message: Vec<u8>,
        signature: Vec<u8>,
    ) -> bool {
        signatures::is_signed(kind, digest, &public, &message, &signature)
    }
}

impl exports::squire::certificates::roots::Guest for Joined {
    fn named(subject: Vec<u8>) -> Vec<Authority> {
        roots::named(&subject)
    }
}

export!(Joined);

#[cfg(test)]
mod tests;
