//! The TLS client and its crypto provider against a rustls server, in memory,
//! with test certificates (`src/testdata`: a root, an RSA key, that signed a
//! P-256 certificate for `squire.test`). The test key signs for the test
//! server here and nowhere else.

use crate::crypto;
use crate::session::{Session, config};
use rustls::crypto::{CryptoProvider, GetRandomFailed, KeyProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, alg_id};
use rustls::sign::{Signer, SigningKey};
use rustls::{RootCertStore, ServerConnection, SignatureAlgorithm, SignatureScheme};
use std::cell::Cell;
use std::io::{Read, Write};
use std::sync::Arc;

const ROOT: &[u8] = include_bytes!("testdata/root.der");
const CERT: &[u8] = include_bytes!("testdata/squire.test.der");
const KEY: &[u8] = include_bytes!("testdata/squire.test.key.der");

/// Not secure, and need not be: xorshift, for keys that live one test.
fn random(bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
    thread_local!(static STATE: Cell<u64> = const { Cell::new(0x9e37_79b9_7f4a_7c15) });
    for byte in bytes {
        *byte = STATE.with(|state| {
            let mut x = state.get();
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            state.set(x);
            x as u8
        });
    }
    Ok(())
}

/// When this was written: the test certificates are good for a century
/// from then.
const NOW: u64 = 1_798_000_000;

/// The test server's key: ECDSA on P-256.
#[derive(Debug)]
struct TestKey(p256::ecdsa::SigningKey);

impl SigningKey for TestKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| Box::new(TestSigner(self.0.clone())) as Box<dyn Signer>)
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

#[derive(Debug)]
struct TestSigner(p256::ecdsa::SigningKey);

impl Signer for TestSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        use p256::ecdsa::signature::Signer as _;
        let signature: p256::ecdsa::DerSignature = self.0.sign(message);
        Ok(signature.as_bytes().to_vec())
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}

#[derive(Debug)]
struct TestKeys;

impl KeyProvider for TestKeys {
    fn load_private_key(&self, key: PrivateKeyDer<'static>) -> Result<Arc<dyn SigningKey>, rustls::Error> {
        use p256::pkcs8::DecodePrivateKey;
        let key = p256::ecdsa::SigningKey::from_pkcs8_der(key.secret_der())
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        Ok(Arc::new(TestKey(key)))
    }
}

/// A server with the test certificate, with `provider`'s suites and
/// groups.
fn server(provider: CryptoProvider) -> ServerConnection {
    let provider = CryptoProvider {
        key_provider: &TestKeys,
        ..provider
    };
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(CERT)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec())),
        )
        .unwrap();
    ServerConnection::new(Arc::new(config)).unwrap()
}

/// A client and a server in memory. The server answers with "echo: " and
/// what it got, and ends TLS on "bye".
struct Both {
    client: Session,
    server: ServerConnection,
}

impl Both {
    /// Hand each side what the other sent, until neither has more to send.
    fn exchange(&mut self) -> Result<(), String> {
        loop {
            let sent = self.client.outgoing();
            let mut rest = &sent[..];
            let mut message = Vec::new();
            while !rest.is_empty() {
                self.server.read_tls(&mut rest).map_err(|e| e.to_string())?;
                self.server.process_new_packets().map_err(|e| e.to_string())?;
                let _ = self.server.reader().read_to_end(&mut message);
            }
            if message == b"bye" {
                self.server.send_close_notify();
            } else if !message.is_empty() {
                let reply = [b"echo: ", &message[..]].concat();
                self.server.writer().write_all(&reply).unwrap();
            }
            let mut answer = Vec::new();
            while self.server.wants_write() {
                self.server.write_tls(&mut answer).unwrap();
            }
            if sent.is_empty() && answer.is_empty() {
                return Ok(());
            }
            // In parts, as a network may bring it.
            for part in answer.chunks(1000) {
                self.client.take_in(part)?;
            }
        }
    }

    /// Send `message` and return what the server says.
    fn say(&mut self, message: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.client.write(message)?;
        self.exchange()?;
        Ok(self.client.read())
    }
}

fn roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ROOT)).unwrap();
    roots
}

/// Connect to `name` on `server`, trusting `roots` at time `now`.
fn connect(server: ServerConnection, name: &str, roots: RootCertStore, now: u64) -> Result<Both, String> {
    let client = Session::start(config(roots, now, random)?, name.to_string())?;
    let mut both = Both { client, server };
    assert!(!both.client.is_open());
    both.exchange()?;
    assert!(both.client.is_open());
    Ok(both)
}

#[test]
fn a_session_shakes_hands_carries_data_and_closes() {
    let mut both = connect(server(crypto::provider(random)), "squire.test", roots(), NOW).unwrap();
    assert_eq!(both.client.describe(), "TLS 1.3, TLS13_CHACHA20_POLY1305_SHA256");
    // The server's session tickets are nothing to read.
    assert_eq!(both.client.read().unwrap(), b"");
    assert_eq!(both.say(b"hello").unwrap().unwrap(), b"echo: hello");
    let echoed = both.say(&[b'x'; 40_000]).unwrap().unwrap();
    assert_eq!(echoed.iter().filter(|b| **b == b'x').count(), 40_000);
    // The server ends TLS: the end, then no more.
    assert_eq!(both.say(b"bye").unwrap(), None);
    assert_eq!(both.client.read(), None);
    // The client may still send, until it ends its side too.
    both.client.write(b"more").unwrap();
    both.client.close().unwrap();
    assert!(!both.client.outgoing().is_empty());
    both.client.close().unwrap();
    assert!(both.client.outgoing().is_empty());
    assert!(both.client.write(b"more").is_err());
}

#[test]
fn a_part_of_a_record_waits_for_the_rest() {
    let mut both = connect(server(crypto::provider(random)), "squire.test", roots(), NOW).unwrap();
    both.server.writer().write_all(b"hello").unwrap();
    let mut record = Vec::new();
    both.server.write_tls(&mut record).unwrap();
    let (first, rest) = record.split_at(10);
    both.client.take_in(first).unwrap();
    assert!(both.client.is_in_record());
    assert_eq!(both.client.read().unwrap(), b"");
    both.client.take_in(rest).unwrap();
    assert!(!both.client.is_in_record());
    assert_eq!(both.client.read().unwrap(), b"hello");
}

#[test]
fn every_suite_and_group_works() {
    let all = crypto::provider(random);
    for suite in &all.cipher_suites {
        for group in &all.kx_groups {
            let provider = CryptoProvider {
                cipher_suites: vec![*suite],
                kx_groups: vec![*group],
                ..crypto::provider(random)
            };
            let mut both = connect(server(provider), "squire.test", roots(), NOW)
                .unwrap_or_else(|e| panic!("{:?} with {:?}: {e}", suite.suite(), group.name()));
            assert_eq!(both.client.describe(), format!("TLS 1.3, {:?}", suite.suite()));
            assert_eq!(both.say(b"hi").unwrap().unwrap(), b"echo: hi");
        }
    }
}

#[test]
fn a_server_must_prove_who_it_is() {
    let error = |name: &str, roots, now| {
        connect(server(crypto::provider(random)), name, roots, now)
            .err()
            .unwrap()
    };
    // Not from a root that is trusted.
    let errors = [
        error("squire.test", crate::mozilla(), NOW),
        error("other.test", roots(), NOW),
        error("squire.test", roots(), NOW - 86_400 * 30),
        error("squire.test", roots(), NOW + 86_400 * 365 * 101),
    ];
    assert_eq!(
        errors,
        [
            "invalid peer certificate: not from a root egress trusts",
            "invalid peer certificate: not for this host",
            "invalid peer certificate: not valid yet (is the clock right?)",
            "invalid peer certificate: expired",
        ]
    );
}

/// The signature algorithm for these algorithm IDs.
fn verify(
    public_key: rustls::pki_types::AlgorithmIdentifier,
    signature: rustls::pki_types::AlgorithmIdentifier,
) -> &'static dyn rustls::pki_types::SignatureVerificationAlgorithm {
    *crypto::provider(random)
        .signature_verification_algorithms
        .all
        .iter()
        .find(|a| a.public_key_alg_id() == public_key && a.signature_alg_id() == signature)
        .unwrap()
}

#[test]
fn signatures_check_out_and_tampered_ones_do_not() {
    let message: &[u8] = include_bytes!("testdata/message");
    let cases = [
        (
            verify(alg_id::ED25519, alg_id::ED25519),
            &include_bytes!("testdata/ed25519.pub")[..],
            &include_bytes!("testdata/ed25519.sig")[..],
        ),
        (
            verify(alg_id::ECDSA_P384, alg_id::ECDSA_SHA384),
            include_bytes!("testdata/p384.pub"),
            include_bytes!("testdata/p384-sha384.sig"),
        ),
        (
            verify(alg_id::RSA_ENCRYPTION, alg_id::RSA_PSS_SHA256),
            include_bytes!("testdata/rsa.pub"),
            include_bytes!("testdata/rsa-pss-sha256.sig"),
        ),
    ];
    for (algorithm, key, signature) in cases {
        algorithm.verify_signature(key, message, signature).unwrap();
        let mut tampered = message.to_vec();
        tampered[0] ^= 1;
        assert!(algorithm.verify_signature(key, &tampered, signature).is_err());
    }
}

#[test]
fn random_bytes_are_given_out_once() {
    crate::add_random(&[0, 1]);
    crate::add_random(&[2, 3, 4, 5, 6, 7]);
    let mut taken = [0; 5];
    crate::random(&mut taken).unwrap();
    assert_eq!(taken, [3, 4, 5, 6, 7]);
    assert!(crate::random(&mut taken).is_err());
    crate::random(&mut taken[..3]).unwrap();
    assert_eq!(taken[..3], [0, 1, 2]);
    crate::add_random(&[1; crate::MAX_RANDOM + 1]);
    crate::random(&mut [0; crate::MAX_RANDOM]).unwrap();
    assert!(crate::random(&mut [0]).is_err());
}

#[test]
fn a_server_that_ends_tls_at_once_is_an_error() {
    let mut client = Session::start(config(roots(), NOW, random).unwrap(), "squire.test".into()).unwrap();
    let mut server = server(crypto::provider(random));
    server.read_tls(&mut &client.outgoing()[..]).unwrap();
    server.process_new_packets().unwrap();
    server.send_close_notify();
    let mut answer = Vec::new();
    while server.wants_write() {
        server.write_tls(&mut answer).unwrap();
    }
    let error = client.take_in(&answer).unwrap_err();
    assert_eq!(error, "the server ended TLS during the handshake");
}
