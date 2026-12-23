//! The network stack: TCP/IP for Squire, as an ordinary component.
//!
//! It imports a
//! network driver's `squire:ethernet/link` (Ethernet frames, which init's graph
//! links to the virtio-net driver), the clock, and entropy (smoltcp picks
//! TCP sequence numbers from it, and the stack its local ports); it exports
//! `squire:net/sockets` (`system/net.sq`), TCP connections and UDP sockets
//! over IPv4, and `squire:net/listen`, connections from outside. It gets its
//! address from DHCP the first time it is used. The driver and entropy
//! are optional: on a machine without their devices, the stack is there, and
//! its calls return errors that say what is missing.
//!
//! The TCP/IP itself is [smoltcp](https://github.com/smoltcp-rs/smoltcp),
//! driven by [`stack::Stack`]. Calls that wait for the network are async, and
//! it serves others meanwhile ([`net::Net`]). There is no task in the
//! background: the stack runs while it serves calls. Between them, nothing
//! answers the network; retransmissions and the like catch up on the next
//! call.
//!
//! The stack has no notion of who may reach what: that is egress's job
//! (`components/egress`), and egress is all that init links `sockets` to,
//! besides what asks time servers for the time (`components/time`).
//! What gets `listen`, `system/init.sqd` says.

mod net;
mod stack;

wit_bindgen::generate!({
    inline: "
        package squire:netstack;

        world netstack {
          import squire:console/console@0.1.0;
          import squire:clock/clock@0.1.0;
          import squire:random/entropy@0.1.0;
          import squire:ethernet/link@0.1.0;
          export squire:net/sockets@0.1.0;
          export squire:net/listen@0.1.0;
        }
    ",
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/gen/squire-random.wit",
        "../../wit/gen/squire-ethernet.wit",
        "../../wit/gen/squire-net.wit",
    ],
    world: "squire:netstack/netstack",
    generate_all,
});

squire_optional::imports!("squire:random/entropy@0.1.0", "squire:ethernet/link@0.1.0");

use exports::squire::net::listen::{self, GuestAccepted, GuestListener};
use exports::squire::net::sockets::{
    self, Datagram, Guest, GuestTcpConnection, GuestUdpSocket, Ipv4Address, TcpConnection, UdpSocket,
};
use net::Net;
use smoltcp::iface::SocketHandle;
use smoltcp::wire::Ipv4Address as Address;
use squire::clock::clock;
use squire::console::console::print;
use squire::ethernet::link;
use squire::random::entropy;
use stack::{Listener, Stack};
use std::cell::RefCell;
use std::rc::Rc;

/// The link to the network driver, through the component's imports.
struct DriverLink;

fn driver_failed(e: String) -> String {
    format!("the network driver failed: {e}")
}

impl stack::Link for DriverLink {
    fn now_ns(&self) -> u64 {
        clock::now()
    }

    fn send(&mut self, frame: &[u8]) -> Result<bool, String> {
        link::send(frame).map_err(driver_failed)
    }

    fn receive(&mut self) -> Result<Vec<Vec<u8>>, String> {
        link::receive().map_err(driver_failed)
    }

    async fn arrival(_: &RefCell<Stack<Self>>, timeout_ns: u64) -> Result<(), String> {
        link::arrival(timeout_ns).await.map_err(driver_failed)
    }

    fn log(&self, line: &str) {
        print(line);
    }
}

thread_local! {
    static NET: RefCell<Option<Rc<Net<DriverLink>>>> = const { RefCell::new(None) };
}

/// The stack, which the first call starts.
fn net() -> Result<Rc<Net<DriverLink>>, String> {
    NET.with(|net| {
        let mut net = net.borrow_mut();
        if let Some(net) = &*net {
            return Ok(net.clone());
        }
        let mac: [u8; 6] = link::mac()?
            .try_into()
            .map_err(|_| "the network driver gave a MAC address that is not 6 bytes".to_string())?;
        let seed = entropy::read(8)?;
        let seed = u64::from_le_bytes(seed.try_into().map_err(|_| "short entropy".to_string())?);
        Ok(net
            .insert(Rc::new(Net::new(Stack::new(DriverLink, mac, seed))))
            .clone())
    })
}

/// Run `f` on the stack, which does not wait.
fn with_stack<T>(f: impl FnOnce(&mut Stack<DriverLink>) -> Result<T, String>) -> Result<T, String> {
    f(&mut net()?.stack.borrow_mut())
}

fn to_address(Ipv4Address { a, b, c, d }: Ipv4Address) -> Address {
    Address::new(a, b, c, d)
}

fn from_address(address: Address) -> Ipv4Address {
    let [a, b, c, d] = address.octets();
    Ipv4Address { a, b, c, d }
}

struct Sockets;

impl Guest for Sockets {
    type TcpConnection = Connection;
    type UdpSocket = Socket;

    async fn current_settings() -> Result<Option<sockets::Settings>, String> {
        let settings = net()?.settings().await?;
        Ok(settings.map(|settings| sockets::Settings {
            address: from_address(settings.address.address()),
            prefix_len: settings.address.prefix_len(),
            gateway: settings.gateway.map(from_address),
            dns_servers: settings.dns_servers.into_iter().map(from_address).collect(),
        }))
    }

    fn tcp_connect(address: Ipv4Address, port: u16) -> Result<TcpConnection, String> {
        let handle = with_stack(|stack| stack.tcp_connect(to_address(address), port))?;
        Ok(TcpConnection::new(Connection(handle)))
    }

    fn udp_bind() -> Result<UdpSocket, String> {
        let handle = with_stack(Stack::udp_bind)?;
        Ok(UdpSocket::new(Socket(handle)))
    }
}

/// A TCP connection: its socket in the stack.
struct Connection(SocketHandle);

impl GuestTcpConnection for Connection {
    async fn established(&self) -> Result<bool, String> {
        net()?.tcp_established(self.0).await
    }

    async fn has_room(&self) -> Result<bool, String> {
        net()?.tcp_has_room(self.0).await
    }

    fn send(&self, bytes: Vec<u8>) -> Result<u32, String> {
        with_stack(|stack| stack.tcp_send(self.0, &bytes)).map(|sent| sent as u32)
    }

    fn take(&self, max: u32) -> Result<Option<Vec<u8>>, String> {
        net()?.tcp_take(self.0, max as usize)
    }

    async fn receive(&self, max: u32) -> Result<Option<Vec<u8>>, String> {
        net()?.tcp_receive(self.0, max as usize).await
    }

    fn close(&self) -> Result<(), String> {
        with_stack(|stack| stack.tcp_close(self.0))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = with_stack(|stack| {
            stack.tcp_drop(self.0);
            Ok(())
        });
    }
}

impl listen::Guest for Sockets {
    type Listener = Port;
    type Accepted = Accepted;

    fn tcp_listen(port: u16) -> Result<listen::Listener, String> {
        let listener = with_stack(|stack| stack.tcp_listen(port))?;
        Ok(listen::Listener::new(Port(RefCell::new(listener))))
    }
}

/// A port that takes connections.
struct Port(RefCell<Listener>);

impl GuestListener for Port {
    async fn accept(&self) -> Result<Option<listen::Accepted>, String> {
        let handle = net()?.tcp_accept(&self.0).await?;
        Ok(handle.map(|handle| listen::Accepted::new(Accepted(Connection(handle)))))
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        let _ = with_stack(|stack| {
            stack.tcp_unlisten(&self.0.borrow());
            Ok(())
        });
    }
}

/// A TCP connection from outside, which works as one to outside does.
struct Accepted(Connection);

impl GuestAccepted for Accepted {
    fn peer(&self) -> Result<String, String> {
        let peer = with_stack(|stack| Ok(stack.tcp_peer(self.0.0)))?;
        peer.map(|(address, port)| format!("{address}:{port}"))
            .ok_or_else(|| "the connection is closed".into())
    }

    async fn has_room(&self) -> Result<bool, String> {
        self.0.has_room().await
    }

    fn send(&self, bytes: Vec<u8>) -> Result<u32, String> {
        self.0.send(bytes)
    }

    async fn receive(&self, max: u32) -> Result<Option<Vec<u8>>, String> {
        self.0.receive(max).await
    }

    fn close(&self) -> Result<(), String> {
        self.0.close()
    }
}

/// A UDP socket: its socket in the stack.
struct Socket(SocketHandle);

impl GuestUdpSocket for Socket {
    fn send_to(&self, address: Ipv4Address, port: u16, data: Vec<u8>) -> Result<(), String> {
        with_stack(|stack| stack.udp_send(self.0, to_address(address), port, &data))
    }

    async fn receive_from(&self) -> Result<Option<Datagram>, String> {
        let datagram = net()?.udp_receive(self.0).await?;
        Ok(datagram.map(|(address, port, data)| Datagram {
            address: from_address(address),
            port,
            data,
        }))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = with_stack(|stack| {
            stack.udp_drop(self.0);
            Ok(())
        });
    }
}

export!(Sockets);

#[cfg(test)]
mod tests;
