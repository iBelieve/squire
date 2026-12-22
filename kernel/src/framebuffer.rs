//! A framebuffer from the Raspberry Pi's firmware: memory whose contents it
//! shows on the display it found at boot (HDMI). The kernel asks for one
//! through the firmware's mailbox, with "property" messages:
//! <https://github.com/raspberrypi/firmware/wiki/Mailbox-property-interface>.

use crate::timer;
use core::cell::UnsafeCell;
use core::ops::Range;
use core::ptr::{read_volatile, write_volatile};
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

// The mailbox's registers: the first mailbox carries messages to the
// kernel, the second to the firmware, each with its status.
const READ: usize = 0x00;
const READ_STATUS: usize = 0x18;
const WRITE: usize = 0x20;
const WRITE_STATUS: usize = 0x38;
const STATUS_FULL: u32 = 1 << 31;
const STATUS_EMPTY: u32 = 1 << 30;

/// The mailbox channel for property messages. A message's address has it in
/// its low 4 bits.
const PROPERTY_CHANNEL: u32 = 8;

/// Where the firmware's processor sees the first GiB of RAM, past its cache.
const BUS_RAM: u32 = 0xc000_0000;
const GIB: usize = 1 << 30;

const RESPONSE_OK: u32 = 0x8000_0000;
const GET_DISPLAY_SIZE: u32 = 0x0004_0003;
const SET_DISPLAY_SIZE: u32 = 0x0004_8003;
const SET_BUFFER_SIZE: u32 = 0x0004_8004;
const SET_DEPTH: u32 = 0x0004_8005;
const ALLOCATE_BUFFER: u32 = 0x0004_0001;
const GET_PITCH: u32 = 0x0004_0008;

/// A property message, of 32 words: the longest here takes 28.
#[repr(C, align(16))]
struct Message([u32; 32]);

/// The message to the firmware, with its answers. Not on the stack: the
/// firmware could still write to it after the kernel stopped waiting.
struct MessageCell(UnsafeCell<Message>);

// SAFETY: only `init` uses it, once, before there is anything else to run.
unsafe impl Sync for MessageCell {}

static MESSAGE: MessageCell = MessageCell(UnsafeCell::new(Message([0; 32])));

struct Mailbox {
    registers: usize,
}

impl Mailbox {
    fn read(&self, offset: usize) -> u32 {
        // SAFETY: one of the mailbox's registers above.
        unsafe { read_volatile((self.registers + offset) as *const u32) }
    }

    /// Wait until `status` does not have `busy` set, for a second at most.
    fn wait(&self, status: usize, busy: u32) -> Option<()> {
        let start = timer::counter();
        while self.read(status) & busy != 0 {
            if timer::counter() - start > timer::counter_freq() {
                return None;
            }
            core::hint::spin_loop();
        }
        Some(())
    }

    /// Send the firmware one message of several requests, each a tag and the
    /// words that go with it, and put its answers in their place. `None` if
    /// it does not answer, or not all of them.
    fn ask<const N: usize>(&mut self, mut requests: [(u32, [u32; 2]); N]) -> Option<[[u32; 2]; N]> {
        // Per request: the tag, room for the answer in bytes, a word the
        // firmware sets, and the two words. Then an end tag, 0.
        const REQUEST: usize = 5;
        let mut message = Message([0; 32]);
        let len = 2 + N * REQUEST + 1;
        message.0[0] = (len * size_of::<u32>()) as u32;
        for (i, (tag, words)) in requests.iter().enumerate() {
            message.0[2 + i * REQUEST..][..REQUEST].copy_from_slice(&[*tag, 8, 0, words[0], words[1]]);
        }

        let shared = MESSAGE.0.get();
        let address = shared as usize;
        if address + size_of::<Message>() > GIB {
            return None;
        }
        let mail = BUS_RAM | address as u32 | PROPERTY_CHANNEL;
        self.wait(WRITE_STATUS, STATUS_FULL)?;
        // SAFETY: `shared` is a whole message in a static, which the firmware
        // has only from the register's write to its answer. (If that does
        // not come, `init` gives up and never touches it again.) Barriers
        // order the writes to it before the register's, and the reads
        // after; the caches are off (see `init`), so both sides see the
        // memory itself.
        let message = unsafe {
            write_volatile(shared, message);
            crate::arch::data_sync_barrier();
            write_volatile((self.registers + WRITE) as *mut u32, mail);
            loop {
                self.wait(READ_STATUS, STATUS_EMPTY)?;
                if self.read(READ) == mail {
                    break;
                }
            }
            crate::arch::data_sync_barrier();
            read_volatile(shared)
        };
        if message.0[1] != RESPONSE_OK {
            return None;
        }
        for (i, (_, words)) in requests.iter_mut().enumerate() {
            let answer = &message.0[2 + i * REQUEST..][..REQUEST];
            if answer[2] & RESPONSE_OK == 0 {
                return None;
            }
            words.copy_from_slice(&answer[3..]);
        }
        Some(requests.map(|(_, words)| words))
    }
}

/// Ask the firmware for a framebuffer as large as the display. `None` if
/// there is no such firmware, or no display. Call before the MMU is on: the
/// firmware reads and writes RAM without looking in this processor's caches.
pub fn init(machine: &Machine) -> Option<Framebuffer> {
    let mut mailbox = Mailbox {
        registers: machine.firmware_mailbox.as_ref()?.start,
    };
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
