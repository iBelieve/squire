//! A virtio driver that misbehaves on purpose, for the end-to-end test
//! (`system/tests/virtio.graph`): the virtio foundation milestone's "a
//! driver has no way to point the device at memory it wasn't given".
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
//! And on a GPU (the graphics milestone), whose one request with addresses
//! only the kernel makes:
//!
//! - `gpu-features`: ask for 3D and for blob resources, whose requests the
//!   kernel does not allow. Both are refused with an error.
//! - `gpu-budget`: allocate 16 MiB backings until the kernel says no.
//! - `gpu-backing`: the proper way: create a resource and have the kernel
//!   attach a backing to it, then drop the backing (the kernel keeps it
//!   until the device is reset); a backing for a resource that does not
//!   exist is refused by the device.
//! - `gpu-attach`: make the attach request itself, with an address of its
//!   own: the kernel's code. The kernel traps the driver.
//!
//! None of it can name an address: `squire:virtio` has no way to, and the
//! one request that could carry one is the kernel's.

wit_bindgen::generate!({
    inline: "
        package squire:tests;

        world rogue-driver {
          include squire:virtio/gpu-driver@0.1.0;
          include squire:console/app@0.1.0;
        }
    ",
    path: ["../../../wit/console.wit", "../../../wit/virtio.wit"],
    world: "squire:tests/rogue-driver",
    generate_all,
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma::{self, Buffer};
use squire::virtio::gpu;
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
            Some("gpu-features") => gpu_features(),
            Some("gpu-budget") => gpu_budget(),
            Some("gpu-backing") => gpu_backing(),
            Some("gpu-attach") => gpu_attach(),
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

/// A GPU request of type `kind` with `fields` after its 24-byte header.
fn gpu_request(kind: u32, fields: &[u32]) -> Vec<u8> {
    let mut bytes = kind.to_le_bytes().to_vec();
    bytes.resize(24, 0);
    for field in fields {
        bytes.extend(field.to_le_bytes());
    }
    bytes
}

/// Send `request` on the GPU's control queue, and return the reply's type.
fn gpu_send(queue: &Queue, request: &[u8]) -> Result<u32, String> {
    let sent = dma::allocate(request.len() as u32)?;
    sent.write(0, request);
    queue.submit(vec![
        Part {
            buffer: sent,
            len: request.len() as u32,
            device_writes: false,
        },
        Part {
            buffer: dma::allocate(24)?,
            len: 24,
            device_writes: true,
        },
    ]);
    let used = queue.wait();
    let reply = used.buffers[1].read(0, 4);
    Ok(u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]))
}

fn gpu_features() -> Result<(), String> {
    for (what, features) in [("3D (virgl)", 1 << 0), ("blob resources", 1 << 3)] {
        match device::start(features, &[4]) {
            Ok(_) => return Err(format!("the kernel accepted {what}")),
            Err(e) => print(&format!("asking for {what}: {e}")),
        }
    }
    Ok(())
}

fn gpu_budget() -> Result<(), String> {
    let mut backings = Vec::new();
    loop {
        match gpu::allocate_backing(16 << 20) {
            Ok(backing) => backings.push(backing),
            Err(e) => {
                print(&format!(
                    "allocated {} backings of 16 MiB, then: {e}",
                    backings.len()
                ));
                return Ok(());
            }
        }
    }
}

fn gpu_backing() -> Result<(), String> {
    with_queue(|queue| {
        // A 64x64 resource, 4 bytes a pixel (B8G8R8X8).
        let created = gpu_send(queue, &gpu_request(0x0101, &[1, 2, 64, 64]))?;
        let backing = gpu::allocate_backing(64 * 64 * 4)?;
        backing.write(0, &[0xff; 256]);
        gpu::attach_backing(1, &backing)?;
        print(&format!(
            "created resource 1 (reply {created:#06x}); the kernel attached a backing of {} bytes to it",
            backing.size()
        ));
        drop(backing);
        let other = gpu::allocate_backing(4096)?;
        match gpu::attach_backing(99, &other) {
            Ok(()) => Err("the GPU took a backing for a resource it does not have".into()),
            Err(e) => {
                print(&format!("attaching a backing to resource 99: {e}"));
                Ok(())
            }
        }
    })
}

fn gpu_attach() -> Result<(), String> {
    with_queue(|queue| {
        // One entry: 4 KiB at the kernel's code (0x4020_0000).
        let request = gpu_request(0x0106, &[1, 1, 0x4020_0000, 0, 4096, 0]);
        print("attaching the kernel's code to a resource, by address");
        gpu_send(queue, &request)?;
        Err("the kernel took it".into())
    })
}
