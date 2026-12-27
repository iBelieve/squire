//! A virtio driver that misbehaves on purpose, for the end-to-end test
//! (`system/tests/virtio.sqd`): it checks that a driver has no way to
//! point the device at memory it was not given.
//!
//! It is a console app with a virtio device linked to it, and its argument
//! says what to try:
//!
//! - `read`: read entropy the proper way, through a queue.
//! - `features`: before the device is started, ask for feature bits the
//!   kernel keeps to itself, and for one the device does not offer. All
//!   are refused with an error.
//! - `budget`: allocate 64 KiB buffers until the kernel says no.
//! - `oversize`: have the device write 4096 bytes into a 16-byte buffer.
//!   The kernel traps the driver.
//! - `stale-handle`: read a buffer after handing it to the device, through
//!   its old handle. The handle went with the buffer, so the component
//!   model traps the driver.
//! - `in-flight`: trap while the device has a buffer. The kernel resets the
//!   device before it frees the buffer.
//!
//! None of it can name an address: `squire:virtio` has no way to.

wit_bindgen::generate!({
    inline: "
        package squire:tests;

        world rogue-driver {
          @external-id(\"virtio:rng\")
          import squire:virtio/device@0.1.0;
          include squire:console/app@0.1.0;
        }
    ",
    path: ["../../../wit/console.wit", "../../../wit/shared.wit", "../../../wit/virtio.wit"],
    world: "squire:tests/rogue-driver",
    generate_all,
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma::{self, Buffer};
use squire::virtio::virtqueue::{Part, Queue};

/// The kernel's feature bit for indirect descriptors (the driver would
/// write their tables), and virtio 1.0's own.
const INDIRECT_DESC: u64 = 1 << 28;
const VERSION_1: u64 = 1 << 32;

struct Rogue;

impl Guest for Rogue {
    fn run(args: Vec<String>) -> Result<(), String> {
        match args.get(1).map(String::as_str) {
            Some("read") => read(),
            Some("features") => features(),
            Some("budget") => budget(),
            Some("oversize") => oversize(),
            Some("stale-handle") => stale_handle(),
            Some("in-flight") => in_flight(),
            other => Err(format!("what to try? not {other:?}")),
        }
    }
}

export!(Rogue);

thread_local! {
    /// The device's queue, once started: a driver starts its device once,
    /// and the same instance runs again and again, until it traps.
    static QUEUE: std::cell::OnceCell<Queue> = const { std::cell::OnceCell::new() };
}

/// Run `f` with the device's queue, starting the device the first time.
fn with_queue<R>(f: impl FnOnce(&Queue) -> Result<R, String>) -> Result<R, String> {
    QUEUE.with(|queue| {
        if queue.get().is_none() {
            let mut queues = device::start(0, &[4])?;
            let _ = queue.set(queues.pop().ok_or("no queue")?);
        }
        f(queue.get().expect("set above"))
    })
}

/// A buffer of `len` bytes for the device to write.
fn writable(buffer: Buffer, len: u32) -> Vec<Part> {
    vec![Part {
        buffer,
        len,
        device_writes: true,
    }]
}

fn read() -> Result<(), String> {
    with_queue(read_from)
}

fn read_from(queue: &Queue) -> Result<(), String> {
    let token = queue.submit(writable(dma::allocate(64)?, 64));
    let used = queue.wait();
    let bytes = used.buffers[0].read(0, used.written);
    let distinct = {
        let mut seen = bytes.clone();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    };
    if used.token != token || bytes.len() != 64 || distinct < 16 {
        return Err(format!("bad entropy: {bytes:02x?}"));
    }
    print(&format!(
        "read {} bytes of entropy through the queue, {distinct} distinct",
        bytes.len()
    ));
    Ok(())
}

fn features() -> Result<(), String> {
    for (what, features) in [
        ("indirect descriptors", INDIRECT_DESC),
        ("virtio 1.0", VERSION_1),
        ("device feature 0", 1),
    ] {
        match device::start(features, &[4]) {
            Ok(_) => return Err(format!("the kernel accepted {what}")),
            Err(e) => print(&format!("asking for {what}: {e}")),
        }
    }
    Ok(())
}

fn budget() -> Result<(), String> {
    let mut buffers = Vec::new();
    loop {
        match dma::allocate(64 << 10) {
            Ok(buffer) => buffers.push(buffer),
            Err(e) => {
                print(&format!(
                    "allocated {} buffers of 64 KiB, then: {e}",
                    buffers.len()
                ));
                return Ok(());
            }
        }
    }
}

fn oversize() -> Result<(), String> {
    with_queue(|queue| {
        print("asking the device to write 4096 bytes into a 16-byte buffer");
        queue.submit(writable(dma::allocate(16)?, 4096));
        Err("the kernel took it".into())
    })
}

fn stale_handle() -> Result<(), String> {
    with_queue(|queue| {
        let buffer = dma::allocate(16)?;
        let handle = buffer.handle();
        queue.submit(writable(buffer, 16));
        print("reading a buffer the device has, through its old handle");
        // SAFETY: not safe at all: the handle went to the kernel with the
        // buffer. That is the point.
        let stale = unsafe { Buffer::from_handle(handle) };
        let bytes = stale.read(0, 16);
        Err(format!("read the device's buffer: {bytes:02x?}"))
    })
}

fn in_flight() -> Result<(), String> {
    with_queue(|queue| {
        queue.submit(writable(dma::allocate(4096)?, 4096));
        print("trapping while the device has a buffer");
        panic!("trapping on purpose with a buffer in flight");
    })
}
