//! Egress's TLS client and crypto provider against a rustls server, in
//! memory, with test certificates (`src/testdata`: a root, an RSA key,
//! that signed a P-256 certificate for `squire.test`). The test key signs
//! for the test server here and nowhere else.

use crate::{configure, crypto, tls, tls_config};
use rustls::crypto::{CryptoProvider, GetRandomFailed, KeyProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime, alg_id};
use rustls::sign::{Signer, SigningKey};
use rustls::time_provider::TimeProvider;
use rustls::{RootCertStore, ServerConnection, SignatureAlgorithm, SignatureScheme};
use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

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

/// A clock stopped at a given time.
#[derive(Debug)]
struct At(u64);

impl TimeProvider for At {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(self.0)))
    }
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

/// The client's end of an in-memory connection to the server, which
/// answers each message with "echo: " and the message, ends TLS on "bye",
/// and answers "too much" but then takes no more.
struct Pipe(Rc<RefCell<ServerConnection>>);

/// What `future` gives: in memory, nothing has to wait.
fn done<T>(future: impl Future<Output = T>) -> T {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("it waits"),
    }
}

impl tls::Transport for Pipe {
    fn send(&mut self, mut bytes: &[u8]) -> Result<usize, String> {
        let len = bytes.len();
        let mut server = self.0.borrow_mut();
        let mut message = Vec::new();
        while !bytes.is_empty() {
            server.read_tls(&mut bytes).map_err(|e| e.to_string())?;
            server.process_new_packets().map_err(|e| e.to_string())?;
            let _ = server.reader().read_to_end(&mut message);
        }
        if message == b"bye" {
            server.send_close_notify();
        } else if !message.is_empty() {
            let mut reply = b"echo: ".to_vec();
            reply.extend_from_slice(&message);
            server.writer().write_all(&reply).unwrap();
        }
        if message == b"too much" {
            return Err("the connection is closed".into());
        }
        Ok(len)
    }

    async fn send_all(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.send(bytes).map(|_| ())
    }

    async fn receive(&mut self) -> Result<Option<Vec<u8>>, String> {
        let mut server = self.0.borrow_mut();
        let mut bytes = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut bytes).unwrap();
        }
        // Nothing to send: in memory, that is the end of the stream.
        Ok((!bytes.is_empty()).then_some(bytes))
    }

    fn take(&mut self) -> Result<Option<Vec<u8>>, String> {
        done(self.receive()).map(|bytes| Some(bytes.unwrap_or_default()))
    }
}

fn roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ROOT)).unwrap();
    roots
}

/// Connect to `name` on `server`, trusting `roots` at time `now`.
fn connect(
    server: ServerConnection,
    name: &str,
    roots: RootCertStore,
    now: u64,
) -> Result<tls::Session<Pipe>, String> {
    let config = tls_config(roots, Arc::new(At(now)), random)?;
    let name = ServerName::try_from(name.to_string()).unwrap();
    done(tls::Session::connect(
        Arc::new(config),
        name,
        Pipe(Rc::new(RefCell::new(server))),
    ))
}

#[test]
fn a_session_shakes_hands_carries_data_and_closes() {
    let mut session = connect(server(crypto::provider(random)), "squire.test", roots(), NOW).unwrap();
    assert_eq!(session.describe(), "TLS 1.3, TLS13_CHACHA20_POLY1305_SHA256");
    done(session.write(b"hello")).unwrap();
    assert_eq!(done(session.read()).unwrap().unwrap(), b"echo: hello");
    done(session.write(&vec![b'x'; 40_000])).unwrap();
    let mut echoed = Vec::new();
    while echoed.len() < 40_006 {
        echoed.extend(done(session.read()).unwrap().unwrap());
    }
    assert!(echoed.starts_with(b"echo: xxx"));
    // The server ends TLS: the end, then no more.
    done(session.write(b"bye")).unwrap();
    assert_eq!(done(session.read()).unwrap(), None);
    assert_eq!(done(session.read()).unwrap(), None);
    session.close().unwrap();
    assert!(done(session.write(b"more")).is_err());
}

#[test]
fn what_the_server_said_before_a_write_failed_can_be_read() {
    let mut session = connect(server(crypto::provider(random)), "squire.test", roots(), NOW).unwrap();
    assert!(done(session.write(b"too much")).is_err());
    assert_eq!(done(session.read()).unwrap().unwrap(), b"echo: too much");
    // Nothing follows records that may be cut short.
    assert!(done(session.write(b"more")).is_err());
    session.close().unwrap();
}

#[test]
fn a_kept_session_says_whether_it_is_quiet() {
    let mut session = connect(server(crypto::provider(random)), "squire.test", roots(), NOW).unwrap();
    // The server's session tickets are nothing to read.
    assert!(session.is_quiet());
    done(session.write(b"hello")).unwrap();
    assert!(!session.is_quiet());
    assert_eq!(done(session.read()).unwrap().unwrap(), b"echo: hello");
    assert!(session.is_quiet());
    done(session.write(b"again")).unwrap();
    assert_eq!(done(session.read()).unwrap().unwrap(), b"echo: again");
    // The server ends TLS.
    done(session.write(b"bye")).unwrap();
    assert!(!session.is_quiet());
    assert_eq!(done(session.read()).unwrap(), None);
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
            let mut session = connect(server(provider), "squire.test", roots(), NOW)
                .unwrap_or_else(|e| panic!("{:?} with {:?}: {e}", suite.suite(), group.name()));
            assert_eq!(session.describe(), format!("TLS 1.3, {:?}", suite.suite()));
            done(session.write(b"hi")).unwrap();
            assert_eq!(done(session.read()).unwrap().unwrap(), b"echo: hi");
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
    // Not from a root egress trusts.
    let mozilla = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let errors = [
        error("squire.test", mozilla, NOW),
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
fn configuration_comes_from_run_arguments() {
    let base64_root = {
        // The test root, base64-encoded the long way.
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = String::new();
        for chunk in ROOT.chunks(3) {
            let n = chunk.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
            for i in 0..=chunk.len() {
                text.push(TABLE[(n >> (18 - 6 * i)) as usize & 63] as char);
            }
        }
        text
    };
    assert_eq!(crate::base64_decode(&base64_root).unwrap(), ROOT);
    let args: Vec<String> = [
        "allow",
        "squire.test",
        "*.example.com",
        "trust",
        &base64_root,
        "dns",
        "10.0.2.2:5353",
    ]
    .map(String::from)
    .to_vec();
    let (config, summary) = configure(&args).unwrap();
    assert_eq!(summary, "2 grants, 1 extra roots, DNS from 10.0.2.2:5353");
    assert_eq!(config.dns, Some(("10.0.2.2".parse().unwrap(), 5353)));
    let (_, summary) = configure(&[]).unwrap();
    assert_eq!(summary, "0 grants, 0 extra roots, DNS from DHCP");
    for bad in [
        &["squire.test"][..],
        &["allow", "*.1.2.3.4"],
        &["dns", "nowhere"],
        &["trust", "!!"],
    ] {
        let bad: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
        assert!(configure(&bad).is_err(), "{bad:?}");
    }
}
