//! Ciphers, shared secrets and signatures, from RustCrypto's pure-Rust crates,
//! so that egress builds for WebAssembly with no C compiler.
//!
//! Every function is math only: what it is given in, what it finds out.

use crate::{Aead, Curve, Digest, Signature};
use aead::{AeadInOut, KeyInit, Nonce, Tag, array::typenum::Unsigned};
use aes_gcm::{Aes128Gcm, Aes256Gcm};
use chacha20poly1305::ChaCha20Poly1305;
use sha2::{Sha256, Sha384, Sha512};

/// The public key of `secret`, if that is a key.
pub fn public_key(curve: Curve, secret: &[u8]) -> Option<Vec<u8>> {
    let secret = <[u8; 32]>::try_from(secret).ok()?;
    match curve {
        Curve::X25519 => {
            let secret = x25519_dalek::StaticSecret::from(secret);
            Some(x25519_dalek::PublicKey::from(&secret).as_bytes().to_vec())
        }
        // A number of 0, or past the group's order, is no key.
        Curve::P256 => {
            let secret = p256::SecretKey::from_slice(&secret).ok()?;
            Some(secret.public_key().to_sec1_bytes().into_vec())
        }
    }
}

/// What the holder of `secret` shares with that of the key `public`.
pub fn shared_secret(curve: Curve, secret: &[u8], public: &[u8]) -> Option<Vec<u8>> {
    let secret = <[u8; 32]>::try_from(secret).ok()?;
    match curve {
        Curve::X25519 => {
            let secret = x25519_dalek::StaticSecret::from(secret);
            let shared = secret.diffie_hellman(&<[u8; 32]>::try_from(public).ok()?.into());
            // A point of low order gives all zeros (RFC 8446, section 7.4.2).
            shared.was_contributory().then(|| shared.as_bytes().to_vec())
        }
        Curve::P256 => {
            // TLS 1.3 has only points that are not compressed.
            if public.first() != Some(&4) {
                return None;
            }
            let secret = p256::SecretKey::from_slice(&secret).ok()?;
            let public = p256::PublicKey::from_sec1_bytes(public).ok()?;
            let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), public.as_affine());
            Some(shared.raw_secret_bytes().to_vec())
        }
    }
}

/// `data` encrypted, and its tag, which is also over `extra`.
pub fn seal(aead: Aead, key: &[u8], nonce: &[u8], extra: &[u8], data: Vec<u8>) -> Option<Vec<u8>> {
    match aead {
        Aead::Chacha20Poly1305 => seal_with::<ChaCha20Poly1305>(key, nonce, extra, data),
        Aead::Aes128Gcm => seal_with::<Aes128Gcm>(key, nonce, extra, data),
        Aead::Aes256Gcm => seal_with::<Aes256Gcm>(key, nonce, extra, data),
    }
}

fn seal_with<A: AeadInOut + KeyInit>(
    key: &[u8],
    nonce: &[u8],
    extra: &[u8],
    mut data: Vec<u8>,
) -> Option<Vec<u8>> {
    let cipher = A::new_from_slice(key).ok()?;
    let nonce = Nonce::<A>::try_from(nonce).ok()?;
    let tag = cipher
        .encrypt_inout_detached(&nonce, extra, data.as_mut_slice().into())
        .ok()?;
    data.extend_from_slice(&tag);
    Some(data)
}

/// The data of what [`seal`] gave.
pub fn open(aead: Aead, key: &[u8], nonce: &[u8], extra: &[u8], sealed: Vec<u8>) -> Option<Vec<u8>> {
    match aead {
        Aead::Chacha20Poly1305 => open_with::<ChaCha20Poly1305>(key, nonce, extra, sealed),
        Aead::Aes128Gcm => open_with::<Aes128Gcm>(key, nonce, extra, sealed),
        Aead::Aes256Gcm => open_with::<Aes256Gcm>(key, nonce, extra, sealed),
    }
}

fn open_with<A: AeadInOut + KeyInit>(
    key: &[u8],
    nonce: &[u8],
    extra: &[u8],
    mut sealed: Vec<u8>,
) -> Option<Vec<u8>> {
    let cipher = A::new_from_slice(key).ok()?;
    let nonce = Nonce::<A>::try_from(nonce).ok()?;
    let tag = sealed.split_off(sealed.len().checked_sub(A::TagSize::USIZE)?);
    let tag = Tag::<A>::try_from(&tag[..]).ok()?;
    cipher
        .decrypt_inout_detached(&nonce, extra, sealed.as_mut_slice().into(), &tag)
        .ok()?;
    Some(sealed)
}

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
