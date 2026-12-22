//! The Raspberry Pi 4's Ethernet controller, a Broadcom GENET (version 5),
//! with the kernel in charge of its memory.
//!
//! The controller reads and writes frames by physical address, and the
//! addresses are in its registers. So, as for virtio (`squire-virtio`) and
//! USB (`squire-usb`), only the kernel touches them, and a driver component
//! gets frames as copies. The kernel also does what little else there is,
//! the setup and the cable's speed, because it sends its own log through
//! the card before any component runs, and after the kernel panicked.
//!
//! [`Card`] never waits for the network: whoever has it calls
//! [`Card::check_link`] now and then to notice the cable, and looks for
//! frames. Nothing here allocates memory after the start, except
//! [`Card::receive`], so that the rest can run in an interrupt handler.
//!
//! There is no public documentation of the controller. The registers are
//! those that Linux's `bcmgenet` and FreeBSD's `genet` drivers name.
//!
//! Nothing here touches hardware directly: registers go through
//! [`Registers`] and memory through [`Dma`], so it all runs in host unit
//! tests, against a simulated controller.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod phy;
mod registers;

pub use phy::Link;
pub use squire_virtio::{Dma, Region};

#[cfg(test)]
mod tests;

use alloc::vec::Vec;
use registers::*;
use squire_virtio::PAGE_SIZE;

/// The controller's register window, as the platform reaches it. A write
/// must reach the controller after every write to memory before it, and
/// reads of memory must come after a register read before them.
pub trait Registers: Sync {
    /// The 32-bit register at byte `offset`.
    fn read32(&self, offset: usize) -> u32;

    /// Write the 32-bit register at byte `offset`.
    fn write32(&self, offset: usize, value: u32);

    /// Do nothing for `us` microseconds.
    fn delay_us(&self, us: u64);
}

/// The smallest frame a driver can send: an Ethernet header.
pub const MIN_FRAME: usize = 14;

/// The largest: that and 1500 bytes. The checksum after it is the
/// controller's.
pub const MAX_FRAME: usize = 1514;

/// The shortest frame on the wire, without its checksum. Shorter ones get
/// zeros at their end.
const MIN_ON_WIRE: usize = 60;

/// What a buffer holds before a frame: a status block, which the kernel
/// does not use, and when receiving, 2 bytes that align the IP header.
const STATUS_BLOCK: usize = 64;
const RECEIVED_AT: usize = STATUS_BLOCK + 2;

/// The descriptors of each direction. The controller has this many, in its
/// registers, for all its queues; the kernel gives them all to one.
const DESCRIPTORS: u16 = 256;

/// A buffer's size: a frame and what is before it, well within the 4 KiB
/// that a descriptor can say.
const BUFFER: usize = 2048;

/// The buffers for sending: how many frames can wait to go out.
const SEND_BUFFERS: u16 = 64;

/// How many received frames wait for [`Card::receive`] before the oldest
/// are dropped, so that there is room for new ones when nobody takes them.
const MAX_WAITING: u16 = 192;

const PAGES: usize = (DESCRIPTORS + SEND_BUFFERS) as usize * BUFFER / PAGE_SIZE;

/// Why a frame was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// It is not [`MIN_FRAME`] to [`MAX_FRAME`] bytes long.
    BadSize(usize),
    /// No cable is connected, or its two ends have not agreed on a speed
    /// yet.
    NoLink,
    /// All buffers have frames that are not out yet.
    Busy,
}

/// The controller, sending and receiving. Dropping it stops the hardware
/// before its memory goes back.
pub struct Card {
    registers: &'static dyn Registers,
    dma: &'static dyn Dma,
    /// The buffers: one for each descriptor for receiving, then those for
    /// sending.
    memory: Option<Region>,
    mac: [u8; 6],
    link: Option<Link>,
    /// Frames so far, by the controller's count, which wraps around: those
    /// [`Card::look`] has seen, and those taken or dropped.
    seen: u16,
    taken: u16,
    /// Frames given to the controller to send, by its count.
    sent: u16,
}

impl Card {
    /// Reset the controller and start it. `mac` is its address, if the
    /// firmware said; otherwise it is the one the controller has. The link
    /// comes up later: see [`Card::check_link`].
    pub fn start(
        registers: &'static dyn Registers,
        dma: &'static dyn Dma,
        mac: Option<[u8; 6]>,
    ) -> Result<Card, &'static str> {
        if registers.read32(REVISION) >> 24 & 0xf != 6 {
            return Err("not a GENET version 5");
        }
        // Before the reset, which can forget it.
        let mac = mac
            .or_else(|| Some(read_mac(registers)))
            .filter(|mac| *mac != [0; 6] && mac[0] & 1 == 0)
            .ok_or("it has no MAC address")?;
        // The firmware can have left it running, when it loaded the kernel
        // over the network.
        stop(registers)?;
        let memory = dma.alloc(PAGES).ok_or("no memory for its buffers")?;
        let mut card = Card {
            registers,
            dma,
            memory: Some(memory),
            mac,
            link: None,
            seen: 0,
            taken: 0,
            sent: 0,
        };
        card.reset();
        card.start_queues();
        phy::init(registers)?;
        Ok(card)
    }

    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// The link's speed, if there was one at the last [`Card::check_link`].
    pub fn link(&self) -> Option<Link> {
        self.link
    }

    /// Ask the cable's end whether there is a link, and set the controller
    /// to its speed if it is new. Returns whether that changed. Takes about
    /// 0.1 ms.
    pub fn check_link(&mut self) -> bool {
        // An error is no link: the next look can go better.
        let link = phy::link(self.registers).unwrap_or(None);
        if link == self.link {
            return false;
        }
        self.link = link;
        let mut command = self.registers.read32(COMMAND) & !(COMMAND_RUN | COMMAND_LINK);
        if let Some(link) = link {
            command |= COMMAND_RUN | link.command();
        }
        self.registers.write32(COMMAND, command);
        true
    }

    /// Send `frame`: destination and source address, type and payload.
    pub fn send(&mut self, frame: &[u8]) -> Result<(), SendError> {
        if !(MIN_FRAME..=MAX_FRAME).contains(&frame.len()) {
            return Err(SendError::BadSize(frame.len()));
        }
        if self.link.is_none() {
            return Err(SendError::NoLink);
        }
        if self.unsent() >= SEND_BUFFERS {
            return Err(SendError::Busy);
        }
        let buffer = DESCRIPTORS as usize + (self.sent % SEND_BUFFERS) as usize;
        let len = frame.len().max(MIN_ON_WIRE);
        let at = self.buffer(buffer);
        // SAFETY: the buffer has room for the status block and the longest
        // frame, and the controller is done with it, as fewer than all
        // buffers wait.
        unsafe {
            at.write_bytes(0, STATUS_BLOCK + len);
            at.add(STATUS_BLOCK)
                .copy_from_nonoverlapping(frame.as_ptr(), frame.len());
        }
        let descriptor = SEND + DESCRIPTOR_SIZE * (self.sent % DESCRIPTORS) as usize;
        self.write_address(descriptor, buffer);
        let status = ((STATUS_BLOCK + len) as u32) << 16 | WHOLE_FRAME | SEND_QUEUE_TAG | SEND_CHECKSUM;
        self.registers.write32(descriptor, status);
        self.sent = self.sent.wrapping_add(1);
        self.registers.write32(SEND_PRODUCED, self.sent.into());
        Ok(())
    }

    /// How many frames are not out yet.
    pub fn unsent(&self) -> u16 {
        let done = self.registers.read32(SEND_CONSUMED) as u16;
        self.sent.wrapping_sub(done)
    }

    /// Show `see` the frames that arrived since the last call, which stay
    /// for [`Card::receive`]. If nobody took any for long, the oldest are
    /// dropped.
    pub fn look(&mut self, mut see: impl FnMut(&[u8])) {
        let arrived = self.arrived();
        while self.seen != arrived {
            if let Some(frame) = self.frame(self.seen) {
                see(frame);
            }
            self.seen = self.seen.wrapping_add(1);
        }
        if arrived.wrapping_sub(self.taken) > MAX_WAITING {
            self.take_up_to(arrived.wrapping_sub(MAX_WAITING / 2));
        }
    }

    /// Whether there is a frame to receive.
    pub fn has_frames(&self) -> bool {
        self.arrived() != self.taken
    }

    /// The oldest frame that is left, if there is one.
    pub fn receive(&mut self) -> Option<Vec<u8>> {
        let arrived = self.arrived();
        while self.taken != arrived {
            let frame = self.frame(self.taken).map(Vec::from);
            if self.seen == self.taken {
                // `look` comes too late for this one.
                self.seen = self.seen.wrapping_add(1);
            }
            self.take_up_to(self.taken.wrapping_add(1));
            if frame.is_some() {
                return frame;
            }
        }
        None
    }

    /// Lower the interrupt, until the next frame arrives.
    pub fn acknowledge(&self) {
        self.registers.write32(INTERRUPT_CLEAR, !0);
    }

    fn arrived(&self) -> u16 {
        self.registers.read32(RECEIVE_PRODUCED) as u16
    }

    /// Give the controller the buffers before frame `to` again.
    fn take_up_to(&mut self, to: u16) {
        self.taken = to;
        self.registers.write32(RECEIVE_CONSUMED, to.into());
    }

    /// Frame number `frame`, which arrived and is not taken, unless it is
    /// broken.
    fn frame(&self, frame: u16) -> Option<&[u8]> {
        let buffer = (frame % DESCRIPTORS) as usize;
        let status = self.registers.read32(RECEIVE + DESCRIPTOR_SIZE * buffer);
        if status & WHOLE_FRAME != WHOLE_FRAME || status & RECEIVE_ERRORS != 0 {
            return None;
        }
        let len = ((status >> 16 & 0xfff) as usize).checked_sub(RECEIVED_AT)?;
        if !(MIN_FRAME..=MAX_FRAME).contains(&len) {
            return None;
        }
        // SAFETY: in the buffer, as just checked, which the controller does
        // not write to until the frame is taken. That takes `&mut self`.
        Some(unsafe { core::slice::from_raw_parts(self.buffer(buffer).add(RECEIVED_AT), len) })
    }

    fn region(&self) -> &Region {
        self.memory.as_ref().expect("there until dropped")
    }

    /// Where buffer `index` is for the kernel.
    fn buffer(&self, index: usize) -> *mut u8 {
        assert!(index < (DESCRIPTORS + SEND_BUFFERS) as usize);
        // SAFETY: in the region, as just checked.
        unsafe { self.region().virt.as_ptr().add(index * BUFFER) }
    }

    /// Put the address of buffer `index` in `descriptor`.
    fn write_address(&self, descriptor: usize, index: usize) {
        let address = self.region().phys + (index * BUFFER) as u64;
        self.registers.write32(descriptor + 4, address as u32);
        self.registers.write32(descriptor + 8, (address >> 32) as u32);
    }

    /// Reset the part that talks to the cable, and set it up.
    fn reset(&mut self) {
        let registers = self.registers;
        registers.write32(PORT, PORT_EXTERNAL);
        registers.write32(RECEIVE_FLUSH, 1 << 1);
        registers.delay_us(10);
        registers.write32(RECEIVE_FLUSH, 0);
        registers.delay_us(10);
        // In loopback, so that it has a clock whatever the cable does.
        registers.write32(COMMAND, 0);
        registers.write32(COMMAND, COMMAND_RESET | COMMAND_LOOPBACK);
        registers.delay_us(10);
        registers.write32(COMMAND, COMMAND_IGNORE_PAUSE);

        registers.write32(INTERRUPT_MASK, !0);
        registers.write32(INTERRUPT_CLEAR, !0);
        registers.write32(COUNTERS, 0b111);
        registers.write32(COUNTERS, 0);
        registers.write32(MAX_LENGTH, 1536);
        // A status block before each frame, both ways, and 2 bytes more
        // before those received.
        registers.write32(RECEIVE_BUFFERS, registers.read32(RECEIVE_BUFFERS) | 0b11);
        registers.write32(SEND_BUFFERS_CONTROL, registers.read32(SEND_BUFFERS_CONTROL) | 1);
        registers.write32(BUFFER_SIZES, 1);
        // Receive what is for this address, and broadcasts.
        let [a, b, c, d, e, f] = self.mac;
        registers.write32(MAC_HIGH, u32::from_be_bytes([a, b, c, d]));
        registers.write32(MAC_LOW, u32::from_be_bytes([0, 0, e, f]));
        for (i, [a, b, c, d, e, f]) in [[0xff; 6], self.mac].into_iter().enumerate() {
            registers.write32(FILTERS + i * 8, u32::from_be_bytes([0, 0, a, b]));
            registers.write32(FILTERS + i * 8 + 4, u32::from_be_bytes([c, d, e, f]));
        }
        // The first filter's bit is the highest of 17.
        registers.write32(FILTERS_ON, 0b11 << 15);
        // The cable's end is a chip of its own, connected by RGMII. It
        // delays the clock of what it receives, and this side of what it
        // sends.
        let external = registers.read32(EXTERNAL) & !(EXTERNAL_OFF | EXTERNAL_NO_DELAY);
        registers.write32(EXTERNAL, external | EXTERNAL_LINK | EXTERNAL_RGMII);
    }

    /// Give the controller its buffers, and start both directions.
    fn start_queues(&mut self) {
        let registers = self.registers;
        let last_word = u32::from(DESCRIPTORS) * 3 - 1;
        let sizes = u32::from(DESCRIPTORS) << 16 | BUFFER as u32;
        for queue in [RECEIVE_QUEUE, SEND_QUEUE] {
            registers.write32(queue + QUEUE_START, 0);
            registers.write32(queue + QUEUE_START + 4, 0);
            registers.write32(queue + QUEUE_END, last_word);
            registers.write32(queue + QUEUE_END + 4, 0);
            registers.write32(queue + QUEUE_SIZES, sizes);
            // An interrupt for every frame.
            registers.write32(queue + QUEUE_DONE_THRESHOLD, 1);
        }
        for i in 0..DESCRIPTORS as usize {
            self.write_address(RECEIVE + DESCRIPTOR_SIZE * i, i);
        }

        // The controller's own counts may not go back to 0 when told to
        // (U-Boot found that), so go on from what they are. The place
        // in the descriptors goes with the count.
        registers.write32(RECEIVE_PRODUCED, 0);
        self.taken = self.arrived();
        self.seen = self.taken;
        registers.write32(RECEIVE_CONSUMED, self.taken.into());
        registers.write32(SEND_CONSUMED, 0);
        self.sent = registers.read32(SEND_CONSUMED) as u16;
        registers.write32(SEND_PRODUCED, self.sent.into());
        for (queue, count) in [(RECEIVE_QUEUE, self.taken), (SEND_QUEUE, self.sent)] {
            let word = u32::from(count % DESCRIPTORS) * 3;
            for pointer in [QUEUE_READ, QUEUE_WRITE] {
                registers.write32(queue + pointer, word);
                registers.write32(queue + pointer + 4, 0);
            }
        }
        registers.write32(RECEIVE_QUEUE + QUEUE_FLOW, 5 << 16 | u32::from(DESCRIPTORS) >> 4);
        registers.write32(SEND_QUEUE + QUEUE_FLOW, 0);

        for direction in [RECEIVE_DMA, SEND_DMA] {
            // The longest burst that the BCM2711 can do.
            registers.write32(direction + DMA_BURST, 8);
            registers.write32(direction + DMA_QUEUES, 1 << QUEUE);
            registers.write32(direction + DMA_CONTROL, 1 << (QUEUE + 1) | DMA_ON);
        }
        registers.write32(INTERRUPT_UNMASK, FRAME_ARRIVED);
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        let stopped = stop(self.registers).is_ok();
        if let Some(memory) = self.memory.take()
            && stopped
        {
            // SAFETY: from this allocator, and the controller stopped using
            // it. (If it did not stop, the memory is lost.)
            unsafe { self.dma.free(memory) };
        }
    }
}

/// Stop sending, receiving and all access to memory.
fn stop(registers: &dyn Registers) -> Result<(), &'static str> {
    registers.write32(INTERRUPT_MASK, !0);
    registers.write32(COMMAND, registers.read32(COMMAND) & !COMMAND_RECEIVE);
    for direction in [RECEIVE_DMA, SEND_DMA] {
        // One that never ran may not say that it is off.
        if registers.read32(direction + DMA_CONTROL) & DMA_ON == 0 {
            continue;
        }
        registers.write32(direction + DMA_CONTROL, 0);
        let mut tries = 0;
        while registers.read32(direction + DMA_STATUS) & DMA_IS_OFF == 0 {
            tries += 1;
            if tries > 5000 {
                return Err("it does not stop");
            }
            registers.delay_us(1);
        }
    }
    registers.write32(COMMAND, registers.read32(COMMAND) & !COMMAND_SEND);
    registers.write32(SEND_FLUSH, 1);
    registers.delay_us(10);
    registers.write32(SEND_FLUSH, 0);
    Ok(())
}

/// The address the controller has now.
fn read_mac(registers: &dyn Registers) -> [u8; 6] {
    let [a, b, c, d] = registers.read32(MAC_HIGH).to_be_bytes();
    let [_, _, e, f] = registers.read32(MAC_LOW).to_be_bytes();
    [a, b, c, d, e, f]
}
