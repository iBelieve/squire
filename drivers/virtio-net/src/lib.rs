//! The virtio network driver: an ordinary untrusted component, like the
//! entropy driver (the network milestone).
//!
//! It is in the `squire:net/driver` world (`wit/net.wit`): all it gets from
//! the kernel is the console to log on and a virtio network card, which
//! init's graph links to it (`device <- kernel virtio-net`). As with every
//! virtio driver, the kernel owns the card's queues and the memory it
//! reads and writes: the driver hands it buffers by handle, and never sees
//! an address. With that it serves `squire:net/link`: Ethernet frames in
//! and out, for the network stack (`components/netstack`).
//!
//! The card has a receive queue, which the driver keeps full of empty
//! buffers for the card to fill, and a transmit queue, which takes a
//! buffer per frame. Every frame, both ways, starts with a virtio-net
//! header; the driver asks for no offloads, so the header stays zero.

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/virtio.wit",
        "../../wit/random.wit",
        "../../wit/taint.wit",
        "../../wit/net.wit",
    ],
    world: "squire:net/driver",
    generate_all,
});

use exports::squire::net::link::Guest;
use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma::{self, Buffer};
use squire::virtio::virtqueue::{Part, Queue, Used};
use std::cell::RefCell;

/// The virtio device type of a network card.
const NETWORK: u32 = 1;

/// Feature bit: the card has a MAC address in its configuration.
const F_MAC: u64 = 1 << 5;

/// Each queue's size, and how many buffers the driver gives each.
const QUEUE_SIZE: u16 = 16;

/// The virtio-net header in front of every frame (virtio 1.2, 5.1.6): 12
/// bytes, since virtio 1.0 always has `num_buffers`.
const HEADER: u32 = 12;

/// The largest frame: 1500 bytes of payload and a 14-byte Ethernet header.
const MAX_FRAME: u32 = 1514;

/// The smallest: an Ethernet header.
const MIN_FRAME: u32 = 14;

/// A buffer holds a header and the largest frame.
const BUFFER: u32 = HEADER + MAX_FRAME;

/// The longest `receive` waits, whatever it is asked.
const MAX_WAIT_NS: u64 = 100_000_000;

/// The card, once the driver has started it.
struct Nic {
    receive: Queue,
    transmit: Queue,
    mac: [u8; 6],
    /// Transmit buffers the card is done with.
    idle: Vec<Buffer>,
    /// Transmit buffers allocated so far, at most `QUEUE_SIZE`.
    allocated: u16,
}

thread_local! {
    static NIC: RefCell<Option<Nic>> = const { RefCell::new(None) };
}

impl Nic {
    /// Start the card: its MAC address, a receive and a transmit queue,
    /// and the receive queue filled with buffers.
    fn open() -> Result<Nic, String> {
        let device_type = device::device_type();
        if device_type != NETWORK {
            return Err(format!("not a network card: virtio type {device_type}"));
        }
        if device::features() & F_MAC == 0 {
            return Err("the network card has no MAC address".into());
        }
        // Queue 0 receives, queue 1 transmits.
        let mut queues = device::start(F_MAC, &[QUEUE_SIZE, QUEUE_SIZE])?;
        // A device starts once per driver: anything that fails from here
        // on traps, so the kernel resets the card and restarts the driver.
        let transmit = queues.pop().expect("the kernel set up the queues asked for");
        let receive = queues.pop().expect("the kernel set up the queues asked for");
        let mut mac = [0; 6];
        for (i, byte) in mac.iter_mut().enumerate() {
            *byte = device::read_config(i as u32, 1) as u8;
        }
        for _ in 0..QUEUE_SIZE {
            let buffer = dma::allocate(BUFFER).expect("memory for the receive buffers");
            give_for_receiving(&receive, buffer);
        }
        print(&format!(
            "virtio-net driver ready: MAC {}, queues of {}",
            mac.iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(":"),
            QUEUE_SIZE
        ));
        Ok(Nic {
            receive,
            transmit,
            mac,
            idle: Vec::new(),
            allocated: 0,
        })
    }

    /// Take back the transmit buffers the card is done with.
    fn reclaim(&mut self) {
        while let Some(used) = self.transmit.poll() {
            self.idle.extend(used.buffers);
        }
    }

    fn send(&mut self, frame: &[u8]) -> Result<(), String> {
        self.reclaim();
        let buffer = match self.idle.pop() {
            Some(buffer) => buffer,
            None if self.allocated < QUEUE_SIZE => {
                let buffer = dma::allocate(BUFFER)?;
                self.allocated += 1;
                buffer
            }
            // Every buffer is the card's: wait for one to come back.
            None => match self.transmit.wait_up_to(MAX_WAIT_NS) {
                Some(used) => {
                    let mut buffers = used.buffers;
                    let buffer = buffers.pop().expect("a chain of one buffer");
                    self.idle.extend(buffers);
                    buffer
                }
                None => return Err("the network card is not sending".into()),
            },
        };
        let mut bytes = Vec::with_capacity((HEADER as usize) + frame.len());
        bytes.resize(HEADER as usize, 0);
        bytes.extend_from_slice(frame);
        buffer.write(0, &bytes);
        self.transmit.submit(vec![Part {
            buffer,
            len: bytes.len() as u32,
            device_writes: false,
        }]);
        Ok(())
    }

    fn receive(&mut self, timeout_ns: u64) -> Vec<Vec<u8>> {
        self.reclaim();
        let mut frames = Vec::new();
        while let Some(used) = self.receive.poll() {
            frames.extend(self.take_frame(used));
        }
        if frames.is_empty()
            && let Some(used) = self.receive.wait_up_to(timeout_ns.min(MAX_WAIT_NS))
        {
            frames.extend(self.take_frame(used));
            while let Some(used) = self.receive.poll() {
                frames.extend(self.take_frame(used));
            }
        }
        frames
    }

    /// The frame in a receive buffer the card filled, if it holds one,
    /// and the buffer back on the queue.
    fn take_frame(&mut self, mut used: Used) -> Option<Vec<u8>> {
        let buffer = used.buffers.pop().expect("a chain of one buffer");
        let frame = (HEADER + MIN_FRAME..=BUFFER)
            .contains(&used.written)
            .then(|| buffer.read(HEADER, used.written - HEADER));
        give_for_receiving(&self.receive, buffer);
        frame
    }
}

/// Hand `buffer` to the card to receive a frame into.
fn give_for_receiving(queue: &Queue, buffer: Buffer) {
    queue.submit(vec![Part {
        buffer,
        len: BUFFER,
        device_writes: true,
    }]);
}

/// Run `f` on the card, starting it first if need be.
fn with_nic<T>(f: impl FnOnce(&mut Nic) -> Result<T, String>) -> Result<T, String> {
    NIC.with(|nic| {
        let mut nic = nic.borrow_mut();
        if nic.is_none() {
            *nic = Some(Nic::open()?);
        }
        f(nic.as_mut().expect("opened above"))
    })
}

struct Driver;

impl Guest for Driver {
    fn mac() -> Result<Vec<u8>, String> {
        with_nic(|nic| Ok(nic.mac.to_vec()))
    }

    fn send(frame: Vec<u8>) -> Result<(), String> {
        let len = frame.len() as u32;
        if !(MIN_FRAME..=MAX_FRAME).contains(&len) {
            return Err(format!("a frame is {MIN_FRAME} to {MAX_FRAME} bytes, not {len}"));
        }
        with_nic(|nic| nic.send(&frame))
    }

    fn receive(timeout_ns: u64) -> Result<Vec<Vec<u8>>, String> {
        with_nic(|nic| Ok(nic.receive(timeout_ns)))
    }
}

export!(Driver);
