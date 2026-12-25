//! Keys and signatures that OpenSSL made (`src/testdata`). More of this runs in
//! `crates/tls-tests`.

use crate::signatures::is_signed;
use crate::{Digest, Signature, roots};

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
    let is_taken = |size| crate::signatures::rsa_key(&key(size)).is_some();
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
