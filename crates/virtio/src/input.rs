//! What kind of input device one is: a keyboard, a tablet or a mouse.
//!
//! Virtio has one device type for all of them, so the type does not say
//! which driver a device needs. The device's configuration says which
//! events it reports (virtio 1.2, section 5.8.4), and the kernel names the
//! device by them, before any driver has it.

use crate::transport::{self, Mmio};

// The configuration space: what to show, and its size, then the data.
const SELECT: usize = 0;
const SUBSEL: usize = 1;
const SIZE: u32 = 2;
const DATA: u32 = 8;

/// The `select` value for a bitmap of the codes a device has of the event
/// type in `subsel`.
const EV_BITS: u8 = 0x11;

// Event types, and the codes that tell devices apart (Linux's
// input-event-codes.h, which virtio uses).
pub(crate) const EV_KEY: u8 = 1;
pub(crate) const EV_REL: u8 = 2;
pub(crate) const EV_ABS: u8 = 3;
/// The X axis, of positions (`EV_ABS`) and of movements (`EV_REL`).
pub(crate) const X: u32 = 0;
pub(crate) const Y: u32 = 1;
pub(crate) const KEY_A: u32 = 30;
pub(crate) const BTN_LEFT: u32 = 0x110;
pub(crate) const BTN_TOUCH: u32 = 0x14a;

/// What kind of input device `io` is: `keyboard` if it has letters, also
/// if there is a pointer on it; `tablet` if it reports positions and has
/// a left button or feels touch; `mouse` if it reports movements and has a
/// left button. None if it is something else, such as a power button or a
/// gamepad, whose stick has axes too but which has buttons of its own.
/// Resets the device.
pub(crate) fn subtype(io: &dyn Mmio) -> Option<&'static str> {
    transport::reset(io);
    transport::add_status(io, transport::ACKNOWLEDGE | transport::DRIVER);
    let clicks = has(io, EV_KEY, BTN_LEFT);
    let subtype = if has(io, EV_KEY, KEY_A) {
        Some("keyboard")
    } else if (clicks || has(io, EV_KEY, BTN_TOUCH)) && has(io, EV_ABS, X) && has(io, EV_ABS, Y) {
        Some("tablet")
    } else if clicks && has(io, EV_REL, X) && has(io, EV_REL, Y) {
        Some("mouse")
    } else {
        None
    };
    transport::reset(io);
    subtype
}

/// Whether the device reports events of type `event` with the code `code`.
fn has(io: &dyn Mmio, event: u8, code: u32) -> bool {
    // A window too small for the bitmap has no such event.
    if io.window() < transport::CONFIG + DATA as usize {
        return false;
    }
    io.write8(transport::CONFIG + SELECT, EV_BITS);
    io.write8(transport::CONFIG + SUBSEL, event);
    let byte = |offset| transport::read_config(io, offset, 1);
    byte(SIZE).is_some_and(|size| code / 8 < size)
        && byte(DATA + code / 8).is_some_and(|bits| bits & 1 << (code % 8) != 0)
}
