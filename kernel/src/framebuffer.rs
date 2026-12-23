//! A framebuffer from the Raspberry Pi's firmware: memory whose contents it
//! shows on the display it found at boot (HDMI). The kernel asks for one
//! through the firmware's mailbox (`mailbox.rs`).

use crate::mailbox::{BUS_RAM, Mailbox, Message};
use core::cell::UnsafeCell;
use core::ops::Range;
use core::ptr::write_volatile;
use squire_kernel::machine::Machine;
use squire_kernel::paging::PAGE_SIZE;
use squire_kernel::terminal::Screen;

/// Pixels of 32 bits each, in rows that start `stride` pixels apart.
pub struct Framebuffer {
    base: usize,
    width: usize,
    height: usize,
    stride: usize,
}

impl Framebuffer {
    /// The memory the pixels are in, in whole pages.
    pub fn memory(&self) -> Range<usize> {
        self.base..self.end().next_multiple_of(PAGE_SIZE)
    }

    fn end(&self) -> usize {
        self.base + self.stride * self.height * size_of::<u32>()
    }
}

impl Screen for Framebuffer {
    fn width(&self) -> usize {
        self.width
    }

    fn height(&self) -> usize {
        self.height
    }

    fn set(&mut self, x: usize, y: usize, lit: bool) {
        assert!(x < self.width && y < self.height);
        // Gray, so the order of red, green and blue makes no difference.
        let color = if lit { 0x00d0_d0d0 } else { 0 };
        let pixel = (self.base as *mut u32).wrapping_add(y * self.stride + x);
        // SAFETY: a pixel of the framebuffer (checked above), which the
        // firmware gave to the kernel, and which nothing else uses.
        unsafe { write_volatile(pixel, color) };
    }
}

const GET_DISPLAY_SIZE: u32 = 0x0004_0003;
const SET_DISPLAY_SIZE: u32 = 0x0004_8003;
const SET_BUFFER_SIZE: u32 = 0x0004_8004;
const SET_DEPTH: u32 = 0x0004_8005;
const ALLOCATE_BUFFER: u32 = 0x0004_0001;
const GET_PITCH: u32 = 0x0004_0008;

/// The memory for messages while there is no other.
struct MessageCell(UnsafeCell<Message>);

// SAFETY: only `init` uses it, once, before there is anything else to run.
unsafe impl Sync for MessageCell {}

static MESSAGE: MessageCell = MessageCell(UnsafeCell::new(Message::new()));

/// Ask the firmware for a framebuffer as large as the display. `None` if
/// there is no such firmware, or no display. Call before the MMU is on: the
/// firmware reads and writes RAM without looking in this processor's caches.
pub fn init(machine: &Machine) -> Option<Framebuffer> {
    let registers = machine.firmware_mailbox.as_ref()?;
    // SAFETY: the device tree says where the mailbox is, and only this uses
    // the static. The MMU and the caches are off.
    let mut mailbox = unsafe { Mailbox::new(registers, MESSAGE.0.get()) };
    let [size] = mailbox.ask([(GET_DISPLAY_SIZE, [0, 0])])?;
    if size.contains(&0) {
        return None;
    }
    // One message, as the firmware makes the framebuffer from all of it.
    let [size, _, [depth, _], [bus_address, len], [pitch, _]] = mailbox.ask([
        (SET_DISPLAY_SIZE, size),
        (SET_BUFFER_SIZE, size),
        (SET_DEPTH, [32, 0]),
        (ALLOCATE_BUFFER, [PAGE_SIZE as u32, 0]),
        (GET_PITCH, [0, 0]),
    ])?;
    let framebuffer = Framebuffer {
        base: (bus_address & !BUS_RAM) as usize,
        width: size[0] as usize,
        height: size[1] as usize,
        stride: pitch as usize / size_of::<u32>(),
    };
    let memory = framebuffer.memory();
    let usable = depth == 32
        && framebuffer.base != 0
        && framebuffer.base.is_multiple_of(PAGE_SIZE)
        && framebuffer.stride >= framebuffer.width
        && framebuffer.end() - framebuffer.base <= len as usize
        // It is the firmware's own memory, not what the kernel has as RAM.
        && !machine
            .ram
            .as_slice()
            .iter()
            .any(|ram| ram.start < memory.end && memory.start < ram.end);
    usable.then_some(framebuffer)
}
