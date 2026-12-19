//! Egress: the one way out to the network (the network milestone).
//!
//! It is in the `squire:net/service` world (`wit/net.wit`): it imports the
//! network stack's sockets, the clocks and entropy, and exports
//! `squire:net/egress`, which hands out TLS connections to hosts by name.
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
//! a DNS server.
//!
//! Egress is where labeled data would leave the machine, so it is trusted
//! with labeled data (the taint and grants milestone): init's graph starts
//! it `trusted`, and the kernel tells it its caller's labels. Before it
//! looks a host up, egress asks the kernel whether the user's grants
//! release every label its caller holds to that host
//! (`squire:taint/release`), and refuses if not, so a refused name never
//! leaves the machine either. A client that picks up more labels while a
//! connection is open is asked about again before its next write. The
//! kernel logs every release and refusal.
//!
//! An instance that traps and is restarted comes back with no
//! configuration (init does not run it again), so it refuses everything:
//! it fails closed.

mod crypto;
mod dns;
mod grants;
mod tls;

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/virtio.wit",
        "../../wit/random.wit",
        "../../wit/taint.wit",
        "../../wit/net.wit",
    ],
    world: "squire:net/service",
    generate_all,
    // `run` is async in WIT; egress only reads its arguments in it.
    sync: ["export:run"],
});

use exports::squire::net::egress::{self, GuestConnection};
use grants::{Grants, Host, Pattern};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, RootCertStore};
use squire::clock::{clock, wall_clock};
use squire::console::console::print;
use squire::net::sockets::{self, TcpConnection};
use squire::random::entropy;
use squire::taint::{caller, release};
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

/// May the caller send its data to `host`? The labels released, or why
/// not (see the module's documentation).
fn release(host: &Host) -> Result<Vec<String>, String> {
    release::release(&host.to_string())
}

/// A deadline `ns` from now.
fn deadline(ns: u64) -> u64 {
    clock::now().saturating_add(ns)
}

fn past(deadline: u64) -> bool {
    clock::now() >= deadline
}

/// The stack's settings, once it has an address (from DHCP).
fn network_settings(until: u64) -> Result<sockets::Settings, String> {
    loop {
        if let Some(settings) = sockets::current_settings()? {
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
    let (a, b, c, d) = *settings.dns_servers.first().ok_or("DHCP gave no DNS server")?;
    Ok((Ipv4Addr::new(a, b, c, d), DNS_PORT))
}

/// `name`'s IPv4 addresses, from `server`.
fn resolve(name: &str, server: (Ipv4Addr, u16), until: u64) -> Result<Vec<Ipv4Addr>, String> {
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
    let octets = address.octets();
    let address_tuple = (octets[0], octets[1], octets[2], octets[3]);
    for _ in 0..DNS_TRIES {
        let mut id = [0; 2];
        random(&mut id).map_err(|_| "no entropy for a DNS query")?;
        let id = u16::from_le_bytes(id);
        socket.send_to(address_tuple, port, &dns::query(id, name))?;
        let reply_by = deadline(DNS_TIMEOUT_NS).min(until);
        while !past(reply_by) {
            let Some(datagram) = socket.receive_from()? else {
                continue;
            };
            if datagram.address != address_tuple || datagram.port != port {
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
fn tcp_connect(address: Ipv4Addr, port: u16, until: u64) -> Result<TcpConnection, String> {
    let [a, b, c, d] = address.octets();
    let connection = sockets::tcp_connect((a, b, c, d), port)?;
    while !connection.established()? {
        if past(until) {
            return Err(format!("connecting to {address}:{port} timed out"));
        }
    }
    Ok(connection)
}

/// TLS's transport: a TCP connection through the stack.
struct Tcp(TcpConnection);

impl tls::Transport for Tcp {
    fn send(&mut self, mut bytes: &[u8]) -> Result<(), String> {
        let until = deadline(IO_TIMEOUT_NS);
        while !bytes.is_empty() {
            let sent = self.0.send(bytes)? as usize;
            bytes = &bytes[sent..];
            if sent == 0 && past(until) {
                return Err("sending timed out".into());
            }
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<Vec<u8>>, String> {
        let until = deadline(IO_TIMEOUT_NS);
        loop {
            match self.0.receive(16 * 1024)? {
                None => return Ok(None),
                Some(bytes) if !bytes.is_empty() => return Ok(Some(bytes)),
                Some(_) if past(until) => return Err("the server did not answer in time".into()),
                Some(_) => {}
            }
        }
    }
}

/// Connect to `host` on `port` with TLS, if `config` grants it and the
/// user's grants release the caller's labels to it.
fn connect(config: &Config, host: &str, port: u16) -> Result<Connection, String> {
    let host = Host::parse(host)?;
    if port == 0 {
        return Err("port 0 is no port".into());
    }
    config.grants.check(&host)?;
    let released = release(&host)?;
    let until = deadline(CONNECT_TIMEOUT_NS);
    let settings = network_settings(until)?;
    let addresses = match &host {
        Host::Address(address) => vec![*address],
        Host::Name(name) => resolve(name, dns_server(config.dns, &settings)?, until)?,
    };
    let server_name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let mut last_error = String::new();
    for address in addresses {
        let tcp = match tcp_connect(address, port, until) {
            Ok(tcp) => tcp,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        let session = tls::Session::connect(config.tls.clone(), server_name, Tcp(tcp))
            .map_err(|e| format!("TLS with {host} failed: {e}"))?;
        print(&format!(
            "connected to {host} ({address}:{port}) with {}",
            session.describe()
        ));
        return Ok(Connection {
            session: RefCell::new(session),
            host,
            released: RefCell::new(released),
        });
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

    fn connect(host: String, port: u16) -> Result<egress::Connection, String> {
        CONFIG.with(|config| {
            let config = config.borrow();
            let config = config
                .as_ref()
                .ok_or("egress has no configuration, so it grants nothing")?;
            Ok(egress::Connection::new(connect(config, &host, port)?))
        })
    }
}

/// A client's TLS connection.
pub struct Connection {
    session: RefCell<tls::Session<Tcp>>,
    host: Host,
    /// The labels released to the host for this connection.
    released: RefCell<Vec<String>>,
}

impl GuestConnection for Connection {
    /// A client that picked up labels since its data was last released
    /// to the host is asked about again: the user's grants must release
    /// those too.
    fn write(&self, bytes: Vec<u8>) -> Result<(), String> {
        let held = caller::labels();
        let new = held.iter().any(|label| !self.released.borrow().contains(label));
        if new {
            *self.released.borrow_mut() = release(&self.host)?;
        }
        self.session.borrow_mut().write(&bytes)
    }

    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        self.session.borrow_mut().read()
    }

    fn close(&self) -> Result<(), String> {
        self.session.borrow_mut().close()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Best effort: the TCP connection closes either way.
        let _ = self.session.get_mut().close();
    }
}

export!(Egress);

#[cfg(test)]
mod tests;
