//! The virtio entropy driver: Squire's first virtio driver, and an
//! ordinary untrusted component (the virtio foundation milestone).
//!
//! It is in the `squire:random/driver` world (`wit/random.wit`): all it
//! gets from the kernel is the console to log on and a virtio device
//! (`squire:virtio/device` in `wit/virtio.wit`), which init's graph links
//! to a virtio-rng device (`device <- kernel virtio-rng`). It never sees a
//! register or an address: it starts the device with one queue, allocates
//! a buffer, and hands the buffer to the queue for the device to fill. The
//! kernel writes the buffer's address into the ring, and gives the buffer
//! back once the device is done. With that it serves
//! `squire:random/entropy`.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/virtio.wit", "../../wit/random.wit"],
    world: "squire:random/driver",
    generate_all,
});

use exports::squire::random::entropy::Guest;
use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma::{self, Buffer};
use squire::virtio::virtqueue::{Part, Queue};
use std::cell::RefCell;

/// The virtio device type of an entropy source.
const ENTROPY: u32 = 4;

/// The size of its one queue (requestq): one buffer at a time is plenty.
const QUEUE_SIZE: u16 = 4;

/// The most bytes one `read` returns, and the size of the buffer the
/// device fills.
const MAX_READ: u32 = 4096;

/// The device, once the driver has started it.
struct Rng {
    queue: Queue,
    /// The buffer the device fills, between requests: allocated on first
    /// use, and the queue's while the device has it.
    buffer: Option<Buffer>,
}

thread_local! {
    static RNG: RefCell<Option<Rng>> = const { RefCell::new(None) };
}

impl Rng {
    /// Start the device: no features, one queue.
    fn open() -> Result<Rng, String> {
        let device_type = device::device_type();
        if device_type != ENTROPY {
            return Err(format!("not an entropy device: virtio type {device_type}"));
        }
        let mut queues = device::start(0, &[QUEUE_SIZE])?;
        // A device starts once per driver: anything that fails from here
        // on traps, so the kernel resets the device and restarts the
        // driver, rather than leave it started with no queue.
        let queue = queues.pop().expect("the kernel set up the queue asked for");
        print(&format!("virtio-rng driver ready (a queue of {})", queue.size()));
        Ok(Rng { queue, buffer: None })
    }

    /// `len` bytes from the device, in as many requests as it takes.
    fn read(&mut self, len: u32) -> Result<Vec<u8>, String> {
        // Kept from request to request; if there is no memory for it now,
        // the next call tries again.
        if self.buffer.is_none() {
            self.buffer = Some(dma::allocate(MAX_READ)?);
        }
        let mut bytes = Vec::with_capacity(len as usize);
        while bytes.len() < len as usize {
            let want = len - bytes.len() as u32;
            let buffer = self.buffer.take().expect("the buffer is back between requests");
            self.queue.submit(vec![Part {
                buffer,
                len: want,
                device_writes: true,
            }]);
            let mut used = self.queue.wait();
            let buffer = used
                .buffers
                .pop()
                .expect("a chain of one buffer comes back whole");
            bytes.extend(buffer.read(0, used.written));
            self.buffer = Some(buffer);
        }
        Ok(bytes)
    }
}

struct Driver;

impl Guest for Driver {
    fn read(len: u32) -> Result<Vec<u8>, String> {
        if !(1..=MAX_READ).contains(&len) {
            return Err(format!(
                "entropy comes 1 to {MAX_READ} bytes at a time, not {len}"
            ));
        }
        RNG.with(|rng| {
            let mut rng = rng.borrow_mut();
            if rng.is_none() {
                *rng = Some(Rng::open()?);
            }
            rng.as_mut().expect("opened above").read(len)
        })
    }
}

export!(Driver);
