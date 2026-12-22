//! A TLS client session over any byte stream, on rustls's unbuffered API
//! (rustls without its `std` feature, which wants a system clock that
//! WebAssembly does not have).

use rustls::ClientConfig;
use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::ServerName;
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncryptError, InsufficientSizeError, UnbufferedStatus,
};
use std::sync::Arc;

/// The byte stream under TLS: a TCP connection.
pub trait Transport {
    /// Send all of `bytes`.
    fn send(&mut self, bytes: &[u8]) -> Result<(), String>;

    /// Some bytes, waiting for them. None at the end of the stream.
    fn receive(&mut self) -> Result<Option<Vec<u8>>, String>;

    /// Whether `receive` has something to return now, without waiting.
    fn arrived(&mut self) -> Result<bool, String>;
}

/// The most times [`Session::is_quiet`] takes what arrived: a server that
/// keeps sending is not quiet.
const QUIET_READS: usize = 16;

/// A TLS session.
pub struct Session<T> {
    connection: UnbufferedClientConnection,
    transport: T,
    /// TLS records received and not yet processed.
    incoming: Vec<u8>,
    /// Records to send.
    outgoing: Vec<u8>,
    /// Decrypted data not yet read.
    plaintext: Vec<u8>,
    /// The peer sent `close_notify`.
    peer_closed: bool,
    /// We sent `close_notify`, or sending failed: we send nothing more.
    we_closed: bool,
}

/// What to do once the session can send application data.
#[derive(Clone, Copy)]
enum Action<'a> {
    Nothing,
    Write(&'a [u8]),
    CloseNotify,
}

/// Where processing the records received so far left the session.
#[derive(PartialEq, Eq)]
enum Progress {
    /// It needs more bytes from the peer.
    NeedsBytes,
    /// The handshake is done, and the action is too.
    Done,
    /// The peer has closed its side: no more data comes. The action is not
    /// done yet.
    PeerClosed,
    /// Both sides are closed.
    Closed,
}

impl<T: Transport> Session<T> {
    /// Shake hands with `name` over `transport`.
    pub fn connect(
        config: Arc<ClientConfig>,
        name: ServerName<'static>,
        transport: T,
    ) -> Result<Self, String> {
        let connection = UnbufferedClientConnection::new(config, name).map_err(|e| e.to_string())?;
        let mut session = Session {
            connection,
            transport,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            plaintext: Vec::new(),
            peer_closed: false,
            we_closed: false,
        };
        loop {
            match session.process(Action::Nothing)? {
                Progress::Done => return Ok(session),
                Progress::NeedsBytes => session.receive()?,
                Progress::PeerClosed | Progress::Closed => {
                    return Err("the server closed the connection during the handshake".into());
                }
            }
        }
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

    /// Get more bytes from the peer. An end of the stream without
    /// `close_notify` is an error: what came may have been cut short.
    fn receive(&mut self) -> Result<(), String> {
        match self.transport.receive()? {
            Some(bytes) => {
                self.incoming.extend_from_slice(&bytes);
                Ok(())
            }
            None => Err("the server closed the connection without ending TLS (close_notify)".into()),
        }
    }

    /// Process the records received so far: decrypt data, answer the
    /// handshake, and do `action` once application data can be sent.
    fn process(&mut self, action: Action<'_>) -> Result<Progress, String> {
        loop {
            let UnbufferedStatus { mut discard, state } =
                self.connection.process_tls_records(&mut self.incoming);
            let progress = match state.map_err(describe)? {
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
                    transmit_records(&mut self.transport, &mut self.outgoing, &mut self.we_closed)?;
                    transmit.done();
                    None
                }
                ConnectionState::BlockedHandshake => Some(Progress::NeedsBytes),
                ConnectionState::WriteTraffic(mut traffic) => {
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
                            self.we_closed = true;
                        }
                    }
                    if !self.outgoing.is_empty() {
                        transmit_records(&mut self.transport, &mut self.outgoing, &mut self.we_closed)?;
                    }
                    Some(Progress::Done)
                }
                ConnectionState::PeerClosed => {
                    self.peer_closed = true;
                    Some(Progress::PeerClosed)
                }
                ConnectionState::Closed => {
                    self.peer_closed = true;
                    Some(Progress::Closed)
                }
                // Early data is never asked for.
                _ => return Err("an unexpected TLS state".into()),
            };
            self.incoming.drain(..discard);
            if let Some(progress) = progress {
                return Ok(progress);
            }
        }
    }

    /// Encrypt `bytes` and send them.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.we_closed {
            return Err("the connection is closed".into());
        }
        loop {
            match self.process(Action::Write(bytes))? {
                Progress::Done => return Ok(()),
                Progress::NeedsBytes => self.receive()?,
                // Once more: the peer is done sending, and we may still
                // write.
                Progress::PeerClosed => {}
                Progress::Closed => return Err("the connection is closed".into()),
            }
        }
    }

    /// The next decrypted bytes, waiting for them; None once the peer has
    /// closed its side.
    pub fn read(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            if !self.plaintext.is_empty() {
                return Ok(Some(std::mem::take(&mut self.plaintext)));
            }
            if self.peer_closed {
                return Ok(None);
            }
            match self.process(Action::Nothing)? {
                Progress::Done | Progress::NeedsBytes if self.plaintext.is_empty() => self.receive()?,
                _ => {}
            }
        }
    }

    /// Whether the session is open and the peer has sent nothing to read,
    /// without waiting. It takes in what else arrived (session tickets).
    pub fn is_quiet(&mut self) -> bool {
        for _ in 0..QUIET_READS {
            if self.process(Action::Nothing).is_err()
                || self.peer_closed
                || self.we_closed
                || !self.plaintext.is_empty()
            {
                return false;
            }
            match self.transport.arrived() {
                // Part of a record is something too.
                Ok(false) => return self.incoming.is_empty(),
                Ok(true) if self.receive().is_ok() => {}
                _ => return false,
            }
        }
        false
    }

    /// Send `close_notify`, once.
    pub fn close(&mut self) -> Result<(), String> {
        while !self.we_closed {
            match self.process(Action::CloseNotify)? {
                Progress::Done | Progress::PeerClosed => {}
                Progress::NeedsBytes => self.receive()?,
                Progress::Closed => break,
            }
        }
        Ok(())
    }
}

/// Send the records in `outgoing`. If that fails, a part of them may be
/// gone, so nothing can follow them: they are dropped and `closed` is set.
/// What the peer sent can still be read.
fn transmit_records(
    transport: &mut impl Transport,
    outgoing: &mut Vec<u8>,
    closed: &mut bool,
) -> Result<(), String> {
    let sent = transport.send(outgoing);
    outgoing.clear();
    *closed |= sent.is_err();
    sent
}

/// What went wrong, in words: rustls without `std` describes some errors
/// only as Rust would debug-print them.
pub fn describe(error: rustls::Error) -> String {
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
