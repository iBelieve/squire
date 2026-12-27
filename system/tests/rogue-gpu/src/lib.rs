//! A GPU's driver that misbehaves on purpose, for the end-to-end test
//! (`system/tests/virtio.graph`): a GPU's one request with addresses,
//! attaching memory to a resource, only the kernel makes.
//!
//! It is a console app with a GPU linked to it, and its argument says what
//! to try:
//!
//! - `features`: ask for 3D and for blob resources, whose requests the
//!   kernel does not allow. Both are refused with an error.
//! - `budget`: allocate 16 MiB backings until the kernel says no.
//! - `backing`: the proper way: create a resource and have the kernel
//!   attach a backing to it, then drop the backing (the kernel keeps it
//!   until the device is reset); a backing for a resource that does not
//!   exist is refused by the device.
//! - `attach`: make the attach request itself, with an address of its
//!   own: the kernel's code. The kernel traps the driver.

wit_bindgen::generate!({
    inline: "
        package squire:tests;

        world rogue-gpu {
          @external-id(\"virtio:gpu\")
          import squire:virtio/device@0.1.0;
          import squire:virtio/gpu@0.1.0;
          include squire:console/app@0.1.0;
        }
    ",
    path: ["../../../wit/console.wit", "../../../wit/shared.wit", "../../../wit/virtio.wit"],
    world: "squire:tests/rogue-gpu",
    generate_all,
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma;
use squire::virtio::gpu;
use squire::virtio::virtqueue::{Part, Queue};

struct Rogue;

impl Guest for Rogue {
    fn run(args: Vec<String>) -> Result<(), String> {
        match args.get(1).map(String::as_str) {
            Some("features") => gpu_features(),
            Some("budget") => gpu_budget(),
            Some("backing") => gpu_backing(),
            Some("attach") => gpu_attach(),
            _ => Err("usage: rogue-gpu features|budget|backing|attach".into()),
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
