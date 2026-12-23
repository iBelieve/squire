//! Tests against a simulated controller, which reads its rings and contexts
//! through the addresses in them, as the hardware does, and only in memory
//! that the allocator handed out and has not taken back. It has a keyboard
//! on its second port.

extern crate std;

use crate::{
    Controller, Dma, Event, Hub, InterruptEndpoint, Parent, Region, Registers, Request, Speed, Wait,
};
use core::future::Future;
use core::pin::pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};
use std::alloc::Layout;
use std::boxed::Box;
use std::collections::VecDeque;
use std::string::ToString;
use std::sync::Mutex;
use std::vec;
use std::vec::Vec;

const PAGE: usize = 4096;
const CONTEXT: u64 = 64;
const MS: u64 = 1_000_000;

/// DMA memory from the heap, where the "physical" address is the address.
#[derive(Default)]
struct Memory(Mutex<Vec<(NonNull<u8>, usize)>>);

// SAFETY: the pointers are only used under the mutex or by their owner.
unsafe impl Send for Memory {}
// SAFETY: as above.
unsafe impl Sync for Memory {}

impl Memory {
    /// The word at `phys`, which must be in memory that is allocated.
    fn word(&self, phys: u64) -> *mut u32 {
        assert!(phys.is_multiple_of(4));
        for &(start, len) in self.0.lock().unwrap().iter() {
            let first = start.addr().get() as u64;
            if (first..first + len as u64).contains(&phys) {
                // SAFETY: inside that allocation.
                return unsafe { start.as_ptr().add((phys - first) as usize).cast() };
            }
        }
        panic!("the controller used {phys:#x}, which is not DMA memory");
    }

    fn read(&self, phys: u64) -> u32 {
        // SAFETY: in an allocation, aligned; the test has one thread.
        unsafe { self.word(phys).read_volatile() }
    }

    fn read64(&self, phys: u64) -> u64 {
        u64::from(self.read(phys)) | u64::from(self.read(phys + 4)) << 32
    }

    fn write(&self, phys: u64, value: u32) {
        // SAFETY: as in `read`.
        unsafe { self.word(phys).write_volatile(value) }
    }

    fn trb(&self, phys: u64) -> [u32; 4] {
        core::array::from_fn(|i| self.read(phys + i as u64 * 4))
    }

    fn write_bytes(&self, phys: u64, bytes: &[u8]) {
        for (i, chunk) in bytes.chunks(4).enumerate() {
            let mut word = [0; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write(phys + i as u64 * 4, u32::from_le_bytes(word));
        }
    }
}

// SAFETY: zeroed, aligned, exclusively owned heap memory, which the
// controller here reaches at the same address.
unsafe impl Dma for Memory {
    fn alloc(&self, pages: usize) -> Option<Region> {
        let len = pages * PAGE;
        // SAFETY: a non-zero size.
        let virt = unsafe { std::alloc::alloc_zeroed(Layout::from_size_align(len, PAGE).unwrap()) };
        let virt = NonNull::new(virt)?;
        self.0.lock().unwrap().push((virt, len));
        let phys = virt.addr().get() as u64;
        Some(Region { phys, virt, pages })
    }

    unsafe fn free(&self, region: Region) {
        self.0.lock().unwrap().retain(|(start, _)| *start != region.virt);
        let layout = Layout::from_size_align(region.len(), PAGE).unwrap();
        // SAFETY: from `alloc`, with this layout.
        unsafe { std::alloc::dealloc(region.virt.as_ptr(), layout) };
    }
}

/// Where the simulated controller is in a ring.
#[derive(Clone, Copy, Default)]
struct Cursor {
    at: u64,
    cycle: u32,
}

impl Cursor {
    /// From a dequeue pointer with its cycle bit.
    fn new(dequeue: u64) -> Cursor {
        Cursor {
            at: dequeue & !0xf,
            cycle: dequeue as u32 & 1,
        }
    }

    /// The next TRB and its address, if there is one.
    fn next(&mut self, memory: &Memory) -> Option<([u32; 4], u64)> {
        loop {
            let trb = memory.trb(self.at);
            if trb[3] & 1 != self.cycle {
                return None;
            }
            if trb[3] >> 10 & 0x3f == 6 {
                self.at = u64::from(trb[0]) | u64::from(trb[1]) << 32;
                self.cycle ^= trb[3] >> 1 & 1;
                continue;
            }
            let at = self.at;
            self.at += 16;
            return Some((trb, at));
        }
    }
}

const OPERATIONAL: usize = 0x20;
const RUNTIME: usize = 0x1000;
const DOORBELLS: usize = 0x2000;
const PORTS: usize = 3;

#[derive(Default)]
struct State {
    registers: std::collections::HashMap<usize, u32>,
    ports: [u32; PORTS],
    commands: Cursor,
    events: Cursor,
    event_room: u64,
    /// Per slot: whether it is on, and its rings by endpoint context.
    slots: [Option<[Cursor; 32]>; 4],
    /// The input contexts of the commands, for the tests to look at: the
    /// control context, the slot's and the control endpoint's.
    inputs: Vec<[u32; 2 + 4 + 2]>,
    /// What the keyboard is to report.
    typed: VecDeque<Vec<u8>>,
    /// The requests it got, with their data.
    requests: Vec<([u8; 8], Vec<u8>)>,
    max_packet: u8,
    /// Do not answer requests.
    deaf: bool,
}

struct Hardware {
    memory: &'static Memory,
    state: Mutex<State>,
}

impl Hardware {
    fn event(&self, state: &mut State, trb: [u32; 4]) {
        for (i, word) in trb[..3].iter().enumerate() {
            self.memory.write(state.events.at + i as u64 * 4, *word);
        }
        self.memory
            .write(state.events.at + 12, trb[3] & !1 | state.events.cycle);
        state.events.at += 16;
        state.event_room -= 1;
        if state.event_room == 0 {
            let table = u64::from(state.registers[&(RUNTIME + 0x30)])
                | u64::from(state.registers[&(RUNTIME + 0x34)]) << 32;
            state.events.at = self.memory.read64(table);
            state.event_room = u64::from(self.memory.read(table + 8));
            state.events.cycle ^= 1;
        }
    }

    fn run_commands(&self, state: &mut State) {
        while let Some((trb, at)) = { state.commands }.next(self.memory) {
            state.commands.next(self.memory);
            let input = u64::from(trb[0]) | u64::from(trb[1]) << 32;
            let mut slot = (trb[3] >> 24) as usize;
            let dci = (trb[3] >> 16 & 0x1f) as usize;
            let mut code = 1;
            match trb[3] >> 10 & 0x3f {
                9 => match (1..4).find(|i| state.slots[*i].is_none()) {
                    Some(free) => {
                        slot = free;
                        state.slots[slot] = Some(Default::default());
                    }
                    None => code = 9,
                },
                10 => state.slots[slot] = None,
                11..=13 => {
                    let add = self.memory.read(input + 4);
                    let word = |context: u64, i: u64| self.memory.read(input + context * CONTEXT + i * 4);
                    state.inputs.push([
                        self.memory.read(input),
                        add,
                        word(1, 0),
                        word(1, 1),
                        word(1, 2),
                        word(1, 3),
                        word(2, 0),
                        word(2, 1),
                    ]);
                    for dci in (1..32).filter(|dci| add & 1 << dci != 0) {
                        let dequeue = self.memory.read64(input + (dci + 1) * CONTEXT + 8);
                        state.slots[slot].as_mut().unwrap()[dci as usize] = Cursor::new(dequeue);
                    }
                }
                14 | 15 => {}
                16 => state.slots[slot].as_mut().unwrap()[dci] = Cursor::new(input),
                other => panic!("an unknown command {other}"),
            }
            let done = [
                at as u32,
                (at >> 32) as u32,
                code << 24,
                33 << 10 | (slot as u32) << 24,
            ];
            self.event(state, done);
        }
    }

    fn transfer_event(&self, state: &mut State, slot: usize, dci: u32, at: u64, code: u32, left: u32) {
        let last = 32 << 10 | dci << 16 | (slot as u32) << 24;
        self.event(state, [at as u32, (at >> 32) as u32, code << 24 | left, last]);
    }

    /// Run the control requests of slot `slot`.
    fn run_requests(&self, state: &mut State, slot: usize) {
        if state.deaf {
            return;
        }
        loop {
            let ring = |state: &mut State| state.slots[slot].as_mut().unwrap()[1].next(self.memory);
            let Some((setup, setup_at)) = ring(state) else {
                return;
            };
            assert_eq!(setup[3] >> 10 & 0x3f, 2);
            let mut packet = [0; 8];
            packet[..4].copy_from_slice(&setup[0].to_le_bytes());
            packet[4..].copy_from_slice(&setup[1].to_le_bytes());
            let len = u32::from(u16::from_le_bytes([packet[6], packet[7]]));
            let (mut data, mut answer) = (Vec::new(), None);
            // Only what it knows: its descriptor, and requests without an
            // answer. It refuses others.
            match packet {
                [0x80, 6, 0, 1, ..] => {
                    let mut descriptor = [0x5a; 18];
                    descriptor[7] = state.max_packet;
                    answer = Some(descriptor.to_vec());
                }
                [kind, ..] if kind & 0x80 == 0 => {}
                _ => {
                    self.transfer_event(state, slot, 1, setup_at, 6, len);
                    return;
                }
            }
            if len > 0 {
                let (trb, at) = ring(state).unwrap();
                assert_eq!((trb[3] >> 10 & 0x3f, trb[2]), (3, len));
                assert_eq!(trb[3] >> 16 & 1 != 0, answer.is_some());
                let memory = u64::from(trb[0]) | u64::from(trb[1]) << 32;
                match answer {
                    Some(mut bytes) => {
                        bytes.truncate(len as usize);
                        self.memory.write_bytes(memory, &bytes);
                        let left = len - bytes.len() as u32;
                        if left > 0 {
                            self.transfer_event(state, slot, 1, at, 13, left);
                        }
                    }
                    None => {
                        data = (0..len)
                            .map(|i| {
                                let word = self.memory.read(memory + u64::from(i & !3));
                                (word >> (i % 4 * 8)) as u8
                            })
                            .collect();
                    }
                }
            }
            state.requests.push((packet, data));
            let (trb, at) = ring(state).unwrap();
            assert_eq!(trb[3] >> 10 & 0x3f, 4);
            self.transfer_event(state, slot, 1, at, 1, 0);
        }
    }

    /// Send what was typed, if the driver asked for it, on endpoint 1 in.
    fn run_reports(&self, state: &mut State) {
        for slot in 1..4 {
            while state.slots[slot].is_some_and(|rings| rings[3].at != 0) && !state.typed.is_empty() {
                let Some((trb, at)) = state.slots[slot].as_mut().unwrap()[3].next(self.memory) else {
                    break;
                };
                let report = state.typed.pop_front().unwrap();
                let left = trb[2] - report.len() as u32;
                let to = u64::from(trb[0]) | u64::from(trb[1]) << 32;
                self.memory.write_bytes(to, &report);
                let code = if report.is_empty() {
                    4
                } else if left > 0 {
                    13
                } else {
                    1
                };
                self.transfer_event(state, slot, 3, at, code, left);
            }
        }
    }

    fn type_report(&self, report: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.typed.push_back(report.to_vec());
        self.run_reports(&mut state);
    }

    fn unplug(&self, port: u32) {
        let mut state = self.state.lock().unwrap();
        state.ports[port as usize - 1] = 1 << 9 | 1 << 17;
        self.event(&mut state, [port << 24, 0, 1 << 24, 34 << 10]);
    }
}

impl Registers for Hardware {
    fn read32(&self, offset: usize) -> u32 {
        let state = self.state.lock().unwrap();
        match offset {
            0x00 => 0x0100_0000 | OPERATIONAL as u32,
            0x04 => (PORTS as u32) << 24 | 3,
            // 2 pages for itself.
            0x08 => 2 << 27,
            0x10 => 1 << 2,
            0x14 => DOORBELLS as u32,
            0x18 => RUNTIME as u32,
            0x24 => u32::from(state.registers.get(&OPERATIONAL).copied().unwrap_or(0) & 1 == 0),
            0x420..0x450 => state.ports[(offset - 0x420) / 0x10],
            _ => state.registers.get(&offset).copied().unwrap_or(0),
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        match offset {
            OPERATIONAL if value & 2 != 0 => {
                state.registers.clear();
                state.slots = Default::default();
            }
            OPERATIONAL if value & 1 != 0 => {
                // Its own memory is there.
                let contexts = u64::from(state.registers[&0x50]) | u64::from(state.registers[&0x54]) << 32;
                let table = self.memory.read64(contexts);
                self.memory.read64(self.memory.read64(table + 8));
            }
            0x38 => state.commands = Cursor::new(u64::from(value)),
            0x3c => state.commands.at |= u64::from(value) << 32,
            0x420..0x450 => {
                let number = (offset - 0x420) / 0x10;
                let port = &mut state.ports[number];
                *port &= !(value & 0x7f << 17);
                if value & 1 << 4 != 0 {
                    *port |= 1 << 1 | 1 << 21;
                    self.event(state, [(number as u32 + 1) << 24, 0, 1 << 24, 34 << 10]);
                }
            }
            DOORBELLS => self.run_commands(state),
            0x2004..0x2010 if value == 1 => self.run_requests(state, (offset - DOORBELLS) / 4),
            0x2004..0x2010 => self.run_reports(state),
            _ => {}
        }
        // A reset is over at once.
        let value = if offset == OPERATIONAL { value & !2 } else { value };
        state.registers.insert(offset, value);
        // The high half comes last.
        if offset == RUNTIME + 0x34 {
            let table = u64::from(state.registers[&(RUNTIME + 0x30)]) | u64::from(value) << 32;
            state.events = Cursor {
                at: self.memory.read64(table),
                cycle: 1,
            };
            state.event_room = u64::from(self.memory.read(table + 8));
        }
    }
}

/// Time passes only when someone waits.
#[derive(Default)]
struct Time(AtomicU64);

impl Wait for Time {
    async fn interrupt(&self, timeout_ns: u64) {
        self.0.fetch_add(timeout_ns.min(100 * MS), Ordering::Relaxed);
    }

    fn now(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    async fn sleep(&self, ns: u64) {
        self.0.fetch_add(ns, Ordering::Relaxed);
    }
}

fn run<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("nothing here waits"),
    }
}

/// A controller with a keyboard on port 2 that is as fast as `speed`.
fn hardware(speed: Speed) -> (&'static Hardware, &'static Memory) {
    let memory: &'static Memory = Box::leak(Box::default());
    let mut state = State {
        max_packet: 8,
        ..State::default()
    };
    state.ports[1] = 1 | 1 << 9 | (speed as u32) << 10 | 1 << 17;
    let state = Mutex::new(state);
    let hardware = &*Box::leak(Box::new(Hardware { memory, state }));
    // For Miri, which would call them lost otherwise.
    static KEPT: Mutex<Vec<&Hardware>> = Mutex::new(Vec::new());
    KEPT.lock().unwrap().push(hardware);
    (hardware, memory)
}

const REPORTS: InterruptEndpoint = InterruptEndpoint {
    number: 1,
    max_packet: 8,
    interval: 10,
};

#[test]
fn reads_a_keyboard() {
    let (hardware, memory) = hardware(Speed::Full);
    let wait = Time::default();
    run(async {
        let mut usb = Controller::start(hardware, memory, &wait).await.unwrap();
        assert_eq!(usb.ports(), 3);
        assert_eq!(usb.next_event(&wait, 0).await, Ok(Some(Event::PortChanged(2))));
        assert_eq!(usb.next_event(&wait, 0).await, Ok(None));
        assert_eq!((usb.connected(1), usb.connected(2)), (Ok(false), Ok(true)));
        assert_eq!(usb.reset_port(&wait, 2).await, Ok(Speed::Full));
        // Nothing was plugged in or pulled out.
        let start = wait.now();
        assert_eq!(usb.next_event(&wait, 250 * MS).await, Ok(None));
        assert_eq!(wait.now() - start, 250 * MS);

        let keyboard = usb.attach(&wait, None, 2, Speed::Full).await.unwrap();
        assert_eq!(keyboard, 1);
        {
            // The address, then the control endpoint's real packet size.
            let state = hardware.state.lock().unwrap();
            assert_eq!(state.inputs.len(), 2);
            assert_eq!(
                state.inputs[0],
                [
                    0,
                    0b11,
                    1 << 27 | 1 << 20,
                    2 << 16,
                    0,
                    0,
                    0,
                    64 << 16 | 4 << 3 | 6
                ]
            );
            assert_eq!((state.inputs[1][1], state.inputs[1][7] >> 16), (0b10, 8));
        }

        // More is asked for than there is.
        let get_descriptor = Request {
            kind: 0,
            request: 6,
            value: 0x0100,
            index: 0,
        };
        let descriptor = usb.request_in(&wait, keyboard, get_descriptor, 64).await.unwrap();
        assert_eq!((descriptor.len(), descriptor[7], descriptor[17]), (18, 8, 0x5a));

        hardware.type_report(&[0, 0, 4]);
        usb.configure(&wait, keyboard, 1, &[REPORTS], None).await.unwrap();
        let report = |bytes: &[u8]| {
            Ok(Some(Event::Report {
                device: keyboard,
                endpoint: 1,
                bytes: bytes.to_vec(),
            }))
        };
        assert_eq!(usb.next_event(&wait, 10 * MS).await, report(&[0, 0, 4]));
        // Far more than a ring has room for.
        for i in 0..300_u32 {
            let bytes = [i as u8, (i >> 8) as u8, 1, 2, 3, 4, 5, 6];
            hardware.type_report(&bytes);
            assert_eq!(usb.next_event(&wait, 10 * MS).await, report(&bytes));
        }

        let set_report = Request {
            kind: 0x21,
            request: 9,
            value: 0x0200,
            index: 0,
        };
        usb.request_out(&wait, keyboard, set_report, &[2]).await.unwrap();
        let state = hardware.state.lock().unwrap();
        let set_configuration = ([0, 9, 1, 0, 0, 0, 0, 0], vec![]);
        assert_eq!(
            state.requests[2..],
            [set_configuration, ([0x21, 9, 0, 2, 0, 0, 1, 0], vec![2])]
        );
    });
    assert_eq!(memory.0.lock().unwrap().len(), 0, "all memory is back");
}

#[test]
fn a_refused_request_leaves_the_device_working() {
    let (hardware, memory) = hardware(Speed::Low);
    let wait = Time::default();
    run(async {
        let mut usb = Controller::start(hardware, memory, &wait).await.unwrap();
        let device = usb.attach(&wait, None, 2, Speed::Low).await.unwrap();
        let mut request = Request {
            kind: 0,
            request: 6,
            value: 0x0300,
            index: 0,
        };
        assert_eq!(
            usb.request_in(&wait, device, request, 8).await,
            Err("the device refused".to_string())
        );
        request.value = 0x0100;
        assert_eq!(usb.request_in(&wait, device, request, 8).await.unwrap().len(), 8);
        // Nor does one it does not answer.
        hardware.state.lock().unwrap().deaf = true;
        let error = usb.request_in(&wait, device, request, 8).await.unwrap_err();
        assert_eq!(error, "the device does not answer");
        hardware.state.lock().unwrap().deaf = false;
        assert_eq!(usb.request_in(&wait, device, request, 8).await.unwrap().len(), 8);
        // The kernel gives out addresses, whichever way the driver asks.
        request.request = 5;
        let error = Err("the kernel sends this request itself".to_string());
        assert_eq!(usb.request_in(&wait, device, request, 0).await.map(|_| ()), error);
        assert_eq!(usb.request_out(&wait, device, request, &[]).await, error);
    });
}

#[test]
fn a_device_that_goes_can_come_back() {
    let (hardware, memory) = hardware(Speed::High);
    let wait = Time::default();
    run(async {
        let mut usb = Controller::start(hardware, memory, &wait).await.unwrap();
        usb.next_event(&wait, 0).await.unwrap();
        // More often than there are slots.
        for _ in 0..5 {
            let device = usb.attach(&wait, None, 2, Speed::High).await.unwrap();
            usb.configure(&wait, device, 1, &[REPORTS], None).await.unwrap();
            // An empty report stands for an error here.
            hardware.type_report(&[]);
            let failed = Event::Failed {
                device,
                endpoint: 1,
                error: "the device does not answer".to_string(),
            };
            assert_eq!(usb.next_event(&wait, 0).await, Ok(Some(failed)));
            hardware.unplug(2);
            assert_eq!(usb.next_event(&wait, 0).await, Ok(Some(Event::PortChanged(2))));
            assert_eq!(usb.connected(2), Ok(false));
            usb.detach(&wait, device).await.unwrap();
            assert!(usb.detach(&wait, device).await.is_err());
        }
        assert_eq!(
            usb.reset_port(&wait, 2).await,
            Err("nothing is plugged in".to_string())
        );
    });
    assert_eq!(memory.0.lock().unwrap().len(), 0);
}

#[test]
fn finds_the_way_through_hubs() {
    let (hardware, memory) = hardware(Speed::High);
    let wait = Time::default();
    run(async {
        let mut usb = Controller::start(hardware, memory, &wait).await.unwrap();
        let hub = usb.attach(&wait, None, 2, Speed::High).await.unwrap();
        let ports = Hub {
            ports: 4,
            think_time: 1,
        };
        usb.configure(&wait, hub, 1, &[], Some(ports)).await.unwrap();
        let on = |device, port| Some(Parent { device, port });
        let slow_hub = usb.attach(&wait, on(hub, 3), 0, Speed::Full).await.unwrap();
        let keyboard = usb.attach(&wait, on(slow_hub, 2), 0, Speed::Low).await.unwrap();
        assert_eq!((hub, slow_hub, keyboard), (1, 2, 3));

        let state = hardware.state.lock().unwrap();
        let slot_contexts: Vec<_> = state.inputs.iter().map(|i| (i[1], [i[2], i[3], i[4]])).collect();
        let entries = 1 << 27;
        assert_eq!(
            slot_contexts,
            [
                (0b11, [entries | 3 << 20, 2 << 16, 0]),
                (0b1, [entries | 1 << 26 | 3 << 20, 4 << 24 | 2 << 16, 1 << 16]),
                // Both are behind the high-speed hub, which translates.
                (0b11, [entries | 1 << 20 | 0x3, 2 << 16, 3 << 8 | 1]),
                (0b10, [entries | 1 << 20 | 0x3, 2 << 16, 3 << 8 | 1]),
                (0b11, [entries | 2 << 20 | 0x23, 2 << 16, 3 << 8 | 1]),
            ]
        );
    });
}

#[test]
fn refuses_what_makes_no_sense() {
    let (hardware, memory) = hardware(Speed::High);
    let wait = Time::default();
    run(async {
        let mut usb = Controller::start(hardware, memory, &wait).await.unwrap();
        assert!(usb.connected(0).is_err());
        assert!(usb.reset_port(&wait, 4).await.is_err());
        assert!(usb.attach(&wait, None, 4, Speed::High).await.is_err());
        let nowhere = Some(Parent { device: 9, port: 1 });
        assert!(usb.attach(&wait, nowhere, 0, Speed::High).await.is_err());

        let device = usb.attach(&wait, None, 2, Speed::High).await.unwrap();
        for (number, max_packet) in [(0, 8), (16, 8), (1, 0), (1, 1025)] {
            let endpoint = InterruptEndpoint {
                number,
                max_packet,
                interval: 1,
            };
            assert!(usb.configure(&wait, device, 1, &[endpoint], None).await.is_err());
        }
        let twice = [REPORTS, REPORTS];
        assert!(usb.configure(&wait, device, 1, &twice, None).await.is_err());
        // The addresses are the controller's to give.
        let set_address = Request {
            kind: 0,
            request: 5,
            value: 1,
            index: 0,
        };
        assert!(usb.request_out(&wait, device, set_address, &[]).await.is_err());
        let long = vec![0; PAGE + 1];
        let request = Request {
            kind: 0x21,
            ..set_address
        };
        assert!(usb.request_out(&wait, device, request, &long).await.is_err());
    });
}
