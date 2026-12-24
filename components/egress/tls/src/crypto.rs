//! A rustls crypto provider from RustCrypto's pure-Rust crates, so that
//! egress builds for WebAssembly with no C compiler (`ring` and `aws-lc-rs`
//! need one). It follows `rustls-rustcrypto`, trimmed to what a TLS 1.3
//! client needs:
//!
//! - Cipher suites: ChaCha20-Poly1305 first (fast and constant time in
//!   software, with no AES instructions to lean on), then AES-GCM.
//! - Key exchange: X25519, then P-256.
//! - Signatures it checks, on certificates and handshakes: ECDSA on P-256
//!   and P-384, Ed25519, and RSA (PKCS #1 v1.5 and PSS, 2048 to 8192 bits).
//!
//! Randomness comes from the caller ([`provider`]): the entropy driver,
//! through egress's import. Nothing here reaches for an operating system's
//! random numbers (there is none to reach).

use aead::{AeadInOut, Buffer, KeyInit};
use rustls::crypto::cipher::{
    self, AeadKey, BorrowedPayload, InboundOpaqueMessage, InboundPlainMessage, Iv, MessageDecrypter,
    MessageEncrypter, OutboundOpaqueMessage, OutboundPlainMessage, PrefixedPayload, Tls13AeadAlgorithm,
    UnsupportedOperationError,
};
use rustls::crypto::{
    self, ActiveKeyExchange, CipherSuiteCommon, CryptoProvider, GetRandomFailed, KeyProvider, SecureRandom,
    SharedSecret, SupportedKxGroup, WebPkiSupportedAlgorithms, hash, hmac,
};
use rustls::pki_types::{AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm, alg_id};
use rustls::{
    CipherSuite, ConnectionTrafficSecrets, ContentType, NamedGroup, ProtocolVersion, SignatureScheme,
    SupportedCipherSuite, Tls13CipherSuite,
};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::sync::Arc;

/// Where random bytes come from.
pub type Random = fn(&mut [u8]) -> Result<(), GetRandomFailed>;

/// The provider, with random bytes from `random`.
pub fn provider(random: Random) -> CryptoProvider {
    let entropy: &'static Entropy = Box::leak(Box::new(Entropy(random)));
    let x25519: &'static X25519 = Box::leak(Box::new(X25519(random)));
    let secp256r1: &'static Secp256r1 = Box::leak(Box::new(Secp256r1(random)));
    CryptoProvider {
        cipher_suites: vec![
            TLS13_CHACHA20_POLY1305_SHA256,
            TLS13_AES_128_GCM_SHA256,
            TLS13_AES_256_GCM_SHA384,
        ],
        kx_groups: vec![x25519, secp256r1],
        signature_verification_algorithms: ALGORITHMS,
        secure_random: entropy,
        key_provider: entropy,
    }
}

#[derive(Debug)]
struct Entropy(Random);

impl SecureRandom for Entropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
        (self.0)(bytes)
    }
}

/// A client without certificates of its own has no keys to load.
impl KeyProvider for Entropy {
    fn load_private_key(
        &self,
        _: rustls::pki_types::PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn rustls::sign::SigningKey>, rustls::Error> {
        Err(rustls::Error::General("egress has no keys of its own".into()))
    }
}

// Hashes and HMAC.

macro_rules! hash {
    ($name:ident, $context:ident, $hmac:ident, $hmac_key:ident, $ty:ty, $algorithm:expr) => {
        struct $name;

        impl hash::Hash for $name {
            fn start(&self) -> Box<dyn hash::Context> {
                Box::new($context(<$ty>::new()))
            }

            fn hash(&self, data: &[u8]) -> hash::Output {
                hash::Output::new(&<$ty>::digest(data)[..])
            }

            fn output_len(&self) -> usize {
                <$ty as Digest>::output_size()
            }

            fn algorithm(&self) -> hash::HashAlgorithm {
                $algorithm
            }
        }

        struct $context($ty);

        impl hash::Context for $context {
            fn fork_finish(&self) -> hash::Output {
                hash::Output::new(&self.0.clone().finalize()[..])
            }

            fn fork(&self) -> Box<dyn hash::Context> {
                Box::new($context(self.0.clone()))
            }

            fn finish(self: Box<Self>) -> hash::Output {
                hash::Output::new(&self.0.finalize()[..])
            }

            fn update(&mut self, data: &[u8]) {
                self.0.update(data);
            }
        }

        struct $hmac;

        impl hmac::Hmac for $hmac {
            fn with_key(&self, key: &[u8]) -> Box<dyn hmac::Key> {
                Box::new($hmac_key(
                    <::hmac::Hmac<$ty> as ::hmac::KeyInit>::new_from_slice(key).expect("HMAC takes any key"),
                ))
            }

            fn hash_output_len(&self) -> usize {
                <$ty as Digest>::output_size()
            }
        }

        struct $hmac_key(::hmac::Hmac<$ty>);

        impl hmac::Key for $hmac_key {
            fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> hmac::Tag {
                use ::hmac::Mac;
                let mut mac = self.0.clone();
                mac.update(first);
                for part in middle {
                    mac.update(part);
                }
                mac.update(last);
                hmac::Tag::new(&mac.finalize().into_bytes()[..])
            }

            fn tag_len(&self) -> usize {
                <$ty as Digest>::output_size()
            }
        }
    };
}

hash!(
    Sha256Hash,
    Sha256Context,
    Sha256Hmac,
    Sha256HmacKey,
    Sha256,
    hash::HashAlgorithm::SHA256
);
hash!(
    Sha384Hash,
    Sha384Context,
    Sha384Hmac,
    Sha384HmacKey,
    Sha384,
    hash::HashAlgorithm::SHA384
);

// Cipher suites.

const TLS13_CHACHA20_POLY1305_SHA256: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        hash_provider: &Sha256Hash,
        confidentiality_limit: u64::MAX,
    },
    hkdf_provider: &crypto::tls13::HkdfUsingHmac(&Sha256Hmac),
    aead_alg: &Aead::<chacha20poly1305::ChaCha20Poly1305>::CHACHA20,
    quic: None,
});

const TLS13_AES_128_GCM_SHA256: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_128_GCM_SHA256,
        hash_provider: &Sha256Hash,
        // RFC 8446, section 5.5.
        confidentiality_limit: 1 << 24,
    },
    hkdf_provider: &crypto::tls13::HkdfUsingHmac(&Sha256Hmac),
    aead_alg: &Aead::<aes_gcm::Aes128Gcm>::AES_128_GCM,
    quic: None,
});

const TLS13_AES_256_GCM_SHA384: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_256_GCM_SHA384,
        hash_provider: &Sha384Hash,
        confidentiality_limit: 1 << 24,
    },
    hkdf_provider: &crypto::tls13::HkdfUsingHmac(&Sha384Hmac),
    aead_alg: &Aead::<aes_gcm::Aes256Gcm>::AES_256_GCM,
    quic: None,
});

/// An AEAD for TLS 1.3 records: its key length, and how rustls names its
/// secrets.
struct Aead<A> {
    key_len: usize,
    secrets: fn(AeadKey, Iv) -> ConnectionTrafficSecrets,
    _aead: core::marker::PhantomData<fn() -> A>,
}

impl Aead<chacha20poly1305::ChaCha20Poly1305> {
    const CHACHA20: Self = Aead {
        key_len: 32,
        secrets: |key, iv| ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv },
        _aead: core::marker::PhantomData,
    };
}

impl Aead<aes_gcm::Aes128Gcm> {
    const AES_128_GCM: Self = Aead {
        key_len: 16,
        secrets: |key, iv| ConnectionTrafficSecrets::Aes128Gcm { key, iv },
        _aead: core::marker::PhantomData,
    };
}

impl Aead<aes_gcm::Aes256Gcm> {
    const AES_256_GCM: Self = Aead {
        key_len: 32,
        secrets: |key, iv| ConnectionTrafficSecrets::Aes256Gcm { key, iv },
        _aead: core::marker::PhantomData,
    };
}

/// The tag every record carries: 16 bytes for all three AEADs.
const TAG_LEN: usize = 16;

impl<A> Tls13AeadAlgorithm for Aead<A>
where
    A: AeadInOut + KeyInit + Send + Sync + 'static,
{
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        Box::new(Record(
            A::new_from_slice(key.as_ref()).expect("the key length is right"),
            iv,
        ))
    }

    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        Box::new(Record(
            A::new_from_slice(key.as_ref()).expect("the key length is right"),
            iv,
        ))
    }

    fn key_len(&self) -> usize {
        self.key_len
    }

    fn extract_keys(
        &self,
        key: AeadKey,
        iv: Iv,
    ) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok((self.secrets)(key, iv))
    }
}

/// One direction's record protection.
struct Record<A>(A, Iv);

impl<A: AeadInOut + Send + Sync> MessageEncrypter for Record<A> {
    fn encrypt(
        &mut self,
        m: OutboundPlainMessage<'_>,
        seq: u64,
    ) -> Result<OutboundOpaqueMessage, rustls::Error> {
        let total_len = self.encrypted_payload_len(m.payload.len());
        let mut payload = PrefixedPayload::with_capacity(total_len);
        payload.extend_from_chunks(&m.payload);
        payload.extend_from_slice(&m.typ.to_array());
        let nonce = nonce::<A>(&self.1, seq);
        let aad = cipher::make_tls13_aad(total_len);
        self.0
            .encrypt_in_place(&nonce, &aad, &mut Encrypting(&mut payload))
            .map_err(|_| rustls::Error::EncryptError)?;
        Ok(OutboundOpaqueMessage::new(
            ContentType::ApplicationData,
            ProtocolVersion::TLSv1_2,
            payload,
        ))
    }

    fn encrypted_payload_len(&self, payload_len: usize) -> usize {
        payload_len + 1 + TAG_LEN
    }
}

impl<A: AeadInOut + Send + Sync> MessageDecrypter for Record<A> {
    fn decrypt<'a>(
        &mut self,
        mut m: InboundOpaqueMessage<'a>,
        seq: u64,
    ) -> Result<InboundPlainMessage<'a>, rustls::Error> {
        let payload = &mut m.payload;
        let nonce = nonce::<A>(&self.1, seq);
        let aad = cipher::make_tls13_aad(payload.len());
        self.0
            .decrypt_in_place(&nonce, &aad, &mut Decrypting(payload))
            .map_err(|_| rustls::Error::DecryptError)?;
        m.into_tls13_unpadded_message()
    }
}

/// The nonce for record `seq` (RFC 8446, section 5.3).
fn nonce<A: AeadInOut>(iv: &Iv, seq: u64) -> aead::Nonce<A> {
    let nonce = cipher::Nonce::new(iv, seq).0;
    aead::Nonce::<A>::try_from(&nonce[..]).expect("all three AEADs take 12-byte nonces")
}

/// rustls's buffers as the `aead` crate's.
struct Encrypting<'a>(&'a mut PrefixedPayload);

impl AsRef<[u8]> for Encrypting<'_> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl AsMut<[u8]> for Encrypting<'_> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.0.as_mut()
    }
}

impl Buffer for Encrypting<'_> {
    fn extend_from_slice(&mut self, other: &[u8]) -> aead::Result<()> {
        self.0.extend_from_slice(other);
        Ok(())
    }

    fn truncate(&mut self, len: usize) {
        self.0.truncate(len)
    }
}

struct Decrypting<'a, 'p>(&'a mut BorrowedPayload<'p>);

impl AsRef<[u8]> for Decrypting<'_, '_> {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
}

impl AsMut<[u8]> for Decrypting<'_, '_> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.0
    }
}

impl Buffer for Decrypting<'_, '_> {
    fn extend_from_slice(&mut self, _: &[u8]) -> aead::Result<()> {
        // Decrypting only ever shortens the buffer (by the tag).
        Err(aead::Error)
    }

    fn truncate(&mut self, len: usize) {
        self.0.truncate(len)
    }
}

// Key exchange.

/// A key's worth of random bytes from `random`.
fn key_bytes<const N: usize>(random: Random) -> Result<[u8; N], rustls::Error> {
    let mut bytes = [0; N];
    random(&mut bytes)?;
    Ok(bytes)
}

/// X25519, with random keys from its source.
#[derive(Debug)]
struct X25519(Random);

struct X25519Exchange {
    secret: x25519_dalek::StaticSecret,
    public: x25519_dalek::PublicKey,
}

impl SupportedKxGroup for X25519 {
    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }

    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let secret = x25519_dalek::StaticSecret::from(key_bytes::<32>(self.0)?);
        let public = x25519_dalek::PublicKey::from(&secret);
        Ok(Box::new(X25519Exchange { secret, public }))
    }
}

impl ActiveKeyExchange for X25519Exchange {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        let peer: [u8; 32] = peer
            .try_into()
            .map_err(|_| rustls::PeerMisbehaved::InvalidKeyShare)?;
        let shared = self.secret.diffie_hellman(&peer.into());
        // A low-order point gives all zeros (RFC 8446, section 7.4.2).
        if !shared.was_contributory() {
            return Err(rustls::PeerMisbehaved::InvalidKeyShare.into());
        }
        Ok(SharedSecret::from(&shared.as_bytes()[..]))
    }

    fn pub_key(&self) -> &[u8] {
        self.public.as_bytes()
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

/// P-256, with random keys from its source.
#[derive(Debug)]
struct Secp256r1(Random);

struct Secp256r1Exchange {
    secret: p256::SecretKey,
    public: Box<[u8]>,
}

impl SupportedKxGroup for Secp256r1 {
    fn name(&self) -> NamedGroup {
        NamedGroup::secp256r1
    }

    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        // A scalar of 0 or past the group's order is no key: draw again
        // (a chance of about 2^-32 for P-256).
        let secret = loop {
            if let Ok(secret) = p256::SecretKey::from_slice(&key_bytes::<32>(self.0)?) {
                break secret;
            }
        };
        let public = secret.public_key().to_sec1_bytes();
        Ok(Box::new(Secp256r1Exchange { secret, public }))
    }
}

impl ActiveKeyExchange for Secp256r1Exchange {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        let peer =
            p256::PublicKey::from_sec1_bytes(peer).map_err(|_| rustls::PeerMisbehaved::InvalidKeyShare)?;
        let shared = p256::ecdh::diffie_hellman(self.secret.to_nonzero_scalar(), peer.as_affine());
        Ok(SharedSecret::from(&shared.raw_secret_bytes()[..]))
    }

    fn pub_key(&self) -> &[u8] {
        &self.public
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::secp256r1
    }
}

// Signatures.

static ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        ECDSA_P256_SHA256,
        ECDSA_P256_SHA384,
        ECDSA_P384_SHA256,
        ECDSA_P384_SHA384,
        ED25519,
        RSA_PKCS1_SHA256,
        RSA_PKCS1_SHA384,
        RSA_PKCS1_SHA512,
        RSA_PSS_SHA256,
        RSA_PSS_SHA384,
        RSA_PSS_SHA512,
    ],
    mapping: &[
        (
            SignatureScheme::ECDSA_NISTP384_SHA384,
            &[ECDSA_P384_SHA384, ECDSA_P256_SHA384],
        ),
        (
            SignatureScheme::ECDSA_NISTP256_SHA256,
            &[ECDSA_P256_SHA256, ECDSA_P384_SHA256],
        ),
        (SignatureScheme::ED25519, &[ED25519]),
        (SignatureScheme::RSA_PSS_SHA512, &[RSA_PSS_SHA512]),
        (SignatureScheme::RSA_PSS_SHA384, &[RSA_PSS_SHA384]),
        (SignatureScheme::RSA_PSS_SHA256, &[RSA_PSS_SHA256]),
        (SignatureScheme::RSA_PKCS1_SHA512, &[RSA_PKCS1_SHA512]),
        (SignatureScheme::RSA_PKCS1_SHA384, &[RSA_PKCS1_SHA384]),
        (SignatureScheme::RSA_PKCS1_SHA256, &[RSA_PKCS1_SHA256]),
    ],
};

/// Check a signature on a message with a public key (encoded as in a
/// certificate): `Some` if it holds.
type Check = fn(public_key: &[u8], message: &[u8], signature: &[u8]) -> Option<()>;

/// A signature check: the algorithms it is for, and the check.
#[derive(Debug)]
struct Verify {
    public_key: AlgorithmIdentifier,
    signature: AlgorithmIdentifier,
    verify: Check,
}

impl SignatureVerificationAlgorithm for Verify {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        self.public_key
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.signature
    }

    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        (self.verify)(public_key, message, signature).ok_or(InvalidSignature)
    }
}

macro_rules! ecdsa {
    ($name:ident, $curve_id:expr, $hash_id:expr, $curve:ident, $hash:ty) => {
        const $name: &dyn SignatureVerificationAlgorithm = &Verify {
            public_key: $curve_id,
            signature: $hash_id,
            verify: |public_key, message, signature| {
                use signature::hazmat::PrehashVerifier;
                let signature = $curve::ecdsa::DerSignature::from_bytes(signature).ok()?;
                let key = $curve::ecdsa::VerifyingKey::from_sec1_bytes(public_key).ok()?;
                key.verify_prehash(&<$hash>::digest(message), &signature)
                    .ok()
            },
        };
    };
}

ecdsa!(
    ECDSA_P256_SHA256,
    alg_id::ECDSA_P256,
    alg_id::ECDSA_SHA256,
    p256,
    Sha256
);
ecdsa!(
    ECDSA_P256_SHA384,
    alg_id::ECDSA_P256,
    alg_id::ECDSA_SHA384,
    p256,
    Sha384
);
ecdsa!(
    ECDSA_P384_SHA256,
    alg_id::ECDSA_P384,
    alg_id::ECDSA_SHA256,
    p384,
    Sha256
);
ecdsa!(
    ECDSA_P384_SHA384,
    alg_id::ECDSA_P384,
    alg_id::ECDSA_SHA384,
    p384,
    Sha384
);

const ED25519: &dyn SignatureVerificationAlgorithm = &Verify {
    public_key: alg_id::ED25519,
    signature: alg_id::ED25519,
    verify: |public_key, message, signature| {
        let key = ed25519_dalek::VerifyingKey::from_bytes(public_key.try_into().ok()?).ok()?;
        let signature = ed25519_dalek::Signature::from_slice(signature).ok()?;
        key.verify_strict(message, &signature).ok()
    },
};

/// RSA keys outside these sizes are refused: smaller ones are weak, and
/// bigger ones take long to check (a way to keep egress busy).
const RSA_BITS: core::ops::RangeInclusive<usize> = 2048..=8192;

/// The RSA public key in `der` (PKCS #1), if it is a size egress accepts.
fn rsa_key(der: &[u8]) -> Option<rsa::PublicKey> {
    use rsa::pkcs1::DecodeRsaPublicKey;
    use rsa::traits::PublicKeyParts;
    let key = rsa::PublicKey::from_pkcs1_der(der).ok()?;
    RSA_BITS.contains(&(key.size() * 8)).then_some(key)
}

macro_rules! rsa {
    ($name:ident, $id:expr, $scheme:ident, $hash:ty) => {
        const $name: &dyn SignatureVerificationAlgorithm = &Verify {
            public_key: alg_id::RSA_ENCRYPTION,
            signature: $id,
            verify: |public_key, message, signature| {
                use signature::Verifier;
                let key = rsa::$scheme::VerifyingKey::<$hash>::new(rsa_key(public_key)?);
                let signature = rsa::$scheme::Signature::try_from(signature).ok()?;
                key.verify(message, &signature).ok()
            },
        };
    };
}

rsa!(RSA_PKCS1_SHA256, alg_id::RSA_PKCS1_SHA256, pkcs1v15, Sha256);
rsa!(RSA_PKCS1_SHA384, alg_id::RSA_PKCS1_SHA384, pkcs1v15, Sha384);
rsa!(RSA_PKCS1_SHA512, alg_id::RSA_PKCS1_SHA512, pkcs1v15, Sha512);
rsa!(RSA_PSS_SHA256, alg_id::RSA_PSS_SHA256, pss, Sha256);
rsa!(RSA_PSS_SHA384, alg_id::RSA_PSS_SHA384, pss, Sha384);
rsa!(RSA_PSS_SHA512, alg_id::RSA_PSS_SHA512, pss, Sha512);
