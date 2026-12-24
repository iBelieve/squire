//! Another network behind Linux, which routes packets there and back. What
//! goes there has to be smaller than on the cable. On it is a second Linux:
//! the same kernel, with a network of its own.

use crate::tap::{Kind, Tap};
use std::fs::write;
use std::io::Result;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::thread::{JoinHandle, spawn};

/// The address of the second Linux.
pub const FAR: [u8; 4] = [10, 9, 1, 2];

/// The first one's on that network.
const ROUTER: [u8; 4] = [10, 9, 1, 1];

pub struct Far {
    /// These are at the second Linux.
    pub listener: TcpListener,
    pub socket: UdpSocket,
    seen: Arc<Seen>,
    /// Moves packets from one Linux to the other, until it is told to stop.
    carrier: Option<JoinHandle<()>>,
}

/// The packets that went to the second Linux.
#[derive(Default)]
struct Seen {
    largest: AtomicUsize,
    fragments: AtomicUsize,
    is_over: AtomicBool,
}

impl Far {
    /// The network, which takes packets of `mtu` bytes. Needs root.
    pub fn new(mtu: i32) -> Result<Far> {
        let mut near = Tap::new(Kind::Tun, "narrow0", ROUTER, [255, 255, 255, 0], mtu)?;
        write("/proc/sys/net/ipv4/ip_forward", "1")?;
        // What a thread makes is on that thread's network, and stays there.
        let (mut far, listener, socket) = spawn(|| {
            // SAFETY: it only gives this thread, which has no sockets yet,
            // another network.
            if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Routers may split what it sends.
            write("/proc/sys/net/ipv4/ip_no_pmtu_disc", "1")?;
            // The cable's addresses are on its network too, so that it needs
            // no gateway.
            let far = Tap::new(Kind::Tun, "far0", FAR, [255, 255, 0, 0], 1500)?;
            let address = SocketAddr::from((FAR, 0));
            Ok((far, TcpListener::bind(address)?, UdpSocket::bind(address)?))
        })
        .join()
        .unwrap()?;
        let seen = Arc::new(Seen::default());
        let shared = seen.clone();
        let carrier = spawn(move || {
            while !shared.is_over.load(Relaxed) {
                near.wait(1);
                while let Some(packet) = near.receive() {
                    if packet[0] >> 4 != 4 {
                        // Linux says hello over IPv6 by itself.
                        continue;
                    }
                    shared.largest.fetch_max(packet.len(), Relaxed);
                    // More comes, or it does not start at 0.
                    let is_fragment = packet[6] & 0x3f != 0 || packet[7] != 0;
                    shared.fragments.fetch_add(is_fragment.into(), Relaxed);
                    far.send(&packet);
                }
                while let Some(packet) = far.receive() {
                    near.send(&packet);
                }
            }
        });
        Ok(Far {
            listener,
            socket,
            seen,
            carrier: Some(carrier),
        })
    }

    /// The size of the largest packet that went there so far, and how many
    /// fragments did.
    pub fn seen(&self) -> (usize, usize) {
        (self.seen.largest.load(Relaxed), self.seen.fragments.load(Relaxed))
    }
}

impl Drop for Far {
    fn drop(&mut self) {
        self.seen.is_over.store(true, Relaxed);
        if let Some(carrier) = self.carrier.take() {
            let _ = carrier.join();
        }
    }
}
