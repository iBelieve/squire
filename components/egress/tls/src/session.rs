//! The client's side of a TLS session, on rustls's unbuffered API (rustls
//! without its `std` feature, which wants a system clock that WebAssembly
//! does not have).

use crate::crypto;
use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::{ServerName, UnixTime};
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncryptError, InsufficientSizeError, UnbufferedStatus,
};
use rustls::{ClientConfig, RootCertStore};
use std::sync::Arc;
use std::time::Duration;

/// A clock that stands still at so many seconds since 1970: the time to
/// check certificates at.
#[derive(Debug)]
struct At(u64);

impl rustls::time_provider::TimeProvider for At {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(self.0)))
    }
}

/// TLS 1.3, trusting `roots` at the time `now`, with random bytes from
/// `random`.
pub fn config(roots: RootCertStore, now: u64, random: crypto::Random) -> Result<ClientConfig, String> {
    let mut config =
        ClientConfig::builder_with_details(Arc::new(crypto::provider(random)), Arc::new(At(now)))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
    // Nothing is kept from one connection to the next.
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

/// A TLS session.
pub struct Session {
    connection: UnbufferedClientConnection,
    /// Records received and not yet processed.
    incoming: Vec<u8>,
    /// Records to send.
    outgoing: Vec<u8>,
    /// Decrypted data not yet read.
    plaintext: Vec<u8>,
    is_open: bool,
    /// The peer sent `close_notify`.
    peer_closed: bool,
    /// We sent `close_notify`.
    we_closed: bool,
}

/// What to do once the session can send application data.
#[derive(Clone, Copy)]
enum Action<'a> {
    Nothing,
    Write(&'a [u8]),
    CloseNotify,
}

impl Session {
    /// Begin a handshake with `host`.
    pub fn start(config: ClientConfig, host: String) -> Result<Self, String> {
        let name = ServerName::try_from(host).map_err(|e| e.to_string())?;
        let connection =
            UnbufferedClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
        let mut session = Session {
            connection,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            plaintext: Vec::new(),
            is_open: false,
            peer_closed: false,
            we_closed: false,
        };
        session.process(Action::Nothing)?;
        Ok(session)
    }

    /// The protocol version and cipher suite, for the log.
    pub fn describe(&self) -> String {
        let version = self.connection.protocol_version().map_or("TLS".to_string(), |v| {
            format!("{v:?}").replace("TLSv1_", "TLS 1.")
        });
        let suite = self
            .connection
            .negotiated_cipher_suite()
            .map_or("?".to_string(), |s| format!("{:?}", s.suite()));
        format!("{version}, {suite}")
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// Whether a part of a record came whose rest is still to come.
    pub fn is_in_record(&self) -> bool {
        !self.incoming.is_empty()
    }

    /// Take the records to send.
    pub fn outgoing(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outgoing)
    }

    /// Process bytes that the peer sent.
    pub fn take_in(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.incoming.extend_from_slice(bytes);
        self.process(Action::Nothing).map(|_| ())
    }

    /// Take the decrypted data: None once the peer closed its side.
    pub fn read(&mut self) -> Option<Vec<u8>> {
        if self.plaintext.is_empty() && self.peer_closed {
            return None;
        }
        Some(std::mem::take(&mut self.plaintext))
    }

    /// Encrypt `bytes`.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.we_closed {
            return Err("the connection is closed".into());
        }
        self.act(Action::Write(bytes))
    }

    /// Send `close_notify`, once.
    pub fn close(&mut self) -> Result<(), String> {
        if self.we_closed || !self.is_open {
            return Ok(());
        }
        self.we_closed = true;
        self.act(Action::CloseNotify)
    }

    /// Do `action`. rustls says only once that the peer is done sending, and
    /// can still send after that, so it may take a second try.
    fn act(&mut self, action: Action<'_>) -> Result<(), String> {
        for _ in 0..2 {
            if self.process(action)? {
                return Ok(());
            }
        }
        Err("the connection is closed".into())
    }

    /// Process the records received so far: decrypt data, answer the
    /// handshake, and do `action` once application data can be sent. What
    /// there is to send goes in `outgoing`. Returns whether the action is
    /// done.
    fn process(&mut self, action: Action<'_>) -> Result<bool, String> {
        loop {
            let UnbufferedStatus { mut discard, state } =
                self.connection.process_tls_records(&mut self.incoming);
            let done = match state.map_err(describe)? {
                ConnectionState::ReadTraffic(mut records) => {
                    while let Some(record) = records.next_record() {
                        let record = record.map_err(|e| e.to_string())?;
                        discard += record.discard;
                        self.plaintext.extend_from_slice(record.payload);
                    }
                    None
                }
                ConnectionState::EncodeTlsData(mut encode) => {
                    grow_and_retry(&mut self.outgoing, |buffer| match encode.encode(buffer) {
                        Ok(written) => Ok(written),
                        Err(EncodeError::InsufficientSize(InsufficientSizeError { required_size })) => {
                            Err(Retry::Grow(required_size))
                        }
                        Err(e) => Err(Retry::Fail(e.to_string())),
                    })?;
                    None
                }
                ConnectionState::TransmitTlsData(transmit) => {
                    // It is in `outgoing`, which goes before anything else.
                    transmit.done();
                    None
                }
                ConnectionState::BlockedHandshake => Some(false),
                ConnectionState::WriteTraffic(mut traffic) => {
                    self.is_open = true;
                    match action {
                        Action::Nothing => {}
                        Action::Write(bytes) => {
                            grow_and_retry(&mut self.outgoing, |buffer| {
                                encrypted(traffic.encrypt(bytes, buffer))
                            })?;
                        }
                        Action::CloseNotify => {
                            grow_and_retry(&mut self.outgoing, |buffer| {
                                encrypted(traffic.queue_close_notify(buffer))
                            })?;
                        }
                    }
                    Some(true)
                }
                ConnectionState::PeerClosed => {
                    if !self.is_open {
                        return Err("the server ended TLS during the handshake".into());
                    }
                    self.peer_closed = true;
                    Some(false)
                }
                ConnectionState::Closed => {
                    self.peer_closed = true;
                    Some(false)
                }
                // Early data is never asked for.
                _ => return Err("an unexpected TLS state".into()),
            };
            self.incoming.drain(..discard);
            if let Some(done) = done {
                return Ok(done);
            }
        }
    }
}

/// What went wrong, in words: rustls without `std` describes some errors
/// only as Rust would debug-print them.
fn describe(error: rustls::Error) -> String {
    use rustls::CertificateError as E;
    let certificate = |what: &str| format!("invalid peer certificate: {what}");
    match error {
        rustls::Error::InvalidCertificate(error) => match error {
            E::NotValidForName | E::NotValidForNameContext { .. } => certificate("not for this host"),
            E::Expired | E::ExpiredContext { .. } => certificate("expired"),
            E::NotValidYet | E::NotValidYetContext { .. } => {
                certificate("not valid yet (is the clock right?)")
            }
            E::UnknownIssuer => certificate("not from a root egress trusts"),
            E::BadSignature => certificate("a bad signature"),
            E::BadEncoding => certificate("badly encoded"),
            error => certificate(&format!("{error:?}")),
        },
        error => error.to_string(),
    }
}

/// An encryption's outcome, for [`grow_and_retry`].
fn encrypted(result: Result<usize, EncryptError>) -> Result<usize, Retry> {
    match result {
        Ok(written) => Ok(written),
        Err(EncryptError::InsufficientSize(InsufficientSizeError { required_size })) => {
            Err(Retry::Grow(required_size))
        }
        Err(e) => Err(Retry::Fail(e.to_string())),
    }
}

/// Why writing into a buffer did not work.
enum Retry {
    /// It needs this much room.
    Grow(usize),
    Fail(String),
}

/// Write onto the end of `buffer` with `f`, giving it more room if it says
/// it needs more.
fn grow_and_retry(
    buffer: &mut Vec<u8>,
    mut f: impl FnMut(&mut [u8]) -> Result<usize, Retry>,
) -> Result<(), String> {
    let used = buffer.len();
    buffer.resize(used + 4096, 0);
    loop {
        match f(&mut buffer[used..]) {
            Ok(written) => {
                buffer.truncate(used + written);
                return Ok(());
            }
            Err(Retry::Grow(size)) => buffer.resize(used + size, 0),
            Err(Retry::Fail(e)) => {
                buffer.truncate(used);
                return Err(e);
            }
        }
    }
}
