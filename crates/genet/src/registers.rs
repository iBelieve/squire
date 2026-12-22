//! The controller's registers, by their offset, and the bits in them that
//! the kernel uses.

pub const REVISION: usize = 0x000;
pub const PORT: usize = 0x004;
/// The cable's end is a gigabit chip outside this one.
pub const PORT_EXTERNAL: u32 = 3;
pub const RECEIVE_FLUSH: usize = 0x008;
/// How the external chip is connected.
pub const EXTERNAL: usize = 0x08c;
pub const EXTERNAL_LINK: u32 = 1 << 4;
pub const EXTERNAL_OFF: u32 = 1 << 5;
pub const EXTERNAL_RGMII: u32 = 1 << 6;
pub const EXTERNAL_NO_DELAY: u32 = 1 << 16;

pub const INTERRUPT_CLEAR: usize = 0x208;
/// Writing ones here masks interrupts, and at the next, unmasks them.
pub const INTERRUPT_MASK: usize = 0x210;
pub const INTERRUPT_UNMASK: usize = 0x214;
pub const FRAME_ARRIVED: u32 = 1 << 13;

pub const RECEIVE_BUFFERS: usize = 0x300;
pub const BUFFER_SIZES: usize = 0x3b4;
pub const SEND_BUFFERS_CONTROL: usize = 0x600;

pub const COMMAND: usize = 0x808;
pub const COMMAND_SEND: u32 = 1 << 0;
pub const COMMAND_RECEIVE: u32 = 1 << 1;
pub const COMMAND_RUN: u32 = COMMAND_SEND | COMMAND_RECEIVE;
/// 0, 1 or 2 here: 10, 100 or 1000 Mbit/s.
pub const COMMAND_SPEED: u32 = 2;
pub const COMMAND_IGNORE_PAUSE: u32 = 1 << 8 | 1 << 28;
pub const COMMAND_HALF_DUPLEX: u32 = 1 << 10;
/// The bits that depend on the link.
pub const COMMAND_LINK: u32 = 0b11 << COMMAND_SPEED | COMMAND_HALF_DUPLEX;
pub const COMMAND_RESET: u32 = 1 << 13;
pub const COMMAND_LOOPBACK: u32 = 1 << 15;
pub const MAC_HIGH: usize = 0x80c;
pub const MAC_LOW: usize = 0x810;
pub const MAX_LENGTH: usize = 0x814;
pub const SEND_FLUSH: usize = 0xb34;
/// Resets the counters of frames.
pub const COUNTERS: usize = 0xd80;
/// Reads and writes the external chip's registers.
pub const MDIO: usize = 0xe14;
pub const MDIO_WRITE: u32 = 1 << 26;
pub const MDIO_READ: u32 = 1 << 27;
pub const MDIO_FAILED: u32 = 1 << 28;
pub const MDIO_BUSY: u32 = 1 << 29;
/// Which addresses to receive: a bit for each filter, then the filters, of
/// 8 bytes.
pub const FILTERS_ON: usize = 0xe50;
pub const FILTERS: usize = 0xe54;

/// The descriptors for received frames, and for frames to send. Each is
/// three words: the length and status, and the buffer's address.
pub const RECEIVE: usize = 0x2000;
pub const SEND: usize = 0x4000;
pub const DESCRIPTOR_SIZE: usize = 12;
/// In a descriptor's status: a frame starts and ends in this buffer.
pub const WHOLE_FRAME: u32 = 1 << 13 | 1 << 14;
/// Overrun, bad checksum, other errors, not whole bytes.
pub const RECEIVE_ERRORS: u32 = 0b1111;
/// Send the frame's checksum after it.
pub const SEND_CHECKSUM: u32 = 1 << 6;
pub const SEND_QUEUE_TAG: u32 = 0x3f << 7;

/// The queue the kernel uses, of the 17: the one for all frames that are
/// not sorted into the others.
pub const QUEUE: usize = 16;
pub const RECEIVE_QUEUE: usize = RECEIVE + 0xc00 + 0x40 * QUEUE;
pub const SEND_QUEUE: usize = SEND + 0xc00 + 0x40 * QUEUE;
// Each queue's registers. Places among the descriptors count words. The two
// directions differ in which side reads and which writes.
pub const RECEIVE_PRODUCED: usize = RECEIVE_QUEUE + 0x08;
pub const RECEIVE_CONSUMED: usize = RECEIVE_QUEUE + 0x0c;
pub const SEND_CONSUMED: usize = SEND_QUEUE + 0x08;
pub const SEND_PRODUCED: usize = SEND_QUEUE + 0x0c;
pub const QUEUE_READ: usize = 0x00;
pub const QUEUE_SIZES: usize = 0x10;
pub const QUEUE_START: usize = 0x14;
pub const QUEUE_END: usize = 0x1c;
pub const QUEUE_DONE_THRESHOLD: usize = 0x24;
pub const QUEUE_FLOW: usize = 0x28;
pub const QUEUE_WRITE: usize = 0x2c;

/// Each direction's own registers, after those of its queues.
pub const RECEIVE_DMA: usize = RECEIVE + 0x1040;
pub const SEND_DMA: usize = SEND + 0x1040;
pub const DMA_QUEUES: usize = 0x00;
pub const DMA_CONTROL: usize = 0x04;
pub const DMA_ON: u32 = 1;
pub const DMA_STATUS: usize = 0x08;
pub const DMA_IS_OFF: u32 = 1;
pub const DMA_BURST: usize = 0x0c;
