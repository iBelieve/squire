//! TAP and TUN devices: network interfaces whose frames, or packets, this
//! program sends and receives.

use std::ffi::{c_int, c_short, c_ulong};
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

pub struct Tap(File);

/// What goes through an interface.
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// Ethernet frames.
    Tap,
    /// IP packets.
    Tun,
}

impl Tap {
    /// A new interface called `name` with `address`, on the network of all
    /// addresses that `mask` allows, which takes packets of `mtu` bytes. It
    /// goes when this is dropped. Needs root.
    pub fn new(kind: Kind, name: &str, address: [u8; 4], mask: [u8; 4], mtu: c_int) -> Result<Tap> {
        let tap = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/net/tun")?;
        let kind = if kind == Kind::Tap {
            libc::IFF_TAP
        } else {
            libc::IFF_TUN
        };
        let flags = (kind | libc::IFF_NO_PI) as c_short;
        set(name, tap.as_raw_fd(), libc::TUNSETIFF, Value::Flags(flags))?;
        // An interface's address is set through any IPv4 socket.
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        let fd = socket.as_raw_fd();
        set(name, fd, libc::SIOCSIFADDR, Value::Address(address))?;
        set(name, fd, libc::SIOCSIFNETMASK, Value::Address(mask))?;
        set(name, fd, libc::SIOCSIFMTU, Value::Mtu(mtu))?;
        let up = (libc::IFF_UP | libc::IFF_RUNNING) as c_short;
        set(name, fd, libc::SIOCSIFFLAGS, Value::Flags(up))?;
        Ok(Tap(tap))
    }

    /// The next frame Linux sent, if there is one.
    pub fn receive(&mut self) -> Option<Vec<u8>> {
        let mut frame = [0; 2048];
        match self.0.read(&mut frame) {
            Ok(size) => Some(frame[..size].to_vec()),
            Err(e) if e.kind() == ErrorKind::WouldBlock => None,
            Err(e) => panic!("reading the TAP device: {e}"),
        }
    }

    pub fn send(&mut self, frame: &[u8]) {
        self.0.write_all(frame).expect("writing to the TAP device");
    }

    /// Wait until there is a frame, for `ms` milliseconds at most.
    pub fn wait(&self, ms: c_int) {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` is one entry, and lives through the call.
        unsafe { libc::poll(&mut poll, 1, ms) };
    }
}

/// What to set of an interface.
enum Value {
    Flags(c_short),
    Address([u8; 4]),
    Mtu(c_int),
}

/// Set a property of the interface `name` with the request `request`.
fn set(name: &str, fd: RawFd, request: c_ulong, value: Value) -> Result<()> {
    // SAFETY: all zeros is a valid value of this plain C struct.
    let mut ifreq: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in ifreq.ifr_name.iter_mut().zip(name.as_bytes()) {
        *to = *from as _;
    }
    match value {
        Value::Flags(flags) => ifreq.ifr_ifru.ifru_flags = flags,
        Value::Mtu(mtu) => ifreq.ifr_ifru.ifru_mtu = mtu,
        Value::Address([a, b, c, d]) => {
            ifreq.ifr_ifru.ifru_addr = libc::sockaddr {
                sa_family: libc::AF_INET as _,
                // A port, which is not used, and the address.
                sa_data: [0, 0, a, b, c, d, 0, 0, 0, 0, 0, 0, 0, 0].map(|byte| byte as _),
            };
        }
    }
    // SAFETY: the requests used here all take a pointer to an `ifreq`, and
    // `ifreq` is one that lives through the call.
    match unsafe { libc::ioctl(fd, request as _, &mut ifreq) } {
        0 => Ok(()),
        _ => Err(Error::last_os_error()),
    }
}
