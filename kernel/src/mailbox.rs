//! Requests to the Raspberry Pi's firmware, which runs on a processor of its
//! own: "property" messages through a mailbox,
//! <https://github.com/raspberrypi/firmware/wiki/Mailbox-property-interface>.

use crate::timer;
use crate::uncached::UncachedDma;
use core::ops::Range;
use core::ptr::{read_volatile, write_volatile};
use squire_kernel::machine::Machine;
use squire_virtio::Dma;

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
pub const BUS_RAM: u32 = 0xc000_0000;
const GIB: usize = 1 << 30;

const RESPONSE_OK: u32 = 0x8000_0000;
/// A property message, of 32 words: the longest here takes 28.
#[repr(C, align(16))]
pub struct Message([u32; 32]);

impl Message {
    pub const fn new() -> Message {
        Message([0; 32])
    }
}

pub struct Mailbox {
    registers: usize,
    /// Memory for the messages, which both sides see as it is.
    memory: *mut Message,
}

/// The mailbox, once the MMU is on. Call only from the start of the kernel,
/// where nothing else runs that could use it.
pub fn open(machine: &Machine) -> Result<Mailbox, &'static str> {
    let registers = machine.firmware_mailbox.as_ref();
    let registers = registers.ok_or("there is no firmware to ask")?;
    let memory = UncachedDma.alloc(1).ok_or("no memory for a message")?;
    // SAFETY: the device tree says where the mailbox is. Nothing else uses
    // it now, or this memory, which is not cached, ever.
    Ok(unsafe { Mailbox::new(registers, memory.virt.cast::<Message>().as_ptr()) })
}

impl Mailbox {
    /// The mailbox with these registers.
    ///
    /// # Safety
    ///
    /// They must be a Raspberry Pi mailbox's, and nothing else may use it.
    /// `memory` must be memory that nothing else uses, from now on: the
    /// firmware could still write to it after the kernel stopped waiting.
    /// It must not be cached, as the firmware does not see what is in this
    /// processor's caches.
    pub unsafe fn new(registers: &Range<usize>, memory: *mut Message) -> Mailbox {
        let registers = registers.start;
        Mailbox { registers, memory }
    }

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
    pub fn ask<const N: usize, const WORDS: usize>(
        &mut self,
        mut requests: [(u32, [u32; WORDS]); N],
    ) -> Option<[[u32; WORDS]; N]> {
        // Per request: the tag, room for the answer in bytes, a word the
        // firmware sets, and the words. Then an end tag, 0.
        let request = 3 + WORDS;
        let mut message = Message::new();
        let len = 2 + N * request + 1;
        message.0[0] = (len * size_of::<u32>()) as u32;
        for (i, (tag, words)) in requests.iter().enumerate() {
            let at = &mut message.0[2 + i * request..][..request];
            at[0] = *tag;
            at[1] = (WORDS * size_of::<u32>()) as u32;
            at[3..].copy_from_slice(words);
        }

        let address = self.memory as usize;
        if address + size_of::<Message>() > GIB {
            return None;
        }
        let mail = BUS_RAM | address as u32 | PROPERTY_CHANNEL;
        self.wait(WRITE_STATUS, STATUS_FULL)?;
        // SAFETY: `memory` is a whole message that nothing else uses (see
        // `new`), and the firmware has it only from the register's write to
        // its answer. Barriers order the writes to it before the register's,
        // and the reads after.
        let message = unsafe {
            write_volatile(self.memory, message);
            crate::arch::data_sync_barrier();
            write_volatile((self.registers + WRITE) as *mut u32, mail);
            loop {
                self.wait(READ_STATUS, STATUS_EMPTY)?;
                if self.read(READ) == mail {
                    break;
                }
            }
            crate::arch::data_sync_barrier();
            read_volatile(self.memory)
        };
        if message.0[1] != RESPONSE_OK {
            return None;
        }
        for (i, (_, words)) in requests.iter_mut().enumerate() {
            let answer = &message.0[2 + i * request..][..request];
            if answer[2] & RESPONSE_OK == 0 {
                return None;
            }
            words.copy_from_slice(&answer[3..]);
        }
        Some(requests.map(|(_, words)| words))
    }
}
