//! The virtio GPU driver: puts pixels on a screen, and stays an untrusted
//! component (the graphics milestone).
//!
//! It is in the `squire:gfx/gpu-driver` world (`wit/gfx.wit`): the console
//! to log on, a virtio device (`device <- kernel virtio-gpu` in init's
//! graph), and the kernel's `squire:virtio/gpu` interface, through which it
//! gets memory for its pixels. It never sees an address. It makes one 2D
//! resource the size of the first screen, has the kernel attach a backing
//! to it, and shows it. Then each `draw` writes pixels into the backing by
//! handle and asks the device to copy that rectangle to the resource and
//! the screen. The kernel checks each request it submits: only the 2D
//! requests without addresses get through.
//!
//! It serves `squire:gfx/display`.

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/virtio.wit",
        "../../wit/input.wit",
        "../../wit/gfx.wit",
    ],
    world: "squire:gfx/gpu-driver",
    generate_all,
});

use exports::squire::gfx::display::{Dimensions, Guest};
use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma::{self, Buffer};
use squire::virtio::gpu::{self as kernel_gpu, Backing};
use squire::virtio::virtqueue::{Part, Queue};
use std::cell::RefCell;

/// The virtio device type of a GPU.
const GPU: u32 = 16;

/// The size of the control queue: a request and its reply at a time.
const QUEUE_SIZE: u16 = 16;

/// The one resource it makes, which the screen shows.
const RESOURCE: u32 = 1;

/// Red, green, blue and an ignored byte, in that order in memory.
const FORMAT_R8G8B8X8: u32 = 134;

/// Bytes a pixel.
const BPP: u32 = 4;

/// Request and reply types (virtio 1.2, section 5.7.6.7).
const GET_DISPLAY_INFO: u32 = 0x0100;
const RESOURCE_CREATE_2D: u32 = 0x0101;
const SET_SCANOUT: u32 = 0x0103;
const RESOURCE_FLUSH: u32 = 0x0104;
const TRANSFER_TO_HOST_2D: u32 = 0x0105;
const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;

/// A request's and a reply's header.
const HEADER: usize = 24;

/// The display information reply: a header and 16 screens of a rectangle,
/// `enabled` and flags.
const DISPLAY_INFO: u32 = HEADER as u32 + 16 * 24;

/// The control queue, with a request and a reply buffer.
struct Control {
    queue: Queue,
    /// The request and reply buffers, between requests (the queue's while
    /// the device has them).
    buffers: Option<(Buffer, Buffer)>,
}

/// The GPU, once the driver has started it and shown its resource.
struct Gpu {
    control: Control,
    /// The resource's pixels.
    backing: Backing,
    width: u32,
    height: u32,
}

thread_local! {
    static GPU_STATE: RefCell<Option<Gpu>> = const { RefCell::new(None) };
}

/// A request of type `kind` with `fields` after its header.
fn request(kind: u32, fields: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER + 4 * fields.len());
    bytes.extend(kind.to_le_bytes());
    bytes.resize(HEADER, 0);
    for field in fields {
        bytes.extend(field.to_le_bytes());
    }
    bytes
}

/// The little-endian u32 at `at` of `bytes`.
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

impl Control {
    /// Send the request `sent`, and return the reply of `reply_len` bytes,
    /// which must be of type `expected`.
    fn send(&mut self, sent: &[u8], reply_len: u32, expected: u32) -> Vec<u8> {
        let (request, reply) = self
            .buffers
            .take()
            .expect("the buffers are back between requests");
        request.write(0, sent);
        self.queue.submit(vec![
            Part {
                buffer: request,
                len: sent.len() as u32,
                device_writes: false,
            },
            Part {
                buffer: reply,
                len: reply_len,
                device_writes: true,
            },
        ]);
        let mut used = self.queue.wait();
        let reply = used.buffers.pop().expect("a chain of two comes back whole");
        let request = used.buffers.pop().expect("a chain of two comes back whole");
        let bytes = reply.read(0, reply_len);
        self.buffers = Some((request, reply));
        let kind = u32_at(&bytes, 0);
        // The device refusing a request this driver made is a bug here:
        // trap, and the kernel resets the device and restarts the driver.
        assert_eq!(
            kind,
            expected,
            "the GPU replied {kind:#06x} to request {:#06x}",
            u32_at(sent, 0)
        );
        bytes
    }

    /// Send `sent`, a request whose reply is just OK.
    fn ok(&mut self, sent: &[u8]) {
        self.send(sent, HEADER as u32, OK_NODATA);
    }
}

impl Gpu {
    /// Start the device with its control queue, find the first screen, and
    /// show a resource the size of it, all black.
    fn open() -> Result<Gpu, String> {
        let device_type = device::device_type();
        if device_type != GPU {
            return Err(format!("not a GPU: virtio type {device_type}"));
        }
        let mut queues = device::start(0, &[QUEUE_SIZE])?;
        // A device starts once per driver: anything that fails from here
        // on traps, so the kernel resets the device and restarts the
        // driver, rather than leave it started with no queue.
        let mut control = Control {
            queue: queues.pop().expect("the kernel set up the queue asked for"),
            buffers: Some((
                dma::allocate(256).expect("memory for requests"),
                dma::allocate(DISPLAY_INFO).expect("memory for replies"),
            )),
        };
        let info = control.send(&request(GET_DISPLAY_INFO, &[]), DISPLAY_INFO, OK_DISPLAY_INFO);
        // The first screen: x, y, width, height, enabled.
        let (width, height, enabled) = (u32_at(&info, 32), u32_at(&info, 36), u32_at(&info, 40));
        assert!(
            enabled != 0 && width > 0 && height > 0,
            "the GPU's first screen is off"
        );
        control.ok(&request(
            RESOURCE_CREATE_2D,
            &[RESOURCE, FORMAT_R8G8B8X8, width, height],
        ));
        let backing = kernel_gpu::allocate_backing(width * height * BPP).expect("memory for the screen");
        kernel_gpu::attach_backing(RESOURCE, &backing).expect("the backing attached");
        control.ok(&request(SET_SCANOUT, &[0, 0, width, height, 0, RESOURCE]));
        let mut gpu = Gpu {
            control,
            backing,
            width,
            height,
        };
        gpu.show(0, 0, width, height);
        print(&format!("virtio-gpu driver ready: {width}x{height}"));
        Ok(gpu)
    }

    /// Copy the rectangle at (`x`, `y`) from the backing to the resource,
    /// and to the screen.
    fn show(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let offset = (y * self.width + x) * BPP;
        // The transfer's offset is 64 bits: low, high.
        self.control.ok(&request(
            TRANSFER_TO_HOST_2D,
            &[x, y, width, height, offset, 0, RESOURCE, 0],
        ));
        self.control
            .ok(&request(RESOURCE_FLUSH, &[x, y, width, height, RESOURCE, 0]));
    }

    fn draw(&mut self, x: u32, y: u32, width: u32, height: u32, pixels: &[u8]) -> Result<(), String> {
        let fits = |at: u32, len: u32, max: u32| len > 0 && at.checked_add(len).is_some_and(|end| end <= max);
        if !fits(x, width, self.width) || !fits(y, height, self.height) {
            return Err(format!(
                "a {width}x{height} rectangle at ({x}, {y}) is not on a {}x{} screen",
                self.width, self.height
            ));
        }
        if pixels.len() as u64 != u64::from(width) * u64::from(height) * u64::from(BPP) {
            return Err(format!(
                "{} bytes for a {width}x{height} rectangle (4 bytes a pixel)",
                pixels.len()
            ));
        }
        self.backing
            .write_rows((y * self.width + x) * BPP, self.width * BPP, width * BPP, pixels);
        self.show(x, y, width, height);
        Ok(())
    }
}

/// Run `f` on the GPU, starting it first if need be.
fn with_gpu<T>(f: impl FnOnce(&mut Gpu) -> Result<T, String>) -> Result<T, String> {
    GPU_STATE.with(|gpu| {
        let mut gpu = gpu.borrow_mut();
        if gpu.is_none() {
            *gpu = Some(Gpu::open()?);
        }
        f(gpu.as_mut().expect("opened above"))
    })
}

struct Driver;

impl Guest for Driver {
    fn size() -> Result<Dimensions, String> {
        with_gpu(|gpu| {
            Ok(Dimensions {
                width: gpu.width,
                height: gpu.height,
            })
        })
    }

    fn draw(x: u32, y: u32, width: u32, height: u32, pixels: Vec<u8>) -> Result<(), String> {
        with_gpu(|gpu| gpu.draw(x, y, width, height, &pixels))
    }
}

export!(Driver);
