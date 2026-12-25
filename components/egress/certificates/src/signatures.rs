//! Signatures, from RustCrypto's pure-Rust crates, so that egress builds for
//! WebAssembly with no C compiler.

use crate::{Digest, Signature};
use sha2::{Sha256, Sha384, Sha512};

/// Whether `signature` is one of `message`, by the holder of the key `public`.
pub fn is_signed(kind: Signature, digest: Digest, public: &[u8], message: &[u8], signature: &[u8]) -> bool {
    match digest {
        Digest::Sha256 => check::<Sha256>(kind, public, message, signature),
        Digest::Sha384 => check::<Sha384>(kind, public, message, signature),
        Digest::Sha512 => check::<Sha512>(kind, public, message, signature),
    }
    .is_some()
}

/// `Some` if it holds.
fn check<D>(kind: Signature, public: &[u8], message: &[u8], signature: &[u8]) -> Option<()>
where
    D: sha2::Digest + rsa::pkcs8::AssociatedOid + sha2::digest::FixedOutputReset,
{
    use signature::{Verifier, hazmat::PrehashVerifier};
    match kind {
        Signature::EcdsaP256 => p256::ecdsa::VerifyingKey::from_sec1_bytes(public)
            .ok()?
            .verify_prehash(
                &D::digest(message),
                &p256::ecdsa::DerSignature::from_bytes(signature).ok()?,
            )
            .ok(),
        Signature::EcdsaP384 => p384::ecdsa::VerifyingKey::from_sec1_bytes(public)
            .ok()?
            .verify_prehash(
                &D::digest(message),
                &p384::ecdsa::DerSignature::from_bytes(signature).ok()?,
            )
            .ok(),
        // It does its own hashing.
        Signature::Ed25519 => ed25519_dalek::VerifyingKey::from_bytes(public.try_into().ok()?)
            .ok()?
            .verify_strict(message, &ed25519_dalek::Signature::from_slice(signature).ok()?)
            .ok(),
        Signature::RsaPkcs1 => rsa::pkcs1v15::VerifyingKey::<D>::new(rsa_key(public)?)
            .verify(message, &rsa::pkcs1v15::Signature::try_from(signature).ok()?)
            .ok(),
        Signature::RsaPss => rsa::pss::VerifyingKey::<D>::new(rsa_key(public)?)
            .verify(message, &rsa::pss::Signature::try_from(signature).ok()?)
            .ok(),
    }
}

/// RSA keys outside these sizes are refused: smaller ones are weak, and
/// bigger ones take long to check (a way to keep egress busy).
const RSA_BITS: core::ops::RangeInclusive<usize> = 2048..=8192;

/// The RSA public key in `der` (PKCS #1), if it is a size egress accepts.
pub(crate) fn rsa_key(der: &[u8]) -> Option<rsa::PublicKey> {
    use rsa::pkcs1::DecodeRsaPublicKey;
    use rsa::traits::PublicKeyParts;
    let key = rsa::PublicKey::from_pkcs1_der(der).ok()?;
    RSA_BITS.contains(&(key.size() * 8)).then_some(key)
}
