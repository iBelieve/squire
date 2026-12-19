//! The virtio input driver: a keyboard's or a tablet's events, from an
//! untrusted component (the graphics milestone).
//!
//! It is in the `squire:input/driver` world (`wit/input.wit`): the console
//! to log on and a virtio input device (`device <- kernel virtio-input` in
//! init's graph). It keeps the device's event queue full of small buffers;
//! the device writes an event into each, and the driver hands the events
//! out and the buffers back. Input events carry no addresses, so the
//! kernel needs to check nothing but the usual rules of its queues.
//!
//! It serves both `squire:input/keyboard` and `squire:input/pointer`: the
//! graph's link says which one a program uses the device as.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/virtio.wit", "../../wit/input.wit"],
    world: "squire:input/driver",
    generate_all,
});

use exports::squire::input::{keyboard, pointer};
use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma;
use squire::virtio::virtqueue::{Part, Queue, Used};
use std::cell::RefCell;

/// The virtio device type of an input device.
const INPUT: u32 = 18;

/// How many events the device can have waiting for the driver: buffers
/// in the event queue, as many as QEMU's queue holds. A device with no
/// buffers for a group of events drops the whole group, and the driver
/// gives buffers back only when it is called, so the more there are, the
/// longer its caller can be busy without losing keys. Each buffer takes a
/// page of the driver's DMA budget.
const EVENTS: u16 = 64;

/// An event's size: type (16 bits), code (16) and value (32).
const EVENT: u32 = 8;

/// The configuration space (virtio 1.2, section 5.8.4): what to show
/// (`select`, `subsel`), how big it is, and what it is from byte 8.
const SELECT: u32 = 0;
const SUBSEL: u32 = 1;
const SIZE: u32 = 2;
const DATA: u32 = 8;

/// `select` values.
const ID_NAME: u32 = 0x01;
const ABS_INFO: u32 = 0x12;

/// An event, as the device writes it.
#[derive(Clone, Copy)]
struct Event {
    kind: u16,
    code: u16,
    value: i32,
}

/// The device, once the driver has started it.
struct Input {
    events: Queue,
}

thread_local! {
    static INPUT_STATE: RefCell<Option<Input>> = const { RefCell::new(None) };
}

/// Show `select`/`subsel` in the configuration space, and return its size.
fn select(what: u32, sub: u32) -> u32 {
    device::write_config(SELECT, 1, what);
    device::write_config(SUBSEL, 1, sub);
    device::read_config(SIZE, 1)
}

/// The device's name.
fn name() -> String {
    let len = select(ID_NAME, 0);
    let bytes: Vec<u8> = (0..len).map(|i| device::read_config(DATA + i, 1) as u8).collect();
    // QEMU counts the name's closing NUL.
    let name = bytes.split(|&b| b == 0).next().unwrap_or_default();
    String::from_utf8_lossy(name).into_owned()
}

impl Input {
    /// Start the device with its event queue, filled with buffers.
    fn open() -> Result<Input, String> {
        let device_type = device::device_type();
        if device_type != INPUT {
            return Err(format!("not an input device: virtio type {device_type}"));
        }
        // The event queue only: the status queue (keyboard lights) is
        // optional for a driver.
        let mut queues = device::start(0, &[EVENTS])?;
        // From here on, failing traps (see the entropy driver).
        let events = queues.pop().expect("the kernel set up the queue asked for");
        for _ in 0..EVENTS {
            let buffer = dma::allocate(EVENT).expect("memory for events");
            give(&events, buffer);
        }
        print(&format!("virtio-input driver ready: {}", name()));
        Ok(Input { events })
    }

    /// The events that came, or those that come within `timeout_ns`.
    fn read(&mut self, timeout_ns: u64) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(used) = self.events.poll() {
            self.take(used, &mut events);
        }
        if events.is_empty()
            && timeout_ns > 0
            && let Some(used) = self.events.wait_up_to(timeout_ns)
        {
            self.take(used, &mut events);
            while let Some(used) = self.events.poll() {
                self.take(used, &mut events);
            }
        }
        events
    }

    /// Read the event in `used`, and give its buffer back to the device.
    fn take(&mut self, mut used: Used, events: &mut Vec<Event>) {
        let buffer = used.buffers.pop().expect("a chain of one comes back whole");
        if used.written >= EVENT {
            let bytes = buffer.read(0, EVENT);
            events.push(Event {
                kind: u16::from_le_bytes([bytes[0], bytes[1]]),
                code: u16::from_le_bytes([bytes[2], bytes[3]]),
                value: i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            });
        }
        give(&self.events, buffer);
    }
}

/// Hand `buffer` to the device for an event.
fn give(queue: &Queue, buffer: dma::Buffer) {
    queue.submit(vec![Part {
        buffer,
        len: EVENT,
        device_writes: true,
    }]);
}

/// Run `f` on the device, starting it first if need be.
fn with_input<T>(f: impl FnOnce(&mut Input) -> T) -> Result<T, String> {
    INPUT_STATE.with(|input| {
        let mut input = input.borrow_mut();
        if input.is_none() {
            *input = Some(Input::open()?);
        }
        Ok(f(input.as_mut().expect("opened above")))
    })
}

struct Driver;

impl keyboard::Guest for Driver {
    fn read(timeout_ns: u64) -> Result<Vec<keyboard::Event>, String> {
        with_input(|input| {
            input
                .read(timeout_ns)
                .into_iter()
                .map(|e| keyboard::Event {
                    kind: e.kind,
                    code: e.code,
                    value: e.value,
                })
                .collect()
        })
    }
}

impl pointer::Guest for Driver {
    fn read(timeout_ns: u64) -> Result<Vec<pointer::Event>, String> {
        with_input(|input| {
            input
                .read(timeout_ns)
                .into_iter()
                .map(|e| pointer::Event {
                    kind: e.kind,
                    code: e.code,
                    value: e.value,
                })
                .collect()
        })
    }

    fn axis_range(axis: u16) -> Result<Option<(i32, i32)>, String> {
        with_input(|_| {
            // ABS_INFO for the axis: min, max, fuzz, flat, resolution.
            if select(ABS_INFO, u32::from(axis)) < 8 {
                return None;
            }
            let min = device::read_config(DATA, 4) as i32;
            let max = device::read_config(DATA + 4, 4) as i32;
            Some((min, max))
        })
    }
}

export!(Driver);
