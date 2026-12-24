//! TLS 1.3 for egress: rustls ([`session`]) with a pure-Rust crypto provider
//! ([`crypto`]), joined with the Squire package around it (`rust "tls"` in
//! package.sqd) as `squire:tls/tls` (`system/tls.sq`).
//!
//! The server's certificate must chain to a root (Mozilla's, from
//! `webpki-roots`, or one that `trust` was given) and name the host.

mod crypto;
mod session;

wit_bindgen::generate!({
    inline: "
        package squire:egress-tls;

        world joined {
          export squire:tls/tls@0.1.0;
        }
    ",
    path: ["../../../wit/gen/squire-tls.wit"],
    world: "squire:egress-tls/joined",
    generate_all,
});

use exports::squire::tls::tls::{Guest, GuestSession, Session};
use rustls::RootCertStore;
use rustls::crypto::GetRandomFailed;
use rustls::pki_types::CertificateDer;
use std::cell::RefCell;

/// Mozilla's roots.
fn mozilla() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

thread_local! {
    static ROOTS: RefCell<RootCertStore> = RefCell::new(mozilla());
    /// Random bytes that came with the sessions and are not used yet.
    static RANDOM: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// How many random bytes to keep at most: enough for the second key shares of
/// more sessions than ever start at once.
const MAX_RANDOM: usize = 4096;

/// Add `fresh` random bytes to those that are left. A session may still need
/// some after others started, and uses fewer than it brings.
fn add_random(fresh: &[u8]) {
    RANDOM.with_borrow_mut(|random| {
        random.extend_from_slice(fresh);
        random.drain(..random.len().saturating_sub(MAX_RANDOM));
    });
}

/// Random bytes, each given out once.
fn random(bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
    RANDOM.with_borrow_mut(|random| {
        let rest = random.len().checked_sub(bytes.len()).ok_or(GetRandomFailed)?;
        bytes.copy_from_slice(&random[rest..]);
        random.truncate(rest);
        Ok(())
    })
}

struct Tls;

impl Guest for Tls {
    type Session = RefCell<session::Session>;

    fn trust(extra: Vec<Vec<u8>>) -> Result<(), String> {
        let mut roots = mozilla();
        for der in extra {
            roots
                .add(CertificateDer::from(der))
                .map_err(|e| format!("cannot trust that certificate: {e}"))?;
        }
        ROOTS.set(roots);
        Ok(())
    }

    fn start(host: String, now: u64, random_bytes: Vec<u8>) -> Result<Session, String> {
        add_random(&random_bytes);
        let config = session::config(ROOTS.with_borrow(Clone::clone), now, random)?;
        session::Session::start(config, host).map(|session| Session::new(RefCell::new(session)))
    }
}

impl GuestSession for RefCell<session::Session> {
    fn outgoing(&self) -> Vec<u8> {
        self.borrow_mut().outgoing()
    }

    fn take_in(&self, data: Vec<u8>) -> Result<(), String> {
        self.borrow_mut().take_in(&data)
    }

    fn is_open(&self) -> bool {
        self.borrow().is_open()
    }

    fn read(&self) -> Option<Vec<u8>> {
        self.borrow_mut().read()
    }

    fn is_in_record(&self) -> bool {
        self.borrow().is_in_record()
    }

    fn write(&self, data: Vec<u8>) -> Result<(), String> {
        self.borrow_mut().write(&data)
    }

    fn close(&self) -> Result<(), String> {
        self.borrow_mut().close()
    }

    fn describe(&self) -> String {
        self.borrow().describe()
    }
}

export!(Tls);

#[cfg(test)]
mod tests;
