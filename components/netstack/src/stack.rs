//! The stack itself, apart from the component's imports and exports: smoltcp
//! on a [`Link`], so that host tests can run it against a simulated
//! network. Nothing here waits: [`Net`](crate::net::Net) does, around it.

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{Socket, dhcpv4, tcp, udp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv4Cidr};
use std::cell::RefCell;
use std::collections::VecDeque;

/// What the stack needs from outside: the time, and frames in and out.
pub trait Link {
    /// Nanoseconds since some fixed point in the past.
    fn now_ns(&self) -> u64;

    /// Send one Ethernet frame, and return whether the link took it: if
    /// not, it has no room now.
    fn send(&mut self, frame: &[u8]) -> Result<bool, String>;

    /// The frames that arrived, without waiting for any.
    fn receive(&mut self) -> Result<Vec<Vec<u8>>, String>;

    /// Wait up to `timeout_ns` for frames to arrive, on the link of
    /// `stack`. Others use the stack meanwhile, so it is not borrowed.
    async fn arrival(stack: &RefCell<Stack<Self>>, timeout_ns: u64) -> Result<(), String>
    where
        Self: Sized;

    /// Log a line.
    fn log(&self, line: &str);
}

/// The longest a call takes in frames before it looks at what they brought:
/// more may keep coming.
const SLICE_NS: u64 = 50_000_000;

/// The most frames that may wait for room on the link: connections send no
/// more then, and replies are dropped.
const MAX_WAITING: usize = 32;

/// The most sockets at once, of either kind, for all callers together.
pub const MAX_SOCKETS: usize = 32;

/// The most sockets that callers may hold, with those that are over.
const MAX_HANDLES: usize = 8 * MAX_SOCKETS;

/// A TCP connection's receive and send buffers.
const TCP_RX_BUFFER: usize = 64 * 1024;
const TCP_TX_BUFFER: usize = 16 * 1024;

/// How long a TCP connection may go without the peer acknowledging
/// anything before it is given up.
const TCP_TIMEOUT: Duration = Duration::from_secs(30);

/// How often to ask the peer of an accepted connection whether it is still
/// there. Its answer keeps a connection that is not used from timing out,
/// so only a peer that is gone does.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// How many connections a listener takes in before its caller accepts them.
const BACKLOG: usize = 4;

/// How long a connection that comes in may take to be set up, and how often
/// to ask its peer whether it is there until the caller accepts it. Short:
/// one whose peer does not answer keeps others out.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);
const CALL_KEEP_ALIVE: Duration = Duration::from_secs(1);

/// The most connections from outside at once, with those that are closing:
/// the rest of the sockets are for the connections that callers make.
const MAX_INCOMING: usize = 16;

/// If nothing polled the stack for this long, frames may be waiting that
/// change what is due.
const STALE_NS: u64 = 1_000_000_000;

/// How long to wait for the link to have room again.
const ROOM_NS: u64 = 1_000_000;

/// How long a dropped connection gets to close properly before it is
/// reset.
const LINGER_NS: u64 = 10_000_000_000;

/// A UDP socket's buffers: datagrams and bytes, each way.
const UDP_PACKETS: usize = 8;
const UDP_BUFFER: usize = 8 * 1024;

/// Local ports for connections and sockets come from here (RFC 6335's
/// dynamic ports).
const EPHEMERAL: core::ops::RangeInclusive<u16> = 49152..=65535;

/// The interface's address, gateway and DNS servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub address: Ipv4Cidr,
    pub gateway: Option<Ipv4Address>,
    pub dns_servers: Vec<Ipv4Address>,
}

/// A port that takes connections: the sockets that wait for one each, or
/// have one that nobody accepted yet.
#[derive(Debug)]
pub struct Listener {
    port: u16,
    sockets: [SocketHandle; BACKLOG],
}

/// Frames between the link and smoltcp, during one poll.
#[derive(Default)]
struct Frames {
    received: VecDeque<Vec<u8>>,
    to_send: VecDeque<Vec<u8>>,
}

struct Rx(Vec<u8>);

struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        // Dropped if too many wait, as on a busy network: replies to what
        // comes in must not fill the memory while the link takes none.
        if self.0.len() < MAX_WAITING {
            self.0.push_back(frame);
        }
        result
    }
}

impl Device for Frames {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        let frame = self.received.pop_front()?;
        Some((Rx(frame), Tx(&mut self.to_send)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        (self.to_send.len() < MAX_WAITING).then_some(Tx(&mut self.to_send))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
}

/// A TCP/IP stack on a link.
pub struct Stack<L> {
    link: L,
    iface: Interface,
    frames: Frames,
    sockets: SocketSet<'static>,
    /// The DHCP client, unless the address was given.
    dhcp: Option<SocketHandle>,
    settings: Option<Settings>,
    next_port: u16,
    /// Dropped connections closing, and when to reset them if they have
    /// not by then.
    closing: Vec<(SocketHandle, u64)>,
    /// The ports that listeners take connections on.
    listening_on: Vec<u16>,
    /// The accepted connections that are not gone yet.
    incoming: Vec<SocketHandle>,
    /// Connections whose callers read slowly, and until when they do not
    /// time out.
    slow: Vec<(SocketHandle, Instant)>,
    /// When it was last polled.
    polled: u64,
    /// Whether a call waits for frames to arrive. It takes them in then, and
    /// tells the others.
    pub listening: bool,
}

/// smoltcp's time from the link's.
fn instant(ns: u64) -> Instant {
    Instant::from_micros((ns / 1000) as i64)
}

impl<L: Link> Stack<L> {
    /// A stack with the card's address `mac` that gets its IP address from
    /// DHCP. `seed` is random: smoltcp picks TCP sequence numbers from it,
    /// and the stack its local ports.
    pub fn new(link: L, mac: [u8; 6], seed: u64) -> Self {
        let mut stack = Self::unconfigured(link, mac, seed);
        stack.dhcp = Some(stack.sockets.add(dhcpv4::Socket::new()));
        stack
    }

    /// A stack with a fixed address, for tests.
    #[cfg(test)]
    pub fn with_settings(link: L, mac: [u8; 6], seed: u64, settings: Settings) -> Self {
        let mut stack = Self::unconfigured(link, mac, seed);
        stack.configure(Some(settings));
        stack
    }

    fn unconfigured(link: L, mac: [u8; 6], seed: u64) -> Self {
        let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
        config.random_seed = seed;
        let mut frames = Frames::default();
        let polled = link.now_ns();
        let iface = Interface::new(config, &mut frames, instant(polled));
        let span = u64::from(EPHEMERAL.end() - EPHEMERAL.start()) + 1;
        Stack {
            link,
            iface,
            frames,
            sockets: SocketSet::new(Vec::new()),
            dhcp: None,
            settings: None,
            next_port: EPHEMERAL.start() + ((seed >> 32) % span) as u16,
            closing: Vec::new(),
            listening_on: Vec::new(),
            incoming: Vec::new(),
            slow: Vec::new(),
            polled,
            listening: false,
        }
    }

    fn configure(&mut self, settings: Option<Settings>) {
        self.iface.update_ip_addrs(|addrs| {
            addrs.clear();
            if let Some(settings) = &settings {
                addrs
                    .push(IpCidr::Ipv4(settings.address))
                    .expect("room for one address");
            }
        });
        match settings.as_ref().and_then(|s| s.gateway) {
            Some(gateway) => {
                self.iface
                    .routes_mut()
                    .add_default_ipv4_route(gateway)
                    .expect("room for the default route");
            }
            None => {
                self.iface.routes_mut().remove_default_ipv4_route();
            }
        }
        self.settings = settings;
    }

    /// The link, for tests.
    #[cfg(test)]
    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }

    /// The time, by the link.
    pub fn now_ns(&self) -> u64 {
        self.link.now_ns()
    }

    /// How long until something is due, if nothing arrives before.
    pub fn idle_ns(&mut self) -> u64 {
        if !self.frames.to_send.is_empty() {
            return ROOM_NS;
        }
        let now = instant(self.link.now_ns());
        match self.iface.poll_delay(now, &self.sockets) {
            Some(delay) => delay.total_micros().saturating_mul(1000),
            None => u64::MAX,
        }
    }

    /// Let smoltcp handle what arrived and what is due, send what it made,
    /// and look after DHCP and closing connections.
    pub fn poll(&mut self) -> Result<(), String> {
        let now = self.link.now_ns();
        if !self.listening && now.saturating_sub(self.polled) >= STALE_NS {
            // A peer that was heard from in the meantime has not timed out.
            self.take_arrived()?;
        }
        self.polled = now;
        self.exchange(now)?;
        if let Some(dhcp) = self.dhcp {
            match self.sockets.get_mut::<dhcpv4::Socket>(dhcp).poll() {
                None => {}
                Some(dhcpv4::Event::Configured(config)) => {
                    let settings = Settings {
                        address: config.address,
                        gateway: config.router,
                        dns_servers: config.dns_servers.iter().copied().collect(),
                    };
                    self.link.log(&format!(
                        "address {} from DHCP, gateway {}, DNS {}",
                        settings.address,
                        settings.gateway.map_or("none".into(), |g| g.to_string()),
                        settings
                            .dns_servers
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                    self.configure(Some(settings));
                }
                Some(dhcpv4::Event::Deconfigured) => {
                    // smoltcp says so once at the start too, before there
                    // was an address to lose.
                    if self.settings.is_some() {
                        self.link.log("lost the address from DHCP");
                    }
                    self.configure(None);
                }
            }
        }
        // Reset dropped connections that are still open after their
        // linger time. smoltcp sends the reset on its next poll, so the
        // socket stays until then.
        let mut reset = false;
        for &(handle, reset_at) in &self.closing {
            let socket = self.sockets.get_mut::<tcp::Socket>(handle);
            if now >= reset_at && !closed(socket.state()) {
                socket.abort();
                reset = true;
            }
        }
        if reset {
            self.exchange(now)?;
        }
        let (sockets, incoming) = (&mut self.sockets, &mut self.incoming);
        self.closing.retain(|&(handle, _)| {
            let gone = closed(sockets.get_mut::<tcp::Socket>(handle).state());
            if gone {
                sockets.remove(handle);
                incoming.retain(|&h| h != handle);
            }
            !gone
        });
        Ok(())
    }

    /// Do not time out a connection that has little room left, until a while
    /// after its caller read on: the peer may be silent because it waits.
    fn spare_slow(&mut self, now: Instant) {
        for (handle, socket) in self.sockets.iter_mut() {
            let Socket::Tcp(socket) = socket else { continue };
            let known = self.slow.iter().position(|&(slow, _)| slow == handle);
            if socket.recv_queue() > TCP_RX_BUFFER / 2 {
                socket.set_timeout(None);
                let until = now + TCP_TIMEOUT;
                match known {
                    Some(at) => self.slow[at].1 = until,
                    None => self.slow.push((handle, until)),
                }
            } else if let Some(at) = known
                && now >= self.slow[at].1
            {
                socket.set_timeout(Some(TCP_TIMEOUT));
                self.slow.swap_remove(at);
            }
        }
    }

    /// Take the frames that the link has already, for a slice at most, and
    /// return whether there were any.
    pub fn take_arrived(&mut self) -> Result<bool, String> {
        let deadline = self.link.now_ns().saturating_add(SLICE_NS);
        let mut any = false;
        while self.link.now_ns() < deadline {
            let frames = self.link.receive()?;
            if frames.is_empty() {
                break;
            }
            any = true;
            self.frames.received.extend(frames);
        }
        Ok(any)
    }

    /// Let smoltcp handle what arrived and what is due, and send what it
    /// made.
    fn exchange(&mut self, now: u64) -> Result<(), String> {
        self.iface.poll(instant(now), &mut self.frames, &mut self.sockets);
        self.spare_slow(instant(now));
        while let Some(frame) = self.frames.to_send.front() {
            match self.link.send(frame) {
                Ok(true) => _ = self.frames.to_send.pop_front(),
                Ok(false) => break,
                Err(e) => {
                    self.frames.to_send.clear();
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// The settings DHCP gave, if it has yet.
    pub fn settings(&self) -> Option<&Settings> {
        self.settings.as_ref()
    }

    fn local_port(&mut self) -> u16 {
        let port = self.next_port;
        self.next_port = if port == *EPHEMERAL.end() {
            *EPHEMERAL.start()
        } else {
            port + 1
        };
        port
    }

    fn add(&mut self, socket: impl smoltcp::socket::AnySocket<'static>) -> Result<SocketHandle, String> {
        if self.open_sockets() >= MAX_SOCKETS {
            // Connections that their callers do not use time out as it
            // polls.
            self.poll()?;
            self.empty_dead();
        }
        if self.open_sockets() >= MAX_SOCKETS {
            return Err(format!(
                "the network stack has {MAX_SOCKETS} sockets open already"
            ));
        }
        if self.sockets.iter().count() >= MAX_HANDLES {
            return Err("the network stack's callers hold too many closed connections".into());
        }
        Ok(self.sockets.add(socket))
    }

    /// How many sockets there are, but for the DHCP client and the emptied
    /// ones.
    fn open_sockets(&self) -> usize {
        self.sockets
            .iter()
            .filter(|(_, socket)| match socket {
                Socket::Tcp(socket) => socket.recv_capacity() > 0,
                Socket::Dhcpv4(_) => false,
                _ => true,
            })
            .count()
    }

    /// Take the buffers of connections that are over and read to their end,
    /// which their callers have not dropped yet. What is left behaves the
    /// same.
    fn empty_dead(&mut self) {
        for (_, socket) in self.sockets.iter_mut() {
            if let Socket::Tcp(socket) = socket
                && socket.state() == tcp::State::Closed
                && !socket.can_recv()
            {
                let none = || tcp::SocketBuffer::new(Vec::new());
                *socket = tcp::Socket::new(none(), none());
            }
        }
    }

    /// Start connecting to `address` on `port`.
    pub fn tcp_connect(&mut self, address: Ipv4Address, port: u16) -> Result<SocketHandle, String> {
        if self.settings.is_none() {
            return Err("the network stack has no address yet".into());
        }
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; TCP_RX_BUFFER]),
            tcp::SocketBuffer::new(vec![0; TCP_TX_BUFFER]),
        );
        socket.set_timeout(Some(TCP_TIMEOUT));
        let local = self.local_port();
        socket
            .connect(self.iface.context(), (IpAddress::Ipv4(address), port), local)
            .map_err(|e| format!("cannot connect to {address}:{port}: {e}"))?;
        let handle = self.add(socket)?;
        self.poll()?;
        Ok(handle)
    }

    /// Take connections on `port`.
    pub fn tcp_listen(&mut self, port: u16) -> Result<Listener, String> {
        self.poll()?;
        if port == 0 || EPHEMERAL.contains(&port) {
            return Err(format!("port {port} is not one to listen on"));
        }
        if self.listening_on.contains(&port) {
            return Err(format!("something listens on port {port} already"));
        }
        let mut sockets = [SocketHandle::default(); BACKLOG];
        for at in 0..BACKLOG {
            match self.add(listening(port)) {
                Ok(handle) => sockets[at] = handle,
                Err(e) => {
                    for &handle in &sockets[..at] {
                        self.sockets.remove(handle);
                    }
                    return Err(e);
                }
            }
        }
        self.listening_on.push(port);
        Ok(Listener { port, sockets })
    }

    /// Whether `tcp_accept` has a connection.
    pub fn tcp_called(&mut self, listener: &Listener) -> bool {
        listener.sockets.iter().any(|&handle| self.accepted(handle)) && self.has_room_for_call()
    }

    /// Whether another connection from outside may be accepted. If not, make
    /// room for the next time: a connection that its caller dropped is reset
    /// rather than given time to close.
    fn has_room_for_call(&mut self) -> bool {
        let is_full = |stack: &Self| {
            stack.incoming.len() >= MAX_INCOMING
                || stack.open_sockets() >= MAX_SOCKETS
                || stack.sockets.iter().count() >= MAX_HANDLES
        };
        if !is_full(self) {
            return true;
        }
        self.empty_dead();
        let incoming = &self.incoming;
        if let Some((_, reset_at)) = self.closing.iter_mut().find(|(h, _)| incoming.contains(h)) {
            *reset_at = 0;
        }
        !is_full(self)
    }

    /// Whether a listener's socket has a connection.
    fn accepted(&mut self, handle: SocketHandle) -> bool {
        !matches!(
            self.tcp(handle).state(),
            tcp::State::Listen | tcp::State::SynReceived | tcp::State::Closed
        )
    }

    /// A connection that came in, if one has.
    pub fn tcp_accept(&mut self, listener: &mut Listener) -> Result<Option<SocketHandle>, String> {
        for at in 0..BACKLOG {
            let handle = listener.sockets[at];
            if self.tcp(handle).state() == tcp::State::Closed {
                // Its peer gave up before it was accepted.
                *self.tcp(handle) = listening(listener.port);
            } else if self.accepted(handle) {
                // If there is no room, the connection waits until there is.
                if !self.has_room_for_call() {
                    return Ok(None);
                }
                listener.sockets[at] = self.add(listening(listener.port))?;
                self.incoming.push(handle);
                let socket = self.tcp(handle);
                socket.set_timeout(Some(TCP_TIMEOUT));
                socket.set_keep_alive(Some(KEEP_ALIVE));
                return Ok(Some(handle));
            }
        }
        Ok(None)
    }

    /// Who the connection is from.
    pub fn tcp_peer(&mut self, handle: SocketHandle) -> Option<(Ipv4Address, u16)> {
        let IpEndpoint { addr, port } = self.tcp(handle).remote_endpoint()?;
        let IpAddress::Ipv4(address) = addr;
        Some((address, port))
    }

    /// Take no more connections, and reset those that were not accepted.
    pub fn tcp_unlisten(&mut self, listener: &Listener) {
        self.listening_on.retain(|&port| port != listener.port);
        for &handle in &listener.sockets {
            self.tcp(handle).abort();
            self.closing.push((handle, 0));
        }
        // A link that fails now fails the next call too.
        let _ = self.poll();
    }

    fn tcp(&mut self, handle: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut::<tcp::Socket>(handle)
    }

    /// Whether the connection is established, or an error if it never will
    /// be.
    pub fn tcp_established(&mut self, handle: SocketHandle) -> Result<bool, String> {
        match self.tcp(handle).state() {
            state if connecting(state) => Ok(false),
            tcp::State::Closed => Err("the connection was refused, or timed out".into()),
            _ => Ok(true),
        }
    }

    /// Whether `tcp_send` has room for some bytes, or fails.
    pub fn tcp_has_room(&mut self, handle: SocketHandle) -> bool {
        let socket = self.tcp(handle);
        socket.can_send() || !socket.may_send() && !connecting(socket.state())
    }

    /// Queue as much of `bytes` as fits.
    pub fn tcp_send(&mut self, handle: SocketHandle, bytes: &[u8]) -> Result<usize, String> {
        self.poll()?;
        let socket = self.tcp(handle);
        if !socket.can_send() {
            if socket.may_send() || connecting(socket.state()) {
                return Ok(0);
            }
            return Err("the connection is closed".into());
        }
        let sent = socket.send_slice(bytes).map_err(|e| e.to_string())?;
        // The bytes are queued, so the caller must not send them again: a
        // link that fails now fails the next call instead.
        let _ = self.poll();
        Ok(sent)
    }

    /// Whether `tcp_receive` has something to return, after taking in what
    /// arrived.
    pub fn tcp_arrived(&mut self, handle: SocketHandle) -> Result<bool, String> {
        self.poll()?;
        if !self.tcp_ready(handle) && self.take_arrived()? {
            self.poll()?;
        }
        Ok(self.tcp_ready(handle))
    }

    /// Whether the connection has bytes to read, or none will come.
    pub fn tcp_ready(&mut self, handle: SocketHandle) -> bool {
        let socket = self.tcp(handle);
        socket.can_recv() || !socket.may_recv() && !connecting(socket.state())
    }

    /// Up to `max` of the bytes that arrived. `None` at the end.
    pub fn tcp_receive(&mut self, handle: SocketHandle, max: usize) -> Result<Option<Vec<u8>>, String> {
        let socket = self.tcp(handle);
        if !socket.can_recv() {
            if socket.may_recv() || connecting(socket.state()) {
                return Ok(Some(Vec::new()));
            }
            return Ok(None);
        }
        let mut bytes = vec![0; max.min(TCP_RX_BUFFER)];
        let len = socket.recv_slice(&mut bytes).map_err(|e| e.to_string())?;
        bytes.truncate(len);
        // Tell the peer there is room again. The bytes are out of the
        // socket, so they go to the caller: a link that fails now fails
        // the next call instead.
        let _ = self.poll();
        Ok(Some(bytes))
    }

    /// Close the sending side, once everything queued is sent.
    pub fn tcp_close(&mut self, handle: SocketHandle) -> Result<(), String> {
        self.tcp(handle).close();
        self.poll()
    }

    /// The connection's caller is done with it: close it, and reset it if
    /// it has not closed in a while.
    pub fn tcp_drop(&mut self, handle: SocketHandle) {
        self.tcp(handle).close();
        let reset_at = self.link.now_ns().saturating_add(LINGER_NS);
        self.closing.push((handle, reset_at));
        // A link that fails now fails the next call too.
        let _ = self.poll();
    }

    /// A UDP socket on a fresh local port.
    pub fn udp_bind(&mut self) -> Result<SocketHandle, String> {
        let buffer =
            || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; UDP_PACKETS], vec![0; UDP_BUFFER]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        let port = self.local_port();
        socket.bind(port).map_err(|e| e.to_string())?;
        self.add(socket)
    }

    fn udp(&mut self, handle: SocketHandle) -> &mut udp::Socket<'static> {
        self.sockets.get_mut::<udp::Socket>(handle)
    }

    /// Send `data` to `address` on `port`.
    pub fn udp_send(
        &mut self,
        handle: SocketHandle,
        address: Ipv4Address,
        port: u16,
        data: &[u8],
    ) -> Result<(), String> {
        if self.settings.is_none() {
            return Err("the network stack has no address yet".into());
        }
        let endpoint = IpEndpoint::new(IpAddress::Ipv4(address), port);
        self.udp(handle)
            .send_slice(data, endpoint)
            .map_err(|e| format!("cannot send to {endpoint}: {e}"))?;
        self.poll()
    }

    /// Whether a datagram arrived.
    pub fn udp_ready(&mut self, handle: SocketHandle) -> bool {
        self.udp(handle).can_recv()
    }

    /// A datagram that arrived, and where it came from.
    pub fn udp_receive(
        &mut self,
        handle: SocketHandle,
    ) -> Result<Option<(Ipv4Address, u16, Vec<u8>)>, String> {
        match self.udp(handle).recv() {
            Ok((data, meta)) => match meta.endpoint.addr {
                IpAddress::Ipv4(address) => Ok(Some((address, meta.endpoint.port, data.to_vec()))),
            },
            Err(udp::RecvError::Exhausted) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The caller is done with the socket.
    pub fn udp_drop(&mut self, handle: SocketHandle) {
        self.udp(handle).close();
        self.sockets.remove(handle);
    }
}

/// A socket that waits for a connection on `port`.
fn listening(port: u16) -> tcp::Socket<'static> {
    let mut socket = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; TCP_RX_BUFFER]),
        tcp::SocketBuffer::new(vec![0; TCP_TX_BUFFER]),
    );
    socket.set_timeout(Some(CALL_TIMEOUT));
    socket.set_keep_alive(Some(CALL_KEEP_ALIVE));
    socket
        .listen(port)
        .expect("a new socket, and a port that is not 0");
    socket
}

/// Whether a connection in `state` is over, as far as its socket goes.
fn closed(state: tcp::State) -> bool {
    matches!(state, tcp::State::Closed | tcp::State::TimeWait)
}

/// Whether a connection in `state` is still being set up.
fn connecting(state: tcp::State) -> bool {
    matches!(state, tcp::State::SynSent | tcp::State::SynReceived)
}
