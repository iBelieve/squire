//! The cryptography, on keys and signatures that OpenSSL made
//! (`src/testdata`), and examples from RFCs. More of it runs in
//! `crates/tls-tests`.

use crate::math::{is_signed, open, public_key, seal, shared_secret};
use crate::{Aead, Curve, Digest, Signature, roots};

fn hex(text: &str) -> Vec<u8> {
    let digits = text.as_bytes().chunks(2);
    digits
        .map(|two| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn both_sides_share_a_secret() {
    // RFC 7748, section 6.1.
    let alice = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let bob = hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
    let shared = hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    let key = public_key(Curve::X25519, &alice).unwrap();
    assert_eq!(
        key,
        hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
    );
    assert_eq!(shared_secret(Curve::X25519, &bob, &key), Some(shared));
    let (one, other) = (
        public_key(Curve::P256, &alice).unwrap(),
        public_key(Curve::P256, &bob).unwrap(),
    );
    assert_eq!((one.len(), one[0]), (65, 4));
    let shared = shared_secret(Curve::P256, &alice, &other).unwrap();
    assert_eq!(shared_secret(Curve::P256, &bob, &one), Some(shared));
}

#[test]
fn bad_keys_share_nothing() {
    let secret = [1; 32];
    // Of the wrong size, and points of low order: all zeros is what they give.
    for key in [vec![9; 31], vec![0; 32], [&[1][..], &[0; 31]].concat()] {
        assert_eq!(shared_secret(Curve::X25519, &secret, &key), None);
    }
    // No points of the curve, a compressed one, and the one at infinity.
    let mut key = public_key(Curve::P256, &secret).unwrap();
    let compressed = [&[2 + (key[64] & 1)][..], &key[1..33]].concat();
    key[64] ^= 1;
    for key in [key, compressed, vec![0], vec![]] {
        assert_eq!(shared_secret(Curve::P256, &secret, &key), None);
    }
    for secret in [&[0; 32][..], &[0xff; 32], &[1; 31]] {
        assert_eq!(public_key(Curve::P256, secret), None);
    }
    assert_eq!(public_key(Curve::X25519, &[1; 31]), None);
}

#[test]
fn what_is_sealed_opens_only_as_it_was() {
    // RFC 8439, section 2.8.2, by its tag.
    let text = b"Ladies and Gentlemen of the class of '99: If I could offer you \
                 only one tip for the future, sunscreen would be it.";
    let key: Vec<u8> = (0x80..0xa0).collect();
    let nonce = hex("070000004041424344454647");
    let extra = hex("50515253c0c1c2c3c4c5c6c7");
    let sealed = seal(Aead::Chacha20Poly1305, &key, &nonce, &extra, text.to_vec()).unwrap();
    assert!(sealed.ends_with(&hex("1ae10b594f09e26a7e902ecbd0600691")));
    // AES-GCM's own test cases 2 and 14: 16 zeros under a key of zeros.
    let zeros = |aead, size| seal(aead, &vec![0; size], &[0; 12], b"", vec![0; 16]).unwrap();
    assert_eq!(
        zeros(Aead::Aes128Gcm, 16),
        hex("0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf")
    );
    assert_eq!(
        zeros(Aead::Aes256Gcm, 32),
        hex("cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919")
    );
    for (aead, size) in [
        (Aead::Chacha20Poly1305, 32),
        (Aead::Aes128Gcm, 16),
        (Aead::Aes256Gcm, 32),
    ] {
        let key = vec![7; size];
        let sealed = seal(aead, &key, &nonce, &extra, text.to_vec()).unwrap();
        assert_eq!(sealed.len(), text.len() + 16);
        let opened = |sealed: &[u8], extra: &[u8]| open(aead, &key, &nonce, extra, sealed.to_vec());
        assert_eq!(opened(&sealed, &extra).unwrap(), text);
        assert_eq!(opened(&sealed, b""), None);
        assert_eq!(opened(&sealed[1..], &extra), None);
        assert_eq!(opened(&sealed[..15], &extra), None);
        for at in [0, text.len(), sealed.len() - 1] {
            let mut changed = sealed.clone();
            changed[at] ^= 1;
            assert_eq!(opened(&changed, &extra), None);
        }
        assert_eq!(seal(aead, &key[1..], &nonce, &extra, vec![]), None);
        assert_eq!(seal(aead, &key, &nonce[1..], &extra, vec![]), None);
    }
}

#[test]
fn signatures_check_out_and_tampered_ones_do_not() {
    let message: &[u8] = include_bytes!("testdata/message");
    let cases = [
        (
            Signature::Ed25519,
            Digest::Sha512,
            &include_bytes!("testdata/ed25519.pub")[..],
            &include_bytes!("testdata/ed25519.sig")[..],
        ),
        (
            Signature::EcdsaP384,
            Digest::Sha384,
            include_bytes!("testdata/p384.pub"),
            include_bytes!("testdata/p384-sha384.sig"),
        ),
        (
            Signature::RsaPss,
            Digest::Sha256,
            include_bytes!("testdata/rsa.pub"),
            include_bytes!("testdata/rsa-pss-sha256.sig"),
        ),
    ];
    for (kind, digest, key, signature) in cases {
        assert!(is_signed(kind, digest, key, message, signature), "{kind:?}");
        let mut tampered = message.to_vec();
        tampered[0] ^= 1;
        assert!(!is_signed(kind, digest, key, &tampered, signature));
        assert!(!is_signed(kind, digest, key, message, &signature[1..]));
        assert!(!is_signed(kind, digest, &key[1..], message, signature));
    }
    let (_, _, key, signature) = cases[2];
    // The other padding, and another hash.
    assert!(!is_signed(
        Signature::RsaPkcs1,
        Digest::Sha256,
        key,
        message,
        signature
    ));
    assert!(!is_signed(
        Signature::RsaPss,
        Digest::Sha384,
        key,
        message,
        signature
    ));
}

#[test]
fn short_rsa_keys_are_refused() {
    // A made-up key in DER with this many bytes: only its size matters.
    let key = |size: usize| {
        let mut number = vec![0xc5; size];
        number.insert(0, 0);
        let mut body = vec![2, 0x82, (number.len() >> 8) as u8, number.len() as u8];
        body.extend(number);
        body.extend([2, 3, 1, 0, 1]);
        let mut der = vec![0x30, 0x82, (body.len() >> 8) as u8, body.len() as u8];
        der.extend(body);
        der
    };
    let is_taken = |size| crate::math::rsa_key(&key(size)).is_some();
    assert_eq!(
        [128, 255, 256, 1024, 1025].map(is_taken),
        [false, false, true, true, false]
    );
}

#[test]
fn mozilla_s_roots_are_found_by_name() {
    let one = &webpki_roots::TLS_SERVER_ROOTS[0];
    let found = roots::named(&one.subject);
    assert!(
        found
            .iter()
            .any(|root| root.key == one.subject_public_key_info.as_ref())
    );
    assert!(found.iter().all(|root| root.subject == one.subject.as_ref()));
    assert!(roots::named(b"nobody").is_empty());
}
