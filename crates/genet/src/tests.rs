//! Tests against a simulated controller, which reads and writes frames at
//! the addresses in its descriptors, as the hardware does, and only in
//! memory that the allocator handed out and has not taken back.

extern crate std;

use crate::{Card, Dma, Link, MAX_FRAME, Region, Registers, SendError};
use core::ptr::NonNull;
use std::alloc::Layout;
use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::vec;
use std::vec::Vec;

const PAGE: usize = 4096;
const MAC: [u8; 6] = [0xdc, 0xa6, 0x32, 1, 2, 3];

const COMMAND: usize = 0x808;
const MDIO: usize = 0xe14;
const RECEIVE_QUEUE: usize = 0x3000;
const SEND_QUEUE: usize = 0x5000;
const PRODUCED: [usize; 2] = [RECEIVE_QUEUE + 8, SEND_QUEUE + 0xc];
const CONSUMED: [usize; 2] = [RECEIVE_QUEUE + 0xc, SEND_QUEUE + 8];
const DMA_CONTROL: [usize; 2] = [0x3044, 0x5044];
const DMA_STATUS: [usize; 2] = [0x3048, 0x5048];
const DMA_ON: u32 = 1 << 17 | 1;

/// DMA memory from the heap, where the "physical" address is the address.
#[derive(Default)]
struct Memory(Mutex<Vec<(NonNull<u8>, usize)>>);

// SAFETY: the pointers are only used under the mutex or by their owner.
unsafe impl Send for Memory {}
// SAFETY: as above.
unsafe impl Sync for Memory {}

impl Memory {
    /// The `len` bytes at `phys`, which must be in memory that is allocated.
    fn at(&self, phys: u64, len: usize) -> *mut u8 {
        for &(start, size) in self.0.lock().unwrap().iter() {
            let first = start.addr().get() as u64;
            if phys >= first && phys + len as u64 <= first + size as u64 {
                // SAFETY: inside that allocation.
                return unsafe { start.as_ptr().add((phys - first) as usize) };
            }
        }
        panic!("the controller used {phys:#x}, which is not DMA memory");
    }
}

// SAFETY: fresh, zeroed, page-aligned heap memory, owned by the caller.
unsafe impl Dma for Memory {
    fn alloc(&self, pages: usize) -> Option<Region> {
        let layout = Layout::from_size_align(pages * PAGE, PAGE).unwrap();
        // SAFETY: the layout is not empty.
        let virt = NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) })?;
        self.0.lock().unwrap().push((virt, pages * PAGE));
        Some(Region {
            phys: virt.addr().get() as u64,
            virt,
            pages,
        })
    }

    unsafe fn free(&self, region: Region) {
        let mut all = self.0.lock().unwrap();
        let i = all.iter().position(|(start, _)| *start == region.virt).unwrap();
        let (start, len) = all.remove(i);
        // SAFETY: allocated above with this layout.
        unsafe { std::alloc::dealloc(start.as_ptr(), Layout::from_size_align(len, PAGE).unwrap()) };
    }
}

#[derive(Default)]
struct State {
    registers: BTreeMap<usize, u32>,
    phy: BTreeMap<u32, u16>,
    /// Frames that went out.
    sent: Vec<Vec<u8>>,
    /// Whether frames to send wait.
    stuck: bool,
    /// Whether the counts stay when 0 is written to them.
    counts_stay: bool,
}

struct Fake {
    memory: &'static Memory,
    state: Mutex<State>,
}

impl State {
    fn get(&self, offset: usize) -> u32 {
        self.registers.get(&offset).copied().unwrap_or(0)
    }

    fn is_on(&self, direction: usize) -> bool {
        self.get(DMA_CONTROL[direction]) == DMA_ON && self.get(DMA_CONTROL[direction] - 4) == 1 << 16
    }

    /// Send what is in the queue, from where the read pointer is.
    fn send(&mut self, memory: &Memory) {
        while !self.stuck && self.is_on(1) && self.get(CONSUMED[1]) != self.get(PRODUCED[1]) {
            assert_eq!(self.get(COMMAND) & 1, 1, "sending is on");
            let word = self.get(SEND_QUEUE);
            let at = 0x4000 + word as usize * 4;
            let status = self.get(at);
            assert_eq!(status & 0x6000, 0x6000);
            let len = (status >> 16) as usize;
            let phys = u64::from(self.get(at + 4)) | u64::from(self.get(at + 8)) << 32;
            let from = memory.at(phys, len);
            // SAFETY: in an allocation, and the card is done writing it.
            let bytes = unsafe { core::slice::from_raw_parts(from, len) };
            assert!(bytes[..64].iter().all(|b| *b == 0), "a status block");
            self.sent.push(bytes[64..].into());
            self.registers.insert(SEND_QUEUE, (word + 3) % 768);
            let consumed = self.get(CONSUMED[1]) as u16;
            self.registers
                .insert(CONSUMED[1], consumed.wrapping_add(1).into());
        }
    }
}

impl Fake {
    fn new(memory: &'static Memory) -> Fake {
        let mut state = State::default();
        state.registers.insert(0, 0x0600_0000);
        state.registers.insert(DMA_STATUS[0], 1);
        state.registers.insert(DMA_STATUS[1], 1);
        // Can do everything up to 1000 Mbit/s, and so can the other end.
        state
            .phy
            .extend([(1, 0x7949), (4, 0x1e1), (5, 0x1e1), (9, 0x200), (10, 0x800)]);
        let state = Mutex::new(state);
        Fake { memory, state }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn plug(&self, link: bool) {
        let status = if link { 0x796d } else { 0x7949 };
        self.state().phy.insert(1, status);
    }

    /// A frame arrives. Returns whether there was room for it.
    fn arrive(&self, frame: &[u8], errors: u32) -> bool {
        let mut state = self.state();
        assert!(state.is_on(0) && state.get(COMMAND) & 2 != 0);
        let (produced, consumed) = (state.get(PRODUCED[0]) as u16, state.get(CONSUMED[0]) as u16);
        if produced.wrapping_sub(consumed) >= 256 {
            return false;
        }
        let word = state.get(RECEIVE_QUEUE);
        let at = 0x2000 + word as usize * 4;
        let phys = u64::from(state.get(at + 4)) | u64::from(state.get(at + 8)) << 32;
        let to = self.memory.at(phys, 2048);
        // SAFETY: in an allocation, and the kernel does not read this buffer
        // now.
        unsafe { to.add(66).copy_from_nonoverlapping(frame.as_ptr(), frame.len()) };
        let status = (66 + frame.len() as u32) << 16 | 0x6000 | errors;
        state.registers.insert(at, status);
        state.registers.insert(RECEIVE_QUEUE, (word + 3) % 768);
        state
            .registers
            .insert(PRODUCED[0], produced.wrapping_add(1).into());
        true
    }
}

impl Registers for Fake {
    fn read32(&self, offset: usize) -> u32 {
        assert!(offset.is_multiple_of(4) && offset < 0x1_0000);
        self.state().get(offset)
    }

    fn write32(&self, offset: usize, value: u32) {
        assert!(offset.is_multiple_of(4) && offset < 0x1_0000);
        let mut state = self.state();
        let is_count = offset == PRODUCED[0] || offset == CONSUMED[1];
        if is_count && state.counts_stay {
            return;
        }
        let mut value = value;
        if offset == MDIO && value & 1 << 29 != 0 {
            assert_eq!(value >> 21 & 0x1f, 1, "the PHY's address");
            let register = value >> 16 & 0x1f;
            value &= !(1 << 29);
            if value & 1 << 27 != 0 {
                value = value & !0xffff | u32::from(state.phy.get(&register).copied().unwrap_or(0));
            } else {
                state.phy.insert(register, value as u16);
            }
        }
        state.registers.insert(offset, value);
        for direction in 0..2 {
            if offset == DMA_CONTROL[direction] {
                state
                    .registers
                    .insert(DMA_STATUS[direction], u32::from(value & 1 == 0));
            }
        }
        state.send(self.memory);
    }

    fn delay_us(&self, _: u64) {}
}

/// Run `test` with a card. Afterwards the hardware must be off, and the
/// memory back.
fn with_card(test: impl FnOnce(&Fake, &mut Card)) {
    with_fake(|_| {}, test);
}

fn with_fake(prepare: impl FnOnce(&Fake), test: impl FnOnce(&Fake, &mut Card)) {
    let memory = Box::into_raw(Box::<Memory>::default());
    // SAFETY: freed below, once the card and the controller are gone.
    let fake = Box::into_raw(Box::new(Fake::new(unsafe { &*memory })));
    // SAFETY: as above.
    let (hardware, dma): (&'static Fake, &'static Memory) = unsafe { (&*fake, &*memory) };
    prepare(hardware);
    let mut card = Card::start(hardware, dma, Some(MAC)).unwrap();
    test(hardware, &mut card);
    drop(card);
    assert!(!hardware.state().is_on(0) && !hardware.state().is_on(1));
    assert!(dma.0.lock().unwrap().is_empty());
    // SAFETY: from `into_raw` above, and nothing uses them any more.
    unsafe {
        drop(Box::from_raw(fake));
        drop(Box::from_raw(memory));
    }
}

fn frame(len: usize, fill: u8) -> Vec<u8> {
    vec![fill; len]
}

#[test]
fn sends_once_there_is_a_link() {
    with_card(|fake, card| {
        assert!(!card.check_link());
        assert_eq!(card.send(&frame(100, 1)), Err(SendError::NoLink));
        fake.plug(true);
        assert!(card.check_link());
        assert!(!card.check_link(), "it is no news any more");
        let link = Link {
            speed: 1000,
            full_duplex: true,
        };
        assert_eq!(card.link(), Some(link));
        assert_eq!(fake.state().get(COMMAND) & 0b1111, 0b1011);

        card.send(&frame(100, 1)).unwrap();
        // A short one gets zeros up to the least that Ethernet can carry.
        card.send(&frame(14, 2)).unwrap();
        card.send(&frame(MAX_FRAME, 3)).unwrap();
        let short = [frame(14, 2), frame(46, 0)].concat();
        assert_eq!(fake.state().sent, [frame(100, 1), short, frame(MAX_FRAME, 3)]);
        assert_eq!(card.unsent(), 0);
        for len in [0, 13, MAX_FRAME + 1] {
            assert_eq!(card.send(&frame(len, 0)), Err(SendError::BadSize(len)));
        }

        fake.plug(false);
        assert!(card.check_link());
        assert_eq!(card.send(&frame(100, 1)), Err(SendError::NoLink));
        assert_eq!(fake.state().get(COMMAND) & 0b11, 0);
    });
}

#[test]
fn takes_the_best_speed_both_ends_have() {
    let cases = [
        (0x800, 0x1e1, 1000, true, 0b10),
        (0, 0x1e1, 100, true, 0b01),
        (0, 0x0a1, 100, false, 0b01 | 1 << 8),
        (0, 0x061, 10, true, 0),
        (0, 0x021, 10, false, 1 << 8),
    ];
    with_card(|fake, card| {
        for (theirs_1000, theirs, speed, full_duplex, command) in cases {
            fake.plug(false);
            card.check_link();
            fake.state().phy.extend([(10, theirs_1000), (5, theirs)]);
            fake.plug(true);
            card.check_link();
            assert_eq!(card.link(), Some(Link { speed, full_duplex }));
            assert_eq!(fake.state().get(COMMAND) >> 2 & 0b1_0000_0011, command);
        }
    });
}

#[test]
fn waits_for_room_to_send() {
    with_card(|fake, card| {
        fake.plug(true);
        card.check_link();
        fake.state().stuck = true;
        for i in 0..64 {
            card.send(&frame(60, i)).unwrap();
        }
        assert_eq!(card.send(&frame(60, 64)), Err(SendError::Busy));
        assert_eq!(card.unsent(), 64);
        fake.state().stuck = false;
        fake.state().send(fake.memory);
        // More than there are descriptors.
        for i in 64..=255 {
            card.send(&frame(60, i)).unwrap();
        }
        for i in 0..100 {
            card.send(&frame(60, i)).unwrap();
        }
        let sent: Vec<u8> = fake.state().sent.iter().map(|f| f[0]).collect();
        assert_eq!(sent, (0..=255).chain(0..100).collect::<Vec<u8>>());
    });
}

#[test]
fn receives_in_order_and_drops_broken_frames() {
    with_card(|fake, card| {
        fake.plug(true);
        card.check_link();
        assert!(!card.has_frames());
        assert_eq!(card.receive(), None);
        // More than there are descriptors, a few at a time.
        for i in 0..150u8 {
            assert!(fake.arrive(&frame(60, i), 0));
            assert!(fake.arrive(&frame(60, 0xee), 1 << 1));
            assert!(fake.arrive(&frame(7, 0xee), 0));
            assert!(fake.arrive(&frame(MAX_FRAME, i), 0));
            assert!(card.has_frames());
            assert_eq!(card.receive(), Some(frame(60, i)));
            assert_eq!(card.receive(), Some(frame(MAX_FRAME, i)));
            assert_eq!(card.receive(), None);
            assert!(!card.has_frames());
        }
    });
}

#[test]
fn looking_at_frames_leaves_them() {
    with_card(|fake, card| {
        fake.plug(true);
        card.check_link();
        let look = |card: &mut Card| {
            let mut seen = Vec::new();
            card.look(|frame| seen.push(frame[0]));
            seen
        };
        for i in 1..=3 {
            fake.arrive(&frame(60, i), 0);
        }
        assert_eq!(look(card), [1, 2, 3]);
        assert_eq!(look(card), []);
        assert_eq!(card.receive(), Some(frame(60, 1)));
        fake.arrive(&frame(60, 4), 0);
        assert_eq!(look(card), [4]);
        for i in 2..=4 {
            assert_eq!(card.receive(), Some(frame(60, i)));
        }
        // What was taken first is not shown.
        fake.arrive(&frame(60, 5), 0);
        assert_eq!(card.receive(), Some(frame(60, 5)));
        assert_eq!(look(card), []);
    });
}

#[test]
fn makes_room_when_nobody_takes_frames() {
    with_card(|fake, card| {
        fake.plug(true);
        card.check_link();
        let mut seen = 0;
        for i in 0..1000u32 {
            assert!(fake.arrive(&frame(60, i as u8), 0), "there is room for {i}");
            card.look(|_| seen += 1);
        }
        assert_eq!(seen, 1000);
        // The newest are there, in order.
        let mut left = Vec::new();
        while let Some(frame) = card.receive() {
            left.push(frame[0]);
        }
        assert!(left.len() > 90 && left.len() < 256);
        let newest: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        assert_eq!(left, newest[1000 - left.len()..]);
    });
}

#[test]
fn goes_on_from_where_the_firmware_left() {
    let prepare = |fake: &Fake| {
        let mut state = fake.state();
        state.counts_stay = true;
        state.registers.insert(PRODUCED[0], 0xfffe);
        state.registers.insert(CONSUMED[1], 0x1234);
        // It is still running, with a link.
        for direction in 0..2 {
            state.registers.insert(DMA_CONTROL[direction], DMA_ON);
            state.registers.insert(DMA_STATUS[direction], 0);
        }
        state.phy.insert(1, 0x796d);
    };
    with_fake(prepare, |fake, card| {
        assert!(!fake.state().phy.contains_key(&0), "the link was not touched");
        assert!(card.check_link());
        fake.state().counts_stay = false;
        for i in 0..5 {
            card.send(&frame(60, i)).unwrap();
            fake.arrive(&frame(60, i), 0);
            assert_eq!(card.receive(), Some(frame(60, i)));
        }
        assert_eq!(fake.state().sent.len(), 5);
    });
}

#[test]
fn needs_an_address_and_the_right_controller() {
    static NO_MEMORY: Memory = Memory(Mutex::new(Vec::new()));
    let start = |prepare: fn(&mut State), mac| {
        let fake = Box::into_raw(Box::new(Fake::new(&NO_MEMORY)));
        // SAFETY: freed below, once the card is gone.
        let hardware: &'static Fake = unsafe { &*fake };
        prepare(&mut hardware.state());
        let mac = Card::start(hardware, &NO_MEMORY, mac).map(|card| card.mac());
        // SAFETY: from `into_raw` above.
        drop(unsafe { Box::from_raw(fake) });
        mac
    };
    assert_eq!(start(|_| {}, None), Err("it has no MAC address"));
    assert_eq!(start(|_| {}, Some([0; 6])), Err("it has no MAC address"));
    let set = |state: &mut State| {
        state.registers.insert(0x80c, 0x5254_0012);
        state.registers.insert(0x810, 0x3456);
    };
    assert_eq!(start(set, None), Ok([0x52, 0x54, 0, 0x12, 0x34, 0x56]));
    let old = |state: &mut State| {
        state.registers.insert(0, 0x0500_0000);
    };
    assert_eq!(start(old, Some(MAC)), Err("not a GENET version 5"));
    let silent = |state: &mut State| {
        state.phy.insert(1, 0xffff);
    };
    assert_eq!(
        start(silent, Some(MAC)),
        Err("the chip at its cable's end does not answer")
    );
}
