//! Egress: the one way out to the network.
//!
//! It imports the network stack's sockets, the clocks and entropy, and
//! exports `squire:net/egress` (`system/net.sq`), which hands out TLS connections to hosts by name.
//! A client never gets a socket, an address, or a byte in the clear:
//!
//! 1. A client asks for a host by name (or IPv4 address). Egress checks it
//!    against the client's grants first ([`grants`]): a name that is not
//!    granted is refused before it is even looked up, so it never leaves
//!    the machine, not even in a DNS query.
//! 2. Egress looks the name up itself ([`dns`]), over UDP through the
//!    stack, with the DNS server DHCP gave (or the one its configuration
//!    names).
//! 3. It connects over TCP, and does TLS 1.3 with rustls ([`tls`]) and a
//!    pure-Rust crypto provider ([`crypto`]): the host's certificate must
//!    chain to a root egress trusts (Mozilla's, from `webpki-roots`, and
//!    any its configuration adds) and name the host, at the time the
//!    real-time clock says.
//!
//! Each client gets an egress instance of its own, and init's graph gives
//! that instance its configuration through `run`: the grants, extra roots,
//! a DNS server. That is where the taint and grants milestone takes over:
//! grants will release labeled data to hosts, and egress will check the
//! client's labels against them ([`grants::Grants::check`] already takes
//! them; [`client_labels`] is where they will come from).
//!
//! An instance that traps and is restarted comes back with no
//! configuration (init does not run it again), so it refuses everything:
//! it fails closed.

mod crypto;
mod dns;
mod grants;
mod tls;

wit_bindgen::generate!({
    inline: "
        package squire:egress;

        world egress {
          include squire:console/app@0.1.0;
          import squire:clock/clock@0.1.0;
          import squire:clock/wall-clock@0.1.0;
          import squire:random/entropy@0.1.0;
          import squire:net/sockets@0.1.0;
          export squire:net/egress@0.1.0;
        }
    ",
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/gen/squire-random.wit",
        "../../wit/gen/squire-net.wit",
    ],
    world: "squire:egress/egress",
    generate_all,
    // `run` is async in WIT; egress only reads its arguments in it.
    sync: ["export:run"],
});

squire_optional::imports!("squire:random/entropy@0.1.0");

use exports::squire::net::egress::{self, GuestConnection};
use grants::{Grants, Host, Pattern};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, RootCertStore};
use squire::clock::{clock, wall_clock};
use squire::console::console::print;
use squire::net::sockets::{self, Ipv4Address, TcpConnection};
use squire::random::entropy;
use std::cell::RefCell;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

/// How long connecting may take, lookup and handshake included.
const CONNECT_TIMEOUT_NS: u64 = 20_000_000_000;

/// How long a read or a write may wait for the network.
const IO_TIMEOUT_NS: u64 = 30_000_000_000;

/// How long to wait for one DNS reply, and how many queries to send.
const DNS_TIMEOUT_NS: u64 = 2_000_000_000;
const DNS_TRIES: u32 = 3;

/// The longest egress keeps an address it looked up, whatever its time to
/// live.
const DNS_CACHE_SECONDS: u32 = 300;

/// The standard DNS port.
const DNS_PORT: u16 = 53;

/// What init's graph configured.
struct Config {
    grants: Grants,
    tls: Arc<ClientConfig>,
    /// The DNS server, if not DHCP's.
    dns: Option<(Ipv4Addr, u16)>,
}

thread_local! {
    static CONFIG: RefCell<Option<Config>> = const { RefCell::new(None) };
    /// Names looked up: their addresses, and until when they are good.
    static DNS_CACHE: RefCell<HashMap<String, (Vec<Ipv4Addr>, u64)>> = RefCell::new(HashMap::new());
}

/// Random bytes from the entropy driver, for TLS and DNS.
fn random(bytes: &mut [u8]) -> Result<(), rustls::crypto::GetRandomFailed> {
    for chunk in bytes.chunks_mut(4096) {
        let random = entropy::read(chunk.len() as u32).map_err(|_| rustls::crypto::GetRandomFailed)?;
        if random.len() != chunk.len() {
            return Err(rustls::crypto::GetRandomFailed);
        }
        chunk.copy_from_slice(&random);
    }
    Ok(())
}

/// The real-time clock, for checking certificates.
#[derive(Debug)]
struct WallClock;

impl rustls::time_provider::TimeProvider for WallClock {
    fn current_time(&self) -> Option<UnixTime> {
        // Zero: the machine has no real-time clock.
        match wall_clock::now() {
            0 => None,
            seconds => Some(UnixTime::since_unix_epoch(Duration::from_secs(seconds))),
        }
    }
}

/// The configuration in `args`: `allow HOST...`, `trust CERT...` (base64
/// DER), `dns ADDRESS[:PORT]`, in any order.
fn configure(args: &[String]) -> Result<(Config, String), String> {
    let mut grants = Grants::default();
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut extra_roots = 0;
    let mut dns = None;
    let mut keyword = None;
    for word in args {
        match word.as_str() {
            "allow" | "trust" | "dns" => keyword = Some(word.as_str()),
            _ => match keyword {
                Some("allow") => grants.add(Pattern::parse(word)?),
                Some("trust") => {
                    let der = base64_decode(word).ok_or("trust takes certificates in base64")?;
                    roots
                        .add(CertificateDer::from(der))
                        .map_err(|e| format!("cannot trust that certificate: {e}"))?;
                    extra_roots += 1;
                }
                Some("dns") => {
                    let (address, port) = match word.split_once(':') {
                        Some((address, port)) => {
                            (address, port.parse().map_err(|_| format!("a bad port: {word}"))?)
                        }
                        None => (word.as_str(), DNS_PORT),
                    };
                    dns = Some((
                        address.parse().map_err(|_| format!("a bad DNS server: {word}"))?,
                        port,
                    ));
                }
                _ => return Err(format!("{word:?}: say allow, trust or dns first")),
            },
        }
    }
    let tls = tls_config(roots, Arc::new(WallClock), random)?;
    let summary = format!(
        "{} grants, {} extra roots, DNS from {}",
        grants.len(),
        extra_roots,
        dns.map_or("DHCP".to_string(), |(address, port)| format!("{address}:{port}"))
    );
    Ok((
        Config {
            grants,
            tls: Arc::new(tls),
            dns,
        },
        summary,
    ))
}

/// TLS 1.3 with egress's crypto, trusting `roots` at the time `time` says,
/// with random bytes from `random`.
fn tls_config(
    roots: RootCertStore,
    time: Arc<dyn rustls::time_provider::TimeProvider>,
    random: crypto::Random,
) -> Result<ClientConfig, String> {
    let mut tls = ClientConfig::builder_with_details(Arc::new(crypto::provider(random)), time)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Nothing is kept from one connection to the next.
    tls.resumption = rustls::client::Resumption::disabled();
    Ok(tls)
}

/// `text` decoded from standard base64 (padding optional).
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    for c in text.trim_end_matches('=').bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
        }
    }
    Some(bytes)
}

/// The labels on the client's data: what grants must release for it to
/// leave (the taint and grants milestone). None yet.
fn client_labels() -> Vec<String> {
    Vec::new()
}

/// A deadline `ns` from now.
fn deadline(ns: u64) -> u64 {
    clock::now().saturating_add(ns)
}

fn past(deadline: u64) -> bool {
    clock::now() >= deadline
}

fn to_wit(address: Ipv4Addr) -> Ipv4Address {
    let [a, b, c, d] = address.octets();
    Ipv4Address { a, b, c, d }
}

fn from_wit(Ipv4Address { a, b, c, d }: Ipv4Address) -> Ipv4Addr {
    Ipv4Addr::new(a, b, c, d)
}

/// The stack's settings, once it has an address (from DHCP).
async fn network_settings(until: u64) -> Result<sockets::Settings, String> {
    loop {
        if let Some(settings) = sockets::current_settings().await? {
            return Ok(settings);
        }
        if past(until) {
            return Err("the network has no address yet (DHCP)".into());
        }
    }
}

/// The DNS server to ask: the configured one, or DHCP's first.
fn dns_server(
    config: Option<(Ipv4Addr, u16)>,
    settings: &sockets::Settings,
) -> Result<(Ipv4Addr, u16), String> {
    if let Some(server) = config {
        return Ok(server);
    }
    let server = *settings.dns_servers.first().ok_or("DHCP gave no DNS server")?;
    Ok((from_wit(server), DNS_PORT))
}

/// `name`'s IPv4 addresses, from `server`.
async fn resolve(name: &str, server: (Ipv4Addr, u16), until: u64) -> Result<Vec<Ipv4Addr>, String> {
    let now = clock::now();
    let cached = DNS_CACHE.with(|cache| {
        cache
            .borrow()
            .get(name)
            .filter(|(_, until)| *until > now)
            .map(|(addresses, _)| addresses.clone())
    });
    if let Some(addresses) = cached {
        return Ok(addresses);
    }
    let (address, port) = server;
    let socket = sockets::udp_bind()?;
    let to = to_wit(address);
    for _ in 0..DNS_TRIES {
        let mut id = [0; 2];
        random(&mut id).map_err(|_| "no entropy for a DNS query")?;
        let id = u16::from_le_bytes(id);
        socket.send_to(to, port, dns::query(id, name)).await?;
        let reply_by = deadline(DNS_TIMEOUT_NS).min(until);
        while !past(reply_by) {
            let Some(datagram) = socket.receive_from().await? else {
                continue;
            };
            if from_wit(datagram.address) != address || datagram.port != port {
                continue;
            }
            if let Some(answer) = dns::answer(&datagram.data, id, name)? {
                let keep = u64::from(answer.ttl.min(DNS_CACHE_SECONDS)) * 1_000_000_000;
                DNS_CACHE.with(|cache| {
                    cache
                        .borrow_mut()
                        .insert(name.to_string(), (answer.addresses.clone(), clock::now() + keep));
                });
                return Ok(answer.addresses);
            }
        }
        if past(until) {
            break;
        }
    }
    Err(format!(
        "no answer from the DNS server {address}:{port} for {name}"
    ))
}

/// A TCP connection to `address` on `port`, established.
async fn tcp_connect(address: Ipv4Addr, port: u16, until: u64) -> Result<TcpConnection, String> {
    let connection = sockets::tcp_connect(to_wit(address), port)?;
    while !connection.established().await? {
        if past(until) {
            return Err(format!("connecting to {address}:{port} timed out"));
        }
    }
    Ok(connection)
}

/// The most bytes to take from a connection at once.
const RECEIVE: u32 = 16 * 1024;

/// TLS's transport: a TCP connection through the stack.
struct Tcp(TcpConnection);

impl tls::Transport for Tcp {
    fn send(&mut self, bytes: &[u8]) -> Result<usize, String> {
        Ok(self.0.send(bytes)? as usize)
    }

    async fn send_all(&mut self, mut bytes: &[u8]) -> Result<(), String> {
        // For all of them: a peer that takes a byte now and then does not
        // hold the caller for ever.
        let until = deadline(IO_TIMEOUT_NS);
        loop {
            bytes = &bytes[self.send(bytes)?..];
            if bytes.is_empty() {
                return Ok(());
            }
            while !self.0.has_room().await? {
                if past(until) {
                    return Err("sending timed out".into());
                }
            }
            if past(until) {
                return Err("sending timed out".into());
            }
        }
    }

    async fn receive(&mut self) -> Result<Option<Vec<u8>>, String> {
        let until = deadline(IO_TIMEOUT_NS);
        loop {
            match self.0.receive(RECEIVE).await? {
                None => return Ok(None),
                Some(bytes) if !bytes.is_empty() => return Ok(Some(bytes)),
                Some(_) if past(until) => return Err("the server did not answer in time".into()),
                Some(_) => {}
            }
        }
    }

    fn take(&mut self) -> Result<Option<Vec<u8>>, String> {
        self.0.take(RECEIVE)
    }
}

/// Connect to `host` on `port` with TLS, if it is granted.
async fn connect(host: &Host, port: u16) -> Result<tls::Session<Tcp>, String> {
    if port == 0 {
        return Err("port 0 is no port".into());
    }
    let (tls, dns) = with_config(|config| {
        config.grants.check(host, &client_labels())?;
        Ok((config.tls.clone(), config.dns))
    })?;
    let until = deadline(CONNECT_TIMEOUT_NS);
    let settings = network_settings(until).await?;
    let addresses = match host {
        Host::Address(address) => vec![*address],
        Host::Name(name) => resolve(name, dns_server(dns, &settings)?, until).await?,
    };
    let server_name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let mut last_error = String::new();
    for address in addresses {
        let tcp = match tcp_connect(address, port, until).await {
            Ok(tcp) => tcp,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        let session = tls::Session::connect(tls, server_name, Tcp(tcp))
            .await
            .map_err(|e| format!("TLS with {host} failed: {e}"))?;
        print(&format!(
            "connected to {host} ({address}:{port}) with {}",
            session.describe()
        ));
        return Ok(session);
    }
    Err(last_error)
}

struct Egress;

impl Guest for Egress {
    fn run(args: Vec<String>) -> Result<(), String> {
        let (config, summary) = configure(args.get(1..).unwrap_or_default())?;
        CONFIG.with(|c| *c.borrow_mut() = Some(config));
        print(&format!("configured: {summary}"));
        Ok(())
    }
}

impl egress::Guest for Egress {
    type Connection = Connection;

    async fn connect(host: String, port: u16) -> Result<egress::Connection, String> {
        let host = Host::parse(&host)?;
        let session = connect(&host, port).await?;
        Ok(egress::Connection::new(Connection {
            host,
            session: RefCell::new(Some(session)),
        }))
    }
}

/// Run `f` with what init's graph configured.
fn with_config<T>(f: impl FnOnce(&Config) -> Result<T, String>) -> Result<T, String> {
    CONFIG.with(|config| {
        let config = config.borrow();
        f(config
            .as_ref()
            .ok_or("egress has no configuration, so it grants nothing")?)
    })
}

/// A client's TLS connection.
pub struct Connection {
    host: Host,
    /// None while a call uses it.
    session: RefCell<Option<tls::Session<Tcp>>>,
}

impl Connection {
    /// Run `f` on the session, which is `f`'s alone while it waits.
    async fn with_session<T>(
        &self,
        f: impl AsyncFnOnce(&mut tls::Session<Tcp>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut session = self
            .session
            .take()
            .ok_or("another call is using the connection")?;
        let result = f(&mut session).await;
        self.session.replace(Some(session));
        result
    }
}

impl GuestConnection for Connection {
    async fn write(&self, bytes: Vec<u8>) -> Result<(), String> {
        // On every write, not only as it connects: a client keeps
        // connections, and its data may have more labels by now.
        with_config(|config| config.grants.check(&self.host, &client_labels()).map(|_| ()))?;
        self.with_session(async |session| session.write(&bytes).await)
            .await
    }

    async fn read(&self) -> Result<Option<Vec<u8>>, String> {
        self.with_session(async |session| session.read().await).await
    }

    fn is_quiet(&self) -> bool {
        self.session
            .borrow_mut()
            .as_mut()
            .is_some_and(tls::Session::is_quiet)
    }

    fn close(&self) -> Result<(), String> {
        match &mut *self.session.borrow_mut() {
            Some(session) => session.close(),
            None => Err("another call is using the connection".into()),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Best effort: the TCP connection closes either way.
        if let Some(session) = self.session.get_mut() {
            let _ = session.close();
        }
    }
}

export!(Egress);

#[cfg(test)]
mod tests;
