//! The stack against a simulated network: a second smoltcp interface, with
//! a TCP echo server and a UDP echo server, on the other end of the link,
//! and a simulated clock that runs only while the stack waits.

use crate::stack::{Link, Stack};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};
use std::collections::VecDeque;

const CLIENT: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);
const SERVER: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);

/// The far end's frames.
#[derive(Default)]
struct Wire {
    to_server: VecDeque<Vec<u8>>,
    to_client: Vec<Vec<u8>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push(frame);
        result
    }
}

impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        let frame = self.to_server.pop_front()?;
        Some((Rx(frame), Tx(&mut self.to_client)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.to_client))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
}

/// The link: a server on the other end, and the time.
struct Network {
    now_ns: u64,
    wire: Wire,
    iface: Interface,
    sockets: SocketSet<'static>,
    tcp: SocketHandle,
    udp: SocketHandle,
    /// Whether the TCP server is listening (otherwise it refuses).
    listening: bool,
    /// Whether frames get through.
    up: bool,
}

impl Network {
    fn new() -> Self {
        let mut wire = Wire::default();
        let config = Config::new(HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 2])));
        let mut iface = Interface::new(config, &mut wire, Instant::ZERO);
        iface.update_ip_addrs(|addrs| addrs.push(IpCidr::new(IpAddress::Ipv4(SERVER), 24)).unwrap());
        let mut sockets = SocketSet::new(Vec::new());
        let tcp = sockets.add(tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 4096]),
            tcp::SocketBuffer::new(vec![0; 4096]),
        ));
        let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 4096]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket.bind(53).unwrap();
        let udp = sockets.add(socket);
        Network {
            now_ns: 0,
            wire,
            iface,
            sockets,
            tcp,
            udp,
            listening: false,
            up: true,
        }
    }

    fn listen(&mut self) {
        self.sockets.get_mut::<tcp::Socket>(self.tcp).listen(7).unwrap();
        self.listening = true;
    }

    /// Let the server handle what it got, and echo what came in.
    fn serve(&mut self) {
        let now = Instant::from_micros((self.now_ns / 1000) as i64);
        for _ in 0..4 {
            self.iface.poll(now, &mut self.wire, &mut self.sockets);
            let socket = self.sockets.get_mut::<tcp::Socket>(self.tcp);
            if socket.can_recv() && socket.can_send() {
                let mut bytes = [0; 512];
                let len = socket.recv_slice(&mut bytes).unwrap();
                socket.send_slice(&bytes[..len]).unwrap();
            } else if self.listening && !socket.may_recv() && socket.state() == tcp::State::CloseWait {
                socket.close();
            }
            let socket = self.sockets.get_mut::<udp::Socket>(self.udp);
            if let Ok((data, meta)) = socket.recv() {
                let reply: Vec<u8> = data.iter().rev().copied().collect();
                socket.send_slice(&reply, meta.endpoint).unwrap();
            }
        }
    }
}

impl Link for Network {
    fn now_ns(&self) -> u64 {
        self.now_ns
    }

    fn send(&mut self, frame: Vec<u8>) -> Result<(), String> {
        if !self.up {
            return Err("the link is down".into());
        }
        self.wire.to_server.push_back(frame);
        Ok(())
    }

    fn receive(&mut self, timeout_ns: u64) -> Result<Vec<Vec<u8>>, String> {
        self.serve();
        if self.wire.to_client.is_empty() {
            // Nothing came: the time passes (a millisecond at least, so
            // the stack's slice ends).
            self.now_ns += timeout_ns.clamp(1_000_000, 100_000_000);
            self.serve();
        }
        Ok(std::mem::take(&mut self.wire.to_client))
    }

    fn log(&self, _: &str) {}
}

fn stack() -> Stack<Network> {
    with_address(&format!("{CLIENT}/24")).unwrap()
}

fn with_address(address: &str) -> Result<Stack<Network>, String> {
    let seed = 0x1234_5678_9abc_def0;
    Stack::with_address(Network::new(), [2, 0, 0, 0, 0, 1], seed, address)
}

#[test]
fn a_fixed_address_has_a_prefix_length() {
    let settings = with_address("192.168.2.250/24")
        .unwrap()
        .settings()
        .unwrap()
        .unwrap();
    assert_eq!(settings.address.to_string(), "192.168.2.250/24");
    assert_eq!((settings.gateway, settings.dns_servers), (None, Vec::new()));
    for wrong in ["", "192.168.2.250", "192.168.2.250/33", "example.com/24"] {
        let error = with_address(wrong).err().unwrap();
        assert!(error.contains("is not like 192.168.2.250/24"), "{wrong}: {error}");
    }
}

/// Call `f` until it returns something, as a caller does slice after
/// slice, at most 100 times.
fn until<T>(mut f: impl FnMut() -> Result<Option<T>, String>) -> T {
    for _ in 0..100 {
        if let Some(value) = f().unwrap() {
            return value;
        }
    }
    panic!("gave up waiting");
}

#[test]
fn a_tcp_connection_carries_bytes_both_ways_and_closes() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    let mut sent = 0;
    let message = b"hello over smoltcp";
    while sent < message.len() {
        sent += stack.tcp_send(connection, &message[sent..]).unwrap();
    }
    let mut echoed = Vec::new();
    while echoed.len() < message.len() {
        let bytes = stack.tcp_receive(connection, 1024).unwrap().expect("open");
        echoed.extend(bytes);
    }
    assert_eq!(echoed, message);

    // We close our side, the server closes its own: the end.
    stack.tcp_close(connection).unwrap();
    until(|| Ok(stack.tcp_receive(connection, 1024)?.is_none().then_some(())));
    stack.tcp_drop(connection);
}

#[test]
fn a_dropped_connection_that_never_closes_is_reset() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    // The server never closes its side.
    stack.link_mut().listening = false;
    stack.tcp_drop(connection);
    let socket = stack.udp_bind().unwrap();
    // Time passes, a slice per call, past the linger time.
    for _ in 0..300 {
        stack.udp_receive(socket).unwrap();
    }
    let network = stack.link_mut();
    let state = network.sockets.get_mut::<tcp::Socket>(network.tcp).state();
    assert_eq!(state, tcp::State::Closed, "the server got no reset");
    // And the socket is gone.
    let sockets: Vec<_> = (1..crate::stack::MAX_SOCKETS)
        .map(|_| stack.udp_bind().unwrap())
        .collect();
    assert_eq!(sockets.len(), crate::stack::MAX_SOCKETS - 1);
}

#[test]
fn a_refused_connection_is_an_error() {
    let mut stack = stack();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    let error = until(|| match stack.tcp_established(connection) {
        Ok(false) => Ok(None),
        Ok(true) => panic!("connected to nobody"),
        Err(e) => Ok(Some(e)),
    });
    assert_eq!(error, "the connection was refused, or timed out");
}

#[test]
fn every_call_returns_within_a_slice() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    // Nothing to receive: the call gives up after a slice, empty-handed.
    let before = stack.link_mut().now_ns;
    assert_eq!(stack.tcp_receive(connection, 16).unwrap(), Some(Vec::new()));
    let waited = stack.link_mut().now_ns - before;
    assert!(waited >= crate::stack::SLICE_NS, "waited {waited} ns");
    assert!(
        waited < 2 * crate::stack::SLICE_NS + 100_000_000,
        "waited {waited} ns"
    );
}

#[test]
fn what_arrived_is_known_without_waiting() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    let before = stack.link_mut().now_ns;
    assert!(!stack.tcp_arrived(connection).unwrap());
    let waited = stack.link_mut().now_ns - before;
    assert!(waited < crate::stack::SLICE_NS, "waited {waited} ns");
    // Bytes.
    stack.tcp_send(connection, b"abc").unwrap();
    until(|| Ok(stack.tcp_arrived(connection)?.then_some(())));
    assert_eq!(stack.tcp_receive(connection, 16).unwrap().unwrap(), b"abc");
    assert!(!stack.tcp_arrived(connection).unwrap());
    // The end.
    let network = stack.link_mut();
    network.sockets.get_mut::<tcp::Socket>(network.tcp).close();
    until(|| Ok(stack.tcp_arrived(connection)?.then_some(())));
    assert_eq!(stack.tcp_receive(connection, 16).unwrap(), None);
}

#[test]
fn an_unused_connection_ends_after_a_while() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    stack.tcp_send(connection, b"abc").unwrap();
    until(|| Ok(stack.tcp_arrived(connection)?.then_some(())));
    stack.tcp_receive(connection, 16).unwrap();
    stack.link_mut().now_ns += 25_000_000_000;
    assert!(!stack.tcp_arrived(connection).unwrap());
    // TCP_TIMEOUT without a word from the peer.
    stack.link_mut().now_ns += 10_000_000_000;
    assert!(stack.tcp_arrived(connection).unwrap());
    assert_eq!(stack.tcp_receive(connection, 16).unwrap(), None);
}

/// A connection whose server has sent more than there is room for.
fn full_connection(stack: &mut Stack<Network>) -> SocketHandle {
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    let other = stack.udp_bind().unwrap();
    for _ in 0..100 {
        let network = stack.link_mut();
        let _ = network
            .sockets
            .get_mut::<tcp::Socket>(network.tcp)
            .send_slice(&[7; 4096]);
        stack.udp_receive(other).unwrap();
    }
    stack.udp_drop(other);
    connection
}

/// Read what a [`full_connection`] has, and what the server sends then.
fn read_on(stack: &mut Stack<Network>, connection: SocketHandle) {
    let mut len = 0;
    while len < 64 * 1024 + 4096 {
        let bytes = until(|| {
            let bytes = stack.tcp_receive(connection, 16 * 1024)?.expect("still open");
            Ok((!bytes.is_empty()).then_some(bytes))
        });
        len += bytes.len();
    }
}

#[test]
fn a_slow_reader_loses_nothing_while_the_stack_runs() {
    let mut stack = stack();
    let connection = full_connection(&mut stack);
    let other = stack.udp_bind().unwrap();
    let start = stack.link_mut().now_ns;
    while stack.link_mut().now_ns < start + 200_000_000_000 {
        stack.udp_receive(other).unwrap();
    }
    read_on(&mut stack, connection);
}

#[test]
fn a_slow_reader_loses_nothing_while_the_stack_rests() {
    let mut stack = stack();
    let connection = full_connection(&mut stack);
    stack.link_mut().now_ns += 200_000_000_000;
    read_on(&mut stack, connection);
}

#[test]
fn a_slow_reader_s_connection_can_time_out_later() {
    let mut stack = stack();
    let connection = full_connection(&mut stack);
    read_on(&mut stack, connection);
    until(|| {
        Ok(stack
            .tcp_receive(connection, 16 * 1024)?
            .unwrap()
            .is_empty()
            .then_some(()))
    });
    // Once more when it is no longer spared, and then it is unused.
    for _ in 0..2 {
        stack.link_mut().now_ns += 35_000_000_000;
        stack.tcp_arrived(connection).unwrap();
    }
    assert_eq!(stack.tcp_receive(connection, 16).unwrap(), None);
}

#[test]
fn what_came_while_the_stack_rested_counts() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    let network = stack.link_mut();
    network.serve();
    network.now_ns += 20_000_000_000;
    network
        .sockets
        .get_mut::<tcp::Socket>(network.tcp)
        .send_slice(b"abc")
        .unwrap();
    network.serve();
    network.now_ns += 20_000_000_000;
    assert_eq!(stack.tcp_receive(connection, 16).unwrap().unwrap(), b"abc");
    // And the connection still works.
    stack.tcp_send(connection, b"def").unwrap();
    let echo = until(|| Ok(stack.tcp_receive(connection, 16)?.filter(|b| !b.is_empty())));
    assert_eq!(echo, b"def");
}

#[test]
fn connections_that_are_over_make_room() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    for _ in 1..crate::stack::MAX_SOCKETS {
        stack.udp_bind().unwrap();
    }
    assert!(stack.udp_bind().unwrap_err().contains("sockets open already"));
    // It times out, and its caller still has it.
    stack.link_mut().now_ns += 35_000_000_000;
    let socket = stack.udp_bind().unwrap();
    assert!(stack.udp_bind().is_err());
    assert!(stack.tcp_arrived(connection).unwrap());
    assert_eq!(stack.tcp_receive(connection, 16).unwrap(), None);
    assert!(stack.tcp_send(connection, b"abc").is_err());
    stack.tcp_drop(connection);
    stack.udp_drop(socket);
    stack.udp_bind().unwrap();
}

#[test]
fn udp_datagrams_go_both_ways() {
    let mut stack = stack();
    let socket = stack.udp_bind().unwrap();
    stack.udp_send(socket, SERVER, 53, b"abc").unwrap();
    let (address, port, data) = until(|| stack.udp_receive(socket));
    assert_eq!((address, port, data), (SERVER, 53, b"cba".to_vec()));
    stack.udp_drop(socket);
}

#[test]
fn a_failing_link_fails_the_call() {
    let mut stack = stack();
    stack.link_mut().up = false;
    let socket = stack.udp_bind().unwrap();
    assert_eq!(
        stack.udp_send(socket, SERVER, 53, b"abc"),
        Err("the link is down".into())
    );
}

#[test]
fn sockets_are_limited() {
    let mut stack = stack();
    let sockets: Vec<_> = (0..crate::stack::MAX_SOCKETS)
        .map(|_| stack.udp_bind().unwrap())
        .collect();
    assert!(stack.udp_bind().unwrap_err().contains("sockets open already"));
    stack.udp_drop(sockets[0]);
    stack.udp_bind().unwrap();
}

#[test]
fn without_an_address_nothing_connects() {
    let mut stack = Stack::new(Network::new(), [2, 0, 0, 0, 0, 1], 1);
    // No DHCP server on this network.
    assert_eq!(stack.settings().unwrap(), None);
    assert_eq!(
        stack.tcp_connect(SERVER, 7).unwrap_err(),
        "the network stack has no address yet"
    );
}
