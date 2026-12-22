//! The network stack: TCP/IP for Squire, as an ordinary component.
//!
//! It imports a
//! network driver's `squire:ethernet/link` (Ethernet frames, which init's graph
//! links to the virtio-net driver), the clock, and entropy (smoltcp picks
//! TCP sequence numbers from it, and the stack its local ports); it exports
//! `squire:net/sockets` (`system/net.sq`): TCP connections and UDP sockets over IPv4. It gets
//! its address from DHCP the first time it is used. The driver and entropy
//! are optional: on a machine without their devices, the stack is there, and
//! its calls return errors that say what is missing.
//!
//! The TCP/IP itself is [smoltcp](https://github.com/smoltcp-rs/smoltcp),
//! driven by [`stack::Stack`]. There is no task in the background: the
//! stack runs while it serves a call, for up to a slice of time
//! ([`stack::SLICE_NS`]) per call, so that no caller holds the others up
//! for long. Between calls, nothing answers the network; retransmissions
//! and the like catch up on the next call.
//!
//! The stack has no notion of who may reach what: that is egress's job
//! (`components/egress`), and egress is all that init links to the stack.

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

use exports::squire::net::sockets::{
    self, Datagram, Guest, GuestTcpConnection, GuestUdpSocket, Ipv4Address, TcpConnection, UdpSocket,
};
use smoltcp::iface::SocketHandle;
use smoltcp::wire::Ipv4Address as Address;
use squire::clock::clock;
use squire::console::console::print;
use squire::ethernet::link;
use squire::random::entropy;
use stack::Stack;
use std::cell::RefCell;

/// The link to the network driver, through the component's imports.
struct DriverLink;

impl stack::Link for DriverLink {
    fn now_ns(&self) -> u64 {
        clock::now()
    }

    fn send(&mut self, frame: Vec<u8>) -> Result<(), String> {
        link::send(&frame).map_err(|e| format!("the network driver failed: {e}"))
    }

    fn receive(&mut self, timeout_ns: u64) -> Result<Vec<Vec<u8>>, String> {
        link::receive(timeout_ns).map_err(|e| format!("the network driver failed: {e}"))
    }

    fn log(&self, line: &str) {
        print(line);
    }
}

thread_local! {
    static STACK: RefCell<Option<Stack<DriverLink>>> = const { RefCell::new(None) };
}

/// Run `f` on the stack, starting it first if need be.
fn with_stack<T>(f: impl FnOnce(&mut Stack<DriverLink>) -> Result<T, String>) -> Result<T, String> {
    STACK.with(|stack| {
        let mut stack = stack.borrow_mut();
        if stack.is_none() {
            let mac: [u8; 6] = link::mac()?
                .try_into()
                .map_err(|_| "the network driver gave a MAC address that is not 6 bytes".to_string())?;
            let seed = entropy::read(8)?;
            let seed = u64::from_le_bytes(seed.try_into().map_err(|_| "short entropy".to_string())?);
            *stack = Some(match link::address()? {
                Some(address) => Stack::with_address(DriverLink, mac, seed, &address)?,
                None => Stack::new(DriverLink, mac, seed),
            });
        }
        f(stack.as_mut().expect("started above"))
    })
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

    fn current_settings() -> Result<Option<sockets::Settings>, String> {
        with_stack(|stack| {
            Ok(stack.settings()?.map(|settings| sockets::Settings {
                address: from_address(settings.address.address()),
                prefix_len: settings.address.prefix_len(),
                gateway: settings.gateway.map(from_address),
                dns_servers: settings.dns_servers.into_iter().map(from_address).collect(),
            }))
        })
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
    fn established(&self) -> Result<bool, String> {
        with_stack(|stack| stack.tcp_established(self.0))
    }

    fn send(&self, bytes: Vec<u8>) -> Result<u32, String> {
        with_stack(|stack| stack.tcp_send(self.0, &bytes)).map(|sent| sent as u32)
    }

    fn arrived(&self) -> Result<bool, String> {
        with_stack(|stack| stack.tcp_arrived(self.0))
    }

    fn receive(&self, max: u32) -> Result<Option<Vec<u8>>, String> {
        with_stack(|stack| stack.tcp_receive(self.0, max as usize))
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

/// A UDP socket: its socket in the stack.
struct Socket(SocketHandle);

impl GuestUdpSocket for Socket {
    fn send_to(&self, address: Ipv4Address, port: u16, data: Vec<u8>) -> Result<(), String> {
        with_stack(|stack| stack.udp_send(self.0, to_address(address), port, &data))
    }

    fn receive_from(&self) -> Result<Option<Datagram>, String> {
        with_stack(|stack| {
            Ok(stack.udp_receive(self.0)?.map(|(address, port, data)| Datagram {
                address: from_address(address),
                port,
                data,
            }))
        })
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
