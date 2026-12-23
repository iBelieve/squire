//! The stack against a simulated network: a second smoltcp interface, with
//! a TCP echo server and a UDP echo server, on the other end of the link,
//! and a simulated clock that runs only while the stack waits.

use crate::net::{Net, WAIT_NS};
use crate::stack::{Link, Settings, Stack};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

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
    /// Whether TCP frames to the server get lost.
    loses_tcp: bool,
    /// How many more frames the link has room for.
    room: usize,
    /// Whether frames for nobody keep coming, one each millisecond.
    noisy: bool,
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
            loses_tcp: false,
            room: usize::MAX,
            noisy: false,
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

    fn send(&mut self, frame: &[u8]) -> Result<bool, String> {
        if !self.up {
            return Err("the link is down".into());
        }
        if self.room == 0 {
            return Ok(false);
        }
        self.room -= 1;
        let is_tcp = frame[12..14] == [0x08, 0x00] && frame[23] == 6;
        if is_tcp && self.loses_tcp {
            return Ok(true);
        }
        self.wire.to_server.push_back(frame.to_vec());
        Ok(true)
    }

    fn receive(&mut self) -> Result<Vec<Vec<u8>>, String> {
        self.serve();
        if self.noisy {
            self.now_ns += 1_000_000;
            self.wire.to_client.push(vec![0xff; 60]);
        }
        Ok(std::mem::take(&mut self.wire.to_client))
    }

    async fn arrival(stack: &RefCell<Stack<Self>>, timeout_ns: u64) -> Result<(), String> {
        // The other calls run meanwhile.
        let mut waited = false;
        std::future::poll_fn(|_| {
            if std::mem::replace(&mut waited, true) {
                return Poll::Ready(());
            }
            Poll::Pending
        })
        .await;
        let mut stack = stack.borrow_mut();
        let network = stack.link_mut();
        network.serve();
        if network.wire.to_client.is_empty() {
            // Nothing came: the time passes (a millisecond at least, so
            // the wait ends).
            network.now_ns += timeout_ns.max(1_000_000);
            network.serve();
        }
        Ok(())
    }

    fn log(&self, _: &str) {}
}

/// Poll `futures` in turn until all are done, and return what they gave.
fn all<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut futures: Vec<_> = futures.into_iter().map(Box::pin).collect();
    let mut results: Vec<_> = futures.iter().map(|_| None).collect();
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..100_000 {
        for (future, result) in futures.iter_mut().zip(&mut results) {
            if result.is_none()
                && let Poll::Ready(value) = future.as_mut().poll(&mut cx)
            {
                *result = Some(value);
            }
        }
        if results.iter().all(Option::is_some) {
            return results.into_iter().flatten().collect();
        }
    }
    panic!("they never end");
}

fn one<F: Future>(future: F) -> F::Output {
    all(vec![pin!(future)]).remove(0)
}

/// A stack whose calls are made one at a time.
struct Single(Net<Network>);

impl Single {
    fn stack(&mut self) -> &mut Stack<Network> {
        self.0.stack.get_mut()
    }

    fn link_mut(&mut self) -> &mut Network {
        self.stack().link_mut()
    }

    fn tcp_connect(&mut self, address: Ipv4Address, port: u16) -> Result<SocketHandle, String> {
        self.stack().tcp_connect(address, port)
    }

    fn tcp_established(&mut self, handle: SocketHandle) -> Result<bool, String> {
        one(self.0.tcp_established(handle))
    }

    fn tcp_send(&mut self, handle: SocketHandle, bytes: &[u8]) -> Result<usize, String> {
        self.stack().tcp_send(handle, bytes)
    }

    fn tcp_arrived(&mut self, handle: SocketHandle) -> Result<bool, String> {
        self.stack().tcp_arrived(handle)
    }

    fn tcp_receive(&mut self, handle: SocketHandle, max: usize) -> Result<Option<Vec<u8>>, String> {
        one(self.0.tcp_receive(handle, max))
    }

    fn tcp_close(&mut self, handle: SocketHandle) -> Result<(), String> {
        self.stack().tcp_close(handle)
    }

    fn tcp_drop(&mut self, handle: SocketHandle) {
        self.stack().tcp_drop(handle);
    }

    fn udp_bind(&mut self) -> Result<SocketHandle, String> {
        self.stack().udp_bind()
    }

    fn udp_send(
        &mut self,
        handle: SocketHandle,
        address: Ipv4Address,
        port: u16,
        data: &[u8],
    ) -> Result<(), String> {
        self.stack().udp_send(handle, address, port, data)
    }

    fn udp_receive(&mut self, handle: SocketHandle) -> Result<Option<(Ipv4Address, u16, Vec<u8>)>, String> {
        one(self.0.udp_receive(handle))
    }

    fn udp_drop(&mut self, handle: SocketHandle) {
        self.stack().udp_drop(handle);
    }
}

fn stack() -> Single {
    let settings = Settings {
        address: Ipv4Cidr::new(CLIENT, 24),
        gateway: None,
        dns_servers: Vec::new(),
    };
    Single(Net::new(Stack::with_settings(
        Network::new(),
        [2, 0, 0, 0, 0, 1],
        0x1234_5678_9abc_def0,
        settings,
    )))
}

/// Call `f` until it returns something, as a caller does wait after wait,
/// at most 100 times.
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
    // Time passes, a second per call, past the linger time.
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
fn a_call_gives_up_after_a_while() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    // Nothing to receive: the call gives up, empty-handed.
    let before = stack.link_mut().now_ns;
    assert_eq!(stack.tcp_receive(connection, 16).unwrap(), Some(Vec::new()));
    let waited = stack.link_mut().now_ns - before;
    assert!(waited >= WAIT_NS, "waited {waited} ns");
    assert!(waited < WAIT_NS + 100_000_000, "waited {waited} ns");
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
    assert!(waited < 10_000_000, "waited {waited} ns");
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
fn full_connection(stack: &mut Single) -> SocketHandle {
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
fn read_on(stack: &mut Single, connection: SocketHandle) {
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
    let mut stack = Single(Net::new(Stack::new(Network::new(), [2, 0, 0, 0, 0, 1], 1)));
    // No DHCP server on this network.
    assert_eq!(one(stack.0.settings()).unwrap(), None);
    assert_eq!(
        stack.tcp_connect(SERVER, 7).unwrap_err(),
        "the network stack has no address yet"
    );
}

#[test]
fn a_call_that_waits_does_not_hold_up_another() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    let socket = stack.udp_bind().unwrap();
    stack.udp_send(socket, SERVER, 53, b"abc").unwrap();
    let before = stack.link_mut().now_ns;
    let net = &stack.0;
    let now = || net.stack.borrow().now_ns();
    // The first listens for both, and the server says nothing to it.
    let tcp = async {
        assert_eq!(net.tcp_receive(connection, 16).await.unwrap(), Some(Vec::new()));
        now()
    };
    let udp = async {
        assert_eq!(net.udp_receive(socket).await.unwrap().unwrap().2, b"cba");
        now()
    };
    let done = all::<std::pin::Pin<Box<dyn Future<Output = u64>>>>(vec![Box::pin(tcp), Box::pin(udp)]);
    assert!(done[0] - before >= WAIT_NS, "the first gave up early: {done:?}");
    assert!(done[1] - before < 10_000_000, "the second had to wait: {done:?}");
}

#[test]
fn when_the_call_that_listens_returns_another_does() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    let socket = stack.udp_bind().unwrap();
    stack.udp_send(socket, SERVER, 53, b"abc").unwrap();
    let net = &stack.0;
    let udp = async {
        assert!(net.udp_receive(socket).await.unwrap().is_some());
        // Now something for the other.
        assert_eq!(net.stack.borrow_mut().tcp_send(connection, b"def"), Ok(3));
    };
    let tcp = async {
        assert_eq!(net.tcp_receive(connection, 16).await.unwrap().unwrap(), b"def");
    };
    all::<std::pin::Pin<Box<dyn Future<Output = ()>>>>(vec![Box::pin(udp), Box::pin(tcp)]);
}

#[test]
fn frames_wait_for_room_on_the_link() {
    let mut stack = stack();
    stack.link_mut().listen();
    stack.link_mut().room = 0;
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    assert!(!stack.tcp_established(connection).unwrap());
    stack.link_mut().room = usize::MAX;
    assert!(stack.tcp_established(connection).unwrap());
}

/// Connect the simulated server to the stack, on port 22.
fn call_in(stack: &mut Single) {
    let network = stack.link_mut();
    network
        .sockets
        .get_mut::<tcp::Socket>(network.tcp)
        .connect(network.iface.context(), (IpAddress::Ipv4(CLIENT), 22), 50000)
        .unwrap();
}

#[test]
fn a_connection_from_outside_is_accepted() {
    let mut stack = stack();
    let port = RefCell::new(stack.stack().tcp_listen(22).unwrap());
    assert!(stack.stack().tcp_listen(22).is_err());
    assert_eq!(one(stack.0.tcp_accept(&port)).unwrap(), None);
    call_in(&mut stack);
    let connection = until(|| one(stack.0.tcp_accept(&port)));
    assert_eq!(stack.stack().tcp_peer(connection), Some((SERVER, 50000)));
    // The far end echoes.
    stack.tcp_send(connection, b"hello").unwrap();
    let echo = until(|| Ok(stack.tcp_receive(connection, 16)?.filter(|b| !b.is_empty())));
    assert_eq!(echo, b"hello");
    // It is quiet for minutes, but there.
    let start = stack.link_mut().now_ns;
    while stack.link_mut().now_ns < start + 100_000_000_000 {
        assert_eq!(stack.tcp_receive(connection, 16).unwrap(), Some(Vec::new()));
    }
    // And the port takes the next one.
    stack.tcp_drop(connection);
    let network = stack.link_mut();
    network.sockets.get_mut::<tcp::Socket>(network.tcp).abort();
    one(stack.0.tcp_accept(&port)).unwrap();
    call_in(&mut stack);
    until(|| one(stack.0.tcp_accept(&port)));
}

#[test]
fn a_port_that_is_dropped_refuses() {
    let mut stack = stack();
    let port = stack.stack().tcp_listen(22).unwrap();
    stack.stack().tcp_unlisten(&port);
    call_in(&mut stack);
    let port = RefCell::new(stack.stack().tcp_listen(23).unwrap());
    assert_eq!(one(stack.0.tcp_accept(&port)).unwrap(), None);
    let network = stack.link_mut();
    let state = network.sockets.get_mut::<tcp::Socket>(network.tcp).state();
    assert_eq!(state, tcp::State::Closed);
}

/// Call in from `port`, with a new socket: the far end forgets the last one.
fn call_again(stack: &mut Single, port: u16) {
    let network = stack.link_mut();
    let buffer = || tcp::SocketBuffer::new(vec![0; 4096]);
    let mut socket = tcp::Socket::new(buffer(), buffer());
    socket
        .connect(network.iface.context(), (IpAddress::Ipv4(CLIENT), 22), port)
        .unwrap();
    *network.sockets.get_mut::<tcp::Socket>(network.tcp) = socket;
}

#[test]
fn a_port_can_be_listened_on_again_while_its_connections_are_open() {
    let mut stack = stack();
    let port = RefCell::new(stack.stack().tcp_listen(22).unwrap());
    call_in(&mut stack);
    let connection = until(|| one(stack.0.tcp_accept(&port)));
    stack.stack().tcp_unlisten(&port.borrow());
    let port = RefCell::new(stack.stack().tcp_listen(22).unwrap());
    stack.tcp_send(connection, b"hello").unwrap();
    call_again(&mut stack, 50001);
    until(|| one(stack.0.tcp_accept(&port)));
}

#[test]
fn connections_from_outside_leave_sockets_for_others() {
    let mut stack = stack();
    let port = RefCell::new(stack.stack().tcp_listen(22).unwrap());
    let accepted: Vec<_> = (0..16)
        .map(|i| {
            call_again(&mut stack, 50000 + i);
            until(|| one(stack.0.tcp_accept(&port)))
        })
        .collect();
    call_again(&mut stack, 51000);
    assert_eq!(one(stack.0.tcp_accept(&port)).unwrap(), None);
    stack.tcp_connect(SERVER, 7).unwrap();
    // The next has to wait only until one of them is dropped, not until its
    // peer, which is gone, agreed to close.
    let start = stack.link_mut().now_ns;
    stack.tcp_drop(accepted[0]);
    until(|| one(stack.0.tcp_accept(&port)));
    assert!(stack.link_mut().now_ns < start + 5_000_000_000);
}

#[test]
fn half_open_connections_do_not_keep_others_out_for_long() {
    let mut stack = stack();
    let port = RefCell::new(stack.stack().tcp_listen(22).unwrap());
    // Nobody answers what the stack answers.
    stack.link_mut().loses_tcp = true;
    for i in 0..4 {
        call_again(&mut stack, 50000 + i);
        assert_eq!(one(stack.0.tcp_accept(&port)).unwrap(), None);
    }
    stack.link_mut().loses_tcp = false;
    let start = stack.link_mut().now_ns;
    let found = until(|| {
        call_again(&mut stack, 51000);
        one(stack.0.tcp_accept(&port))
    });
    assert_eq!(stack.stack().tcp_peer(found), Some((SERVER, 51000)));
    assert!(stack.link_mut().now_ns < start + 6_000_000_000);
}

#[test]
fn frames_that_keep_coming_do_not_hold_up_the_other_calls() {
    let mut stack = stack();
    let silent = stack.udp_bind().unwrap();
    stack.link_mut().noisy = true;
    let before = stack.link_mut().now_ns;
    let net = &stack.0;
    let now = || net.stack.borrow().now_ns();
    let first = async {
        assert!(net.udp_receive(silent).await.unwrap().is_none());
        now()
    };
    let second = async { now() };
    let done = all::<std::pin::Pin<Box<dyn Future<Output = u64>>>>(vec![Box::pin(first), Box::pin(second)]);
    assert!(done[0] - before >= WAIT_NS, "the first gave up early: {done:?}");
    assert!(done[1] - before < WAIT_NS / 5, "the second had to wait: {done:?}");
}

#[test]
fn a_closed_connection_is_known_while_another_call_listens() {
    let mut stack = stack();
    stack.link_mut().listen();
    let connection = stack.tcp_connect(SERVER, 7).unwrap();
    until(|| Ok(stack.tcp_established(connection)?.then_some(())));
    let silent = stack.udp_bind().unwrap();
    let net = &stack.0;
    let mut waits = pin!(net.udp_receive(silent));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(waits.as_mut().poll(&mut cx).is_pending());
    assert!(net.stack.borrow().listening);
    assert_eq!(net.tcp_take(connection, 1), Ok(Some(Vec::new())));
    {
        let mut stack = net.stack.borrow_mut();
        let network = stack.link_mut();
        network.sockets.get_mut::<tcp::Socket>(network.tcp).close();
    }
    assert_eq!(net.tcp_take(connection, 1), Ok(None));
}

#[test]
fn replies_do_not_pile_up_while_the_link_takes_none() {
    let mut stack = stack();
    // The two know each other's addresses after this.
    let socket = stack.udp_bind().unwrap();
    stack.udp_send(socket, SERVER, 53, b"abc").unwrap();
    until(|| stack.udp_receive(socket));
    stack.link_mut().room = 0;
    for _ in 0..200 {
        // To a port nobody has, which the stack answers with an error.
        let network = stack.link_mut();
        let server = network.sockets.get_mut::<udp::Socket>(network.udp);
        server.send_slice(b"abc", (IpAddress::Ipv4(CLIENT), 9)).unwrap();
        stack.stack().take_arrived().unwrap();
        stack.stack().poll().unwrap();
    }
    let network = stack.link_mut();
    network.room = usize::MAX;
    network.wire.to_server.clear();
    stack.stack().poll().unwrap();
    let sent = stack.link_mut().wire.to_server.len();
    assert!((1..=33).contains(&sent), "sent {sent}");
}
