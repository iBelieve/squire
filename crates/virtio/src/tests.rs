//! Tests against a simulated virtio-mmio entropy device, which reads the
//! rings the way a device does: through the addresses in them, and only
//! into memory the allocator handed out and has not taken back.

extern crate std;

use crate::gpu::{self, cmd};
use crate::transport::{self, Mmio};
use crate::{
    AttachError, Backing, Buffer, BufferError, Dma, PAGE_SIZE, Part, Region, Session, StartError,
    SubmitError, device_type,
};
use squire_made_up::Random;
use std::alloc::Layout;
use std::collections::BTreeMap;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::vec;
use std::vec::Vec;

/// What happened, in order: to check that a device is reset before the
/// memory it had goes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Alloc(u64),
    Free(u64),
    Reset,
}

/// DMA memory from the heap. The "physical" address is the address.
struct TestDma {
    live: Mutex<Vec<(u64, NonNull<u8>, usize)>>,
    events: &'static Mutex<Vec<Event>>,
}

// SAFETY: the pointers are only used under the mutex or by their owner.
unsafe impl Sync for TestDma {}

impl TestDma {
    const fn new(events: &'static Mutex<Vec<Event>>) -> Self {
        TestDma {
            live: Mutex::new(Vec::new()),
            events,
        }
    }

    /// A pointer to `len` bytes at device address `phys`, which must lie
    /// in memory that is allocated: what a device may touch.
    fn resolve(&self, phys: u64, len: usize) -> NonNull<u8> {
        let live = self.live.lock().unwrap();
        for &(start, ptr, bytes) in live.iter() {
            if phys >= start && phys + len as u64 <= start + bytes as u64 {
                // SAFETY: inside that allocation.
                return unsafe { ptr.add((phys - start) as usize) };
            }
        }
        panic!("the device touched {len} bytes at {phys:#x}, which is not DMA memory");
    }

    fn live(&self) -> usize {
        self.live.lock().unwrap().len()
    }
}

fn layout(pages: usize) -> Layout {
    Layout::from_size_align(pages * PAGE_SIZE, PAGE_SIZE).unwrap()
}

// SAFETY: zeroed, aligned, exclusively owned heap memory, which "devices"
// here reach at the same address.
unsafe impl Dma for TestDma {
    fn alloc(&self, pages: usize) -> Option<Region> {
        // SAFETY: a non-zero size.
        let ptr = NonNull::new(unsafe { std::alloc::alloc_zeroed(layout(pages)) })?;
        let phys = ptr.addr().get() as u64;
        self.live.lock().unwrap().push((phys, ptr, pages * PAGE_SIZE));
        self.events.lock().unwrap().push(Event::Alloc(phys));
        Some(Region {
            phys,
            virt: ptr,
            pages,
        })
    }

    unsafe fn free(&self, region: Region) {
        let mut live = self.live.lock().unwrap();
        let i = live
            .iter()
            .position(|&(phys, _, _)| phys == region.phys)
            .expect("freed twice");
        live.remove(i);
        self.events.lock().unwrap().push(Event::Free(region.phys));
        // SAFETY: allocated above with this layout.
        unsafe { std::alloc::dealloc(region.virt.as_ptr(), layout(region.pages)) };
    }
}

#[derive(Default, Clone, Copy)]
struct QueueState {
    num: u32,
    desc: u64,
    driver: u64,
    device: u64,
    ready: bool,
    /// The next available ring index to take.
    next_avail: u16,
    used_idx: u16,
}

struct State {
    status: u32,
    device_features_sel: u32,
    driver_features: [u32; 2],
    driver_features_sel: u32,
    queue_sel: u32,
    queues: [QueueState; 2],
    interrupt: u32,
    /// Whether it serves requests when notified (or leaves them pending).
    serve: bool,
    /// What it fills the next byte it writes with.
    next_byte: u8,
    /// The bytes it read from each chain, in order.
    requests: Vec<Vec<u8>>,
    /// The configuration writes it got: offset and value.
    config_writes: Vec<(usize, u32)>,
}

/// A virtio-mmio entropy device: fills each device-writable buffer it is
/// given with bytes counting up. Or a GPU, which answers every request
/// with OK_NODATA, and reads the memory an attach request points at.
struct FakeRng {
    state: Mutex<State>,
    dma: &'static TestDma,
    offered: u64,
    /// Accepts FEATURES_OK.
    accept: bool,
    device_type: u32,
}

impl FakeRng {
    const fn gpu(dma: &'static TestDma, offered: u64) -> Self {
        let mut device = FakeRng::new(dma, offered);
        device.device_type = device_type::GPU;
        device
    }

    const fn new(dma: &'static TestDma, offered: u64) -> Self {
        FakeRng {
            state: Mutex::new(State {
                status: 0,
                device_features_sel: 0,
                driver_features: [0; 2],
                driver_features_sel: 0,
                queue_sel: 0,
                queues: [QueueState {
                    num: 0,
                    desc: 0,
                    driver: 0,
                    device: 0,
                    ready: false,
                    next_avail: 0,
                    used_idx: 0,
                }; 2],
                interrupt: 0,
                serve: true,
                next_byte: 0,
                requests: Vec::new(),
                config_writes: Vec::new(),
            }),
            dma,
            offered,
            accept: true,
            device_type: device_type::ENTROPY,
        }
    }

    /// The bytes it read from its last chain.
    fn last_request(&self) -> Vec<u8> {
        self.state
            .lock()
            .unwrap()
            .requests
            .last()
            .cloned()
            .unwrap_or_default()
    }

    /// Read the memory an attach request points at, as the device would
    /// when the driver transfers pixels: it must all be DMA memory.
    fn read_backing(&self, request: &[u8]) -> Vec<u8> {
        let n = u32::from_le_bytes(request[28..32].try_into().unwrap()) as usize;
        let mut bytes = Vec::new();
        for i in 0..n {
            let at = 32 + 16 * i;
            let addr = u64::from_le_bytes(request[at..at + 8].try_into().unwrap());
            let len = u32::from_le_bytes(request[at + 8..at + 12].try_into().unwrap()) as usize;
            let p = self.dma.resolve(addr, len);
            // SAFETY: resolved above.
            bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(p.as_ptr(), len) });
        }
        bytes
    }

    fn set_serving(&self, serve: bool) {
        self.state.lock().unwrap().serve = serve;
    }

    /// Say that it is done with the chain `id` of queue `index`, and has written
    /// `len` bytes, whether or not that is so.
    fn say_used(&self, index: usize, id: u32, len: u32) {
        let mut s = self.state.lock().unwrap();
        let q = &mut s.queues[index];
        let slot = q.device + 4 + 8 * u64::from(q.used_idx % q.num as u16);
        q.used_idx = q.used_idx.wrapping_add(1);
        let (index_at, used_idx) = (q.device + 2, q.used_idx);
        self.write(slot, id);
        self.write(slot + 4, len);
        self.write(index_at, used_idx);
    }

    fn driver_features(&self) -> u64 {
        let s = self.state.lock().unwrap();
        u64::from(s.driver_features[1]) << 32 | u64::from(s.driver_features[0])
    }

    fn read<T: Copy>(&self, phys: u64) -> T {
        // SAFETY: `resolve` checked it is allocated memory.
        unsafe { self.dma.resolve(phys, size_of::<T>()).cast::<T>().read_volatile() }
    }

    fn write<T: Copy>(&self, phys: u64, value: T) {
        // SAFETY: as in `read`.
        unsafe {
            self.dma
                .resolve(phys, size_of::<T>())
                .cast::<T>()
                .write_volatile(value)
        }
    }

    /// Serve what is in queue `index`'s available ring.
    fn serve(&self, s: &mut State, index: usize) {
        let q = s.queues[index];
        assert!(q.ready, "notified queue {index}, which is not ready");
        let num = q.num as u16;
        let avail_idx: u16 = self.read(q.driver + 2);
        let mut next_avail = q.next_avail;
        let mut used_idx = q.used_idx;
        while next_avail != avail_idx {
            let head: u16 = self.read(q.driver + 4 + 2 * u64::from(next_avail % num));
            let mut written = 0u32;
            let mut request = Vec::new();
            let mut desc = head;
            loop {
                let at = q.desc + 16 * u64::from(desc);
                let addr: u64 = self.read(at);
                let len: u32 = self.read(at + 8);
                let flags: u16 = self.read(at + 12);
                let next: u16 = self.read(at + 14);
                assert_eq!(flags & 4, 0, "indirect descriptors are never used");
                // Checks the whole buffer is DMA memory, too.
                let bytes = self.dma.resolve(addr, len as usize);
                if flags & 2 != 0 && self.device_type == device_type::GPU {
                    if written == 0 {
                        let reply = cmd::OK_NODATA.to_le_bytes();
                        for (i, b) in reply.iter().enumerate().take(len as usize) {
                            // SAFETY: resolved above.
                            unsafe { bytes.add(i).write(*b) };
                        }
                    }
                    written += len;
                } else if flags & 2 != 0 {
                    for i in 0..len as usize {
                        // SAFETY: resolved above.
                        unsafe { bytes.add(i).write(s.next_byte) };
                        s.next_byte = s.next_byte.wrapping_add(1);
                    }
                    written += len;
                } else {
                    // SAFETY: resolved above.
                    request.extend_from_slice(unsafe {
                        std::slice::from_raw_parts(bytes.as_ptr(), len as usize)
                    });
                }
                if flags & 1 == 0 {
                    break;
                }
                desc = next;
            }
            if self.device_type == device_type::GPU
                && request.get(..4) == Some(&cmd::RESOURCE_ATTACH_BACKING.to_le_bytes()[..])
            {
                // The device keeps the pages; it can read them now.
                self.read_backing(&request);
            }
            s.requests.push(request);
            let slot = q.device + 4 + 8 * u64::from(used_idx % num);
            self.write(slot, u32::from(head));
            self.write(slot + 4, written);
            used_idx = used_idx.wrapping_add(1);
            self.write(q.device + 2, used_idx);
            next_avail = next_avail.wrapping_add(1);
        }
        s.queues[index].next_avail = next_avail;
        s.queues[index].used_idx = used_idx;
        s.interrupt |= 1;
    }
}

impl Mmio for FakeRng {
    fn read32(&self, offset: usize) -> u32 {
        let s = self.state.lock().unwrap();
        let q = s.queues.get(s.queue_sel as usize).copied().unwrap_or_default();
        match offset {
            transport::MAGIC_VALUE => transport::MAGIC,
            transport::VERSION => 2,
            transport::DEVICE_ID => self.device_type,
            transport::DEVICE_FEATURES => (self.offered >> (32 * s.device_features_sel)) as u32,
            transport::QUEUE_NUM_MAX => {
                if (s.queue_sel as usize) < s.queues.len() {
                    8
                } else {
                    0
                }
            }
            transport::QUEUE_READY => u32::from(q.ready),
            transport::INTERRUPT_STATUS => s.interrupt,
            transport::STATUS => s.status,
            _ if offset >= transport::CONFIG => 0x1234_5678,
            _ => panic!("read of register {offset:#x}"),
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        let mut s = self.state.lock().unwrap();
        let sel = s.queue_sel as usize;
        match offset {
            transport::DEVICE_FEATURES_SEL => s.device_features_sel = value,
            transport::DRIVER_FEATURES_SEL => s.driver_features_sel = value,
            transport::DRIVER_FEATURES => {
                let i = s.driver_features_sel as usize;
                s.driver_features[i] = value;
            }
            transport::QUEUE_SEL => s.queue_sel = value,
            transport::QUEUE_NUM => s.queues[sel].num = value,
            transport::QUEUE_DESC_LOW => {
                s.queues[sel].desc = s.queues[sel].desc & !0xffff_ffff | u64::from(value)
            }
            transport::QUEUE_DESC_HIGH => {
                s.queues[sel].desc = s.queues[sel].desc & 0xffff_ffff | u64::from(value) << 32
            }
            transport::QUEUE_DRIVER_LOW => {
                s.queues[sel].driver = s.queues[sel].driver & !0xffff_ffff | u64::from(value)
            }
            transport::QUEUE_DRIVER_HIGH => {
                s.queues[sel].driver = s.queues[sel].driver & 0xffff_ffff | u64::from(value) << 32
            }
            transport::QUEUE_DEVICE_LOW => {
                s.queues[sel].device = s.queues[sel].device & !0xffff_ffff | u64::from(value)
            }
            transport::QUEUE_DEVICE_HIGH => {
                s.queues[sel].device = s.queues[sel].device & 0xffff_ffff | u64::from(value) << 32
            }
            transport::QUEUE_READY => s.queues[sel].ready = value == 1,
            transport::QUEUE_NOTIFY => {
                if s.serve {
                    self.serve(&mut s, value as usize);
                }
            }
            transport::INTERRUPT_ACK => s.interrupt &= !value,
            _ if offset >= transport::CONFIG => s.config_writes.push((offset - transport::CONFIG, value)),
            transport::STATUS => {
                if value == 0 {
                    s.queues = Default::default();
                    s.interrupt = 0;
                    s.status = 0;
                    self.dma.events.lock().unwrap().push(Event::Reset);
                } else if value & transport::FEATURES_OK != 0 && !self.accept {
                    s.status = value & !transport::FEATURES_OK;
                } else {
                    s.status = value;
                }
            }
            _ => panic!("write of register {offset:#x}"),
        }
    }

    fn read16(&self, offset: usize) -> u16 {
        self.read32(offset) as u16
    }

    fn read8(&self, offset: usize) -> u8 {
        self.read32(offset) as u8
    }

    fn write16(&self, offset: usize, value: u16) {
        self.write32(offset, u32::from(value))
    }

    fn write8(&self, offset: usize, value: u8) {
        self.write32(offset, u32::from(value))
    }
}

/// A test's own allocator and device, which live for the test binary.
macro_rules! rig {
    ($offered:expr) => {{
        static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());
        static DMA: TestDma = TestDma::new(&EVENTS);
        static DEVICE: FakeRng = FakeRng::new(&DMA, $offered);
        (&DMA, &DEVICE, &EVENTS)
    }};
}

/// The same, with a GPU.
macro_rules! gpu_rig {
    ($offered:expr) => {{
        static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());
        static DMA: TestDma = TestDma::new(&EVENTS);
        static DEVICE: FakeRng = FakeRng::gpu(&DMA, $offered);
        (&DMA, &DEVICE, &EVENTS)
    }};
}

fn writable(dma: &'static TestDma, size: u32) -> Part {
    Part {
        buffer: Buffer::new(dma, size).unwrap(),
        len: size,
        device_writes: true,
    }
}

#[test]
fn a_driver_reads_entropy_through_a_queue() {
    let (dma, device, _) = rig!(transport::VERSION_1);
    assert_eq!(transport::probe(device), Ok(device_type::ENTROPY));
    let mut session = Session::start(device, dma, 0, &[8]).unwrap();
    assert_eq!(device.driver_features(), transport::VERSION_1);
    assert_eq!(session.queues(), 1);
    let status = device.read32(transport::STATUS);
    assert_eq!(
        status,
        transport::ACKNOWLEDGE | transport::DRIVER | transport::FEATURES_OK | transport::DRIVER_OK
    );

    let token = session.submit(0, vec![writable(dma, 16)]).unwrap();
    assert_eq!(session.acknowledge_interrupt(), 1);
    assert_eq!(session.acknowledge_interrupt(), 0);
    let used = session.pop_used(0).unwrap().unwrap();
    assert_eq!(used.token, token);
    assert_eq!(used.written, 16);
    let mut bytes = [0u8; 16];
    used.buffers[0].read(0, &mut bytes).unwrap();
    assert_eq!(bytes, core::array::from_fn(|i| i as u8));
    assert!(session.pop_used(0).unwrap().is_none());
    assert_eq!(session.queue(0).unwrap().room(), 8);
}

#[test]
fn chains_and_wraparound() {
    let (dma, device, _) = rig!(transport::VERSION_1);
    let mut session = Session::start(device, dma, 0, &[4]).unwrap();
    // Many more chains than the ring has slots, so indexes wrap; each
    // chain a device-readable part, then two it writes.
    for round in 0..40u32 {
        let mut header = Buffer::new(dma, 8).unwrap();
        header.write(0, &round.to_le_bytes()).unwrap();
        let chain = vec![
            Part {
                buffer: header,
                len: 4,
                device_writes: false,
            },
            writable(dma, 3),
            Part {
                buffer: Buffer::new(dma, 100).unwrap(),
                len: 2,
                device_writes: true,
            },
        ];
        session.submit(0, chain).unwrap();
        assert_eq!(session.queue(0).unwrap().room(), 1);
        let used = session.pop_used(0).unwrap().unwrap();
        assert_eq!(used.written, 5);
        assert_eq!(used.buffers.len(), 3);
        let mut header = [0u8; 4];
        used.buffers[0].read(0, &mut header).unwrap();
        assert_eq!(u32::from_le_bytes(header), round, "read-only part untouched");
        assert_eq!(session.queue(0).unwrap().room(), 4);
    }
    // The fake device counted 5 bytes per chain.
    let mut session_bytes = [0u8; 2];
    session.submit(0, vec![writable(dma, 2)]).unwrap();
    let used = session.pop_used(0).unwrap().unwrap();
    used.buffers[0].read(0, &mut session_bytes).unwrap();
    assert_eq!(session_bytes, [200, 201]);
}

#[test]
fn bad_chains_are_refused_whole() {
    let (dma, device, _) = rig!(transport::VERSION_1);
    let mut session = Session::start(device, dma, 0, &[2]).unwrap();
    let too_long = Part {
        buffer: Buffer::new(dma, 16).unwrap(),
        len: 17,
        device_writes: true,
    };
    let (error, back) = session.submit(0, vec![too_long]).unwrap_err();
    assert_eq!(
        error,
        SubmitError::BadLength {
            part: 0,
            len: 17,
            size: 16
        }
    );
    assert_eq!(back.len(), 1);
    let empty = Part {
        buffer: Buffer::new(dma, 16).unwrap(),
        len: 0,
        device_writes: true,
    };
    assert!(matches!(
        session.submit(0, vec![empty]),
        Err((SubmitError::BadLength { .. }, _))
    ));
    assert!(matches!(
        session.submit(0, Vec::new()),
        Err((SubmitError::Empty, _))
    ));
    let read_after_write = vec![
        writable(dma, 4),
        Part {
            buffer: Buffer::new(dma, 4).unwrap(),
            len: 4,
            device_writes: false,
        },
    ];
    assert_eq!(
        session.submit(0, read_after_write).unwrap_err().0,
        SubmitError::ReadAfterWrite { part: 1 }
    );
    let three = vec![writable(dma, 1), writable(dma, 1), writable(dma, 1)];
    assert_eq!(
        session.submit(0, three).unwrap_err().0,
        SubmitError::NoRoom { parts: 3, room: 2 }
    );
    // Nothing reached the device.
    assert_eq!(session.queue(0).unwrap().in_flight(), 0);
    assert!(session.pop_used(0).unwrap().is_none());
}

#[test]
fn the_device_is_reset_before_buffers_in_flight_are_freed() {
    let (dma, device, events) = rig!(transport::VERSION_1);
    let mut session = Session::start(device, dma, 0, &[8, 2]).unwrap();
    device.set_serving(false);
    session.submit(0, vec![writable(dma, 64)]).unwrap();
    session.submit(1, vec![writable(dma, 5000)]).unwrap();
    assert_eq!(session.queue(0).unwrap().in_flight(), 1);
    let before = events.lock().unwrap().len();
    // Two rings and two buffers in flight.
    assert_eq!(dma.live(), 4);
    drop(session);
    let after: Vec<Event> = events.lock().unwrap()[before..].to_vec();
    assert_eq!(after[0], Event::Reset, "reset first: {after:?}");
    assert_eq!(after.iter().filter(|e| matches!(e, Event::Free(_))).count(), 4);
    assert_eq!(dma.live(), 0);
    assert_eq!(device.read32(transport::STATUS), 0);
}

#[test]
fn feature_bits_are_checked() {
    let (dma, device, _) = rig!(transport::VERSION_1 | 1 << 3 | 1 << 28);
    // Bit 28 (indirect descriptors) is the kernel's to choose, and it
    // does not.
    assert_eq!(
        Session::start(device, dma, 1 << 28, &[8]).err(),
        Some(StartError::NotDriverFeature(28))
    );
    assert_eq!(
        Session::start(device, dma, 1 << 5, &[8]).err(),
        Some(StartError::NotOffered(5))
    );
    assert_eq!(
        device.read32(transport::STATUS),
        0,
        "left reset after a failed start"
    );
    let _session = Session::start(device, dma, 1 << 3, &[8]).unwrap();
    assert_eq!(device.driver_features(), transport::VERSION_1 | 1 << 3);
}

#[test]
fn a_device_without_virtio_1_is_refused() {
    let (dma, device, _) = rig!(0);
    assert_eq!(
        Session::start(device, dma, 0, &[8]).err(),
        Some(StartError::NotVersion1)
    );
}

#[test]
fn queue_sizes_are_checked() {
    let (dma, device, _) = rig!(transport::VERSION_1);
    let bad = |sizes: &[u16]| Session::start(device, dma, 0, sizes).err();
    assert_eq!(
        bad(&[16]),
        Some(StartError::BadQueueSize {
            queue: 0,
            size: 16,
            max: 8
        })
    );
    assert_eq!(
        bad(&[3]),
        Some(StartError::BadQueueSize {
            queue: 0,
            size: 3,
            max: 8
        })
    );
    assert_eq!(bad(&[8, 8, 8]), Some(StartError::QueueUnavailable(2)));
    assert_eq!(bad(&[1; 9]), Some(StartError::TooManyQueues(9)));
    assert_eq!(dma.live(), 0, "the rings of a failed start are freed");
}

#[test]
fn buffers_are_bounds_checked() {
    let (dma, _, _) = rig!(0);
    assert_eq!(Buffer::new(dma, 0).err(), Some(BufferError::BadSize(0)));
    assert_eq!(
        Buffer::new(dma, crate::MAX_BUFFER + 1).err(),
        Some(BufferError::BadSize(crate::MAX_BUFFER + 1))
    );
    let mut buffer = Buffer::new(dma, 10).unwrap();
    let mut out = [0u8; 4];
    buffer.read(6, &mut out).unwrap();
    assert_eq!(out, [0; 4], "new buffers are zeroed");
    buffer.write(8, &[1, 2]).unwrap();
    assert!(buffer.write(9, &[1, 2]).is_err());
    assert!(buffer.read(u32::MAX, &mut out).is_err());
    buffer.read(6, &mut out).unwrap();
    assert_eq!(out, [0, 0, 1, 2]);
    // One page for 10 bytes.
    assert_eq!(dma.live(), 1);
    drop(buffer);
    assert_eq!(dma.live(), 0);
}

#[test]
fn config_reads_are_checked() {
    let (dma, device, _) = rig!(transport::VERSION_1);
    let _session = Session::start(device, dma, 0, &[]).unwrap();
    let read = |offset, width| transport::read_config(device, offset, width);
    assert_eq!(read(0, 4), Some(0x1234_5678));
    assert_eq!(read(2, 2), Some(0x5678));
    assert_eq!(read(1, 1), Some(0x78));
    assert_eq!(read(1, 2), None, "unaligned");
    assert_eq!(read(0, 8), None, "not a width");
    assert_eq!(read(0xfc, 4), Some(0x1234_5678));
    assert_eq!(read(0x100, 1), None, "past the window");
}

/// A device whose register window ends early: half a configuration space.
struct SmallWindow(&'static FakeRng);

impl Mmio for SmallWindow {
    fn read32(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.window(), "read past the window");
        self.0.read32(offset)
    }
    fn write32(&self, offset: usize, value: u32) {
        self.0.write32(offset, value)
    }
    fn read16(&self, offset: usize) -> u16 {
        assert!(offset + 2 <= self.window(), "read past the window");
        self.0.read16(offset)
    }
    fn read8(&self, offset: usize) -> u8 {
        assert!(offset < self.window(), "read past the window");
        self.0.read8(offset)
    }
    fn write16(&self, offset: usize, value: u16) {
        assert!(offset + 2 <= self.window(), "write past the window");
        self.0.write16(offset, value)
    }
    fn write8(&self, offset: usize, value: u8) {
        assert!(offset < self.window(), "write past the window");
        self.0.write8(offset, value)
    }
    fn window(&self) -> usize {
        0x180
    }
}

#[test]
fn config_reads_stay_in_a_small_window() {
    let (_, device, _) = rig!(transport::VERSION_1);
    let small = SmallWindow(device);
    assert_eq!(transport::read_config(&small, 0x7c, 4), Some(0x1234_5678));
    assert_eq!(transport::read_config(&small, 0x80, 4), None);
    assert_eq!(transport::read_config(&small, 0xfc, 4), None);
}

#[test]
fn only_devices_without_addresses_in_requests_go_to_drivers() {
    assert!(crate::driver_may_have(device_type::ENTROPY));
    assert!(crate::driver_may_have(device_type::BLOCK));
    assert!(
        crate::driver_may_have(device_type::GPU),
        "the kernel attaches its memory"
    );
    assert!(!crate::driver_may_have(device_type::BALLOON));
    assert!(!crate::driver_may_have(0));
}

#[test]
fn config_writes_are_checked() {
    let (_, device, _) = rig!(transport::VERSION_1);
    let small = SmallWindow(device);
    assert_eq!(transport::write_config(&small, 0, 1, 1), Some(()));
    assert_eq!(transport::write_config(&small, 2, 2, 0xabcd), Some(()));
    assert_eq!(transport::write_config(&small, 4, 4, 7), Some(()));
    assert_eq!(transport::write_config(&small, 0, 1, 0x100), None, "does not fit");
    assert_eq!(transport::write_config(&small, 1, 2, 0), None, "not aligned");
    assert_eq!(
        transport::write_config(&small, 0x80, 1, 0),
        None,
        "past the window"
    );
    let writes = device.state.lock().unwrap().config_writes.clone();
    assert_eq!(writes, [(0, 1), (2, 0xabcd), (4, 7)]);
}

/// A GPU request of type `command`, padded to `len` bytes, for the device
/// to read.
fn request(dma: &'static TestDma, command: u32, len: u32) -> Part {
    let mut buffer = Buffer::new(dma, len).unwrap();
    buffer.write(0, &command.to_le_bytes()).unwrap();
    Part {
        buffer,
        len,
        device_writes: false,
    }
}

#[test]
fn a_gpu_driver_makes_only_2d_requests_without_addresses() {
    let (dma, device, _) = gpu_rig!(transport::VERSION_1 | 0b11111);
    assert_eq!(
        Session::start(device, dma, 1 << 0, &[8, 2]).err(),
        Some(StartError::Withheld(0)),
        "3D is not for drivers"
    );
    assert_eq!(
        Session::start(device, dma, 1 << 3, &[8, 2]).err(),
        Some(StartError::Withheld(3)),
        "nor blob resources"
    );
    let mut session = Session::start(device, dma, gpu::FEATURES, &[8, 2]).unwrap();
    let reply = || writable(dma, 64);

    let token = session
        .submit(0, vec![request(dma, cmd::GET_DISPLAY_INFO, 24), reply()])
        .unwrap();
    assert_eq!(session.pop_used(0).unwrap().unwrap().token, token);
    session
        .submit(1, vec![request(dma, cmd::MOVE_CURSOR, 56)])
        .unwrap();

    let refused = |session: &mut Session, queue: usize, chain: Vec<Part>| {
        session.submit(queue, chain).err().map(|e| e.0)
    };
    for command in [
        cmd::RESOURCE_ATTACH_BACKING,
        0x0108,
        0x010c,
        0x010d,
        0x0201,
        0x0207,
    ] {
        assert_eq!(
            refused(&mut session, 0, vec![request(dma, command, 64), reply()]),
            Some(SubmitError::Forbidden { queue: 0, command }),
            "request {command:#x}"
        );
    }
    assert_eq!(
        refused(&mut session, 1, vec![request(dma, cmd::SET_SCANOUT, 64)]),
        Some(SubmitError::Forbidden {
            queue: 1,
            command: cmd::SET_SCANOUT
        }),
        "control requests go on the control queue"
    );
    assert_eq!(
        refused(&mut session, 0, vec![reply()]),
        Some(SubmitError::NoRequest),
        "a chain starts with a request"
    );
    assert_eq!(
        refused(
            &mut session,
            0,
            vec![request(dma, cmd::GET_DISPLAY_INFO, 8), reply()]
        ),
        Some(SubmitError::NoRequest),
        "shorter than a header"
    );
    assert_eq!(session.queue(0).unwrap().in_flight(), 0);
}

#[test]
fn the_kernel_attaches_backings_and_keeps_them_until_the_reset() {
    let (dma, device, events) = gpu_rig!(transport::VERSION_1);
    let mut session = Session::start(device, dma, 0, &[8, 2]).unwrap();

    // 100 000 bytes: a buffer of 64 KiB and one of the rest.
    let mut backing = Backing::new(dma, 100_000).unwrap();
    assert_eq!(backing.footprint(), 16 * PAGE_SIZE + 9 * PAGE_SIZE);
    backing.write(65_530, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
    // A 2x3 rectangle of an image 1000 bytes wide, at byte 2000.
    backing.write_rows(2000, 1000, 2, &[9, 9, 8, 8, 7, 7]).unwrap();
    assert_eq!(
        backing.write(99_999, &[0, 0]),
        Err(BufferError::OutOfBounds {
            offset: 99_999,
            len: 2,
            size: 100_000
        })
    );
    assert!(
        backing.write_rows(98_000, 1000, 2, &[0; 6]).is_err(),
        "the third row is past the end"
    );
    assert!(
        backing.write_rows(0, 2, 3, &[0; 6]).is_err(),
        "rows wider than the stride"
    );
    assert!(!backing.attached());

    session.attach_backing(dma, 7, &mut backing).unwrap();
    assert!(backing.attached());
    assert_eq!(session.attach_reply(), Ok(Some(cmd::OK_NODATA)));
    assert_eq!(session.attach_reply(), Ok(None));

    let request = device.last_request();
    assert_eq!(request[..4], cmd::RESOURCE_ATTACH_BACKING.to_le_bytes());
    assert_eq!(request[24..28], 7u32.to_le_bytes(), "the resource");
    assert_eq!(request[28..32], 2u32.to_le_bytes(), "two entries");
    let pixels = device.read_backing(&request);
    assert_eq!(pixels.len(), 100_000);
    assert_eq!(pixels[65_530..65_538], [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!([pixels[2000], pixels[3001], pixels[4000]], [9, 8, 7]);

    // Let go of while the device still has it: kept until the reset.
    let first_chunk = u64::from_le_bytes(request[32..40].try_into().unwrap());
    session.retire(backing);
    device.read_backing(&request);
    drop(session);
    let events = events.lock().unwrap();
    let reset = events.iter().rposition(|e| *e == Event::Reset).unwrap();
    let freed = events
        .iter()
        .rposition(|e| *e == Event::Free(first_chunk))
        .unwrap();
    assert!(reset < freed, "freed before the device was reset: {events:?}");
}

#[test]
fn the_kernel_attaches_only_on_an_idle_control_queue() {
    let (dma, device, _) = gpu_rig!(transport::VERSION_1);
    let mut session = Session::start(device, dma, 0, &[8, 2]).unwrap();
    let mut backing = Backing::new(dma, 4096).unwrap();

    device.set_serving(false);
    session
        .submit(
            0,
            vec![request(dma, cmd::GET_DISPLAY_INFO, 24), writable(dma, 64)],
        )
        .unwrap();
    assert_eq!(
        session.attach_backing(dma, 1, &mut backing),
        Err(AttachError::Busy)
    );
    device.set_serving(true);
    device.write32(transport::QUEUE_NOTIFY, 0);
    session.pop_used(0).unwrap().unwrap();

    device.set_serving(false);
    session.attach_backing(dma, 1, &mut backing).unwrap();
    assert_eq!(session.attach_reply(), Ok(None), "not done yet");
    assert_eq!(
        session.pop_used(0).unwrap().map(|u| u.token),
        None,
        "the reply is the kernel's"
    );
    let refused = session
        .submit(
            0,
            vec![request(dma, cmd::GET_DISPLAY_INFO, 24), writable(dma, 64)],
        )
        .err()
        .map(|e| e.0);
    assert_eq!(refused, Some(SubmitError::Busy));
    device.set_serving(true);
    device.write32(transport::QUEUE_NOTIFY, 0);
    assert_eq!(session.attach_reply(), Ok(Some(cmd::OK_NODATA)));

    // A backing never attached goes as soon as it is let go of.
    let unattached = Backing::new(dma, 4096).unwrap();
    let live = dma.live();
    session.retire(unattached);
    assert_eq!(dma.live(), live - 1);
}

#[test]
fn only_a_gpu_attaches_backings() {
    let (dma, device, _) = rig!(transport::VERSION_1);
    let mut session = Session::start(device, dma, 0, &[8]).unwrap();
    let mut backing = Backing::new(dma, 4096).unwrap();
    assert_eq!(
        session.attach_backing(dma, 1, &mut backing),
        Err(AttachError::NotGpu)
    );
    assert!(!backing.attached());
}

/// An input device that reports the events in `events`: types and codes.
struct FakeInput {
    events: &'static [(u8, u32)],
    window: usize,
    status: Mutex<u32>,
    /// `select` and `subsel`.
    selected: Mutex<[u8; 2]>,
}

impl FakeInput {
    fn new(events: &'static [(u8, u32)]) -> Self {
        FakeInput {
            events,
            window: 0x200,
            status: Mutex::new(transport::DRIVER_OK),
            selected: Mutex::default(),
        }
    }

    /// The bitmap it shows, as short as it can be.
    fn bitmap(&self) -> Vec<u8> {
        let [select, subsel] = *self.selected.lock().unwrap();
        let mut bitmap = Vec::new();
        for &(event, code) in self.events {
            if select == 0x11 && event == subsel {
                let byte = code as usize / 8;
                bitmap.resize(bitmap.len().max(byte + 1), 0);
                bitmap[byte] |= 1 << (code % 8);
            }
        }
        bitmap
    }
}

impl Mmio for FakeInput {
    fn read32(&self, offset: usize) -> u32 {
        assert_eq!(offset, transport::STATUS);
        *self.status.lock().unwrap()
    }
    fn write32(&self, offset: usize, value: u32) {
        assert_eq!(offset, transport::STATUS);
        *self.status.lock().unwrap() = value;
    }
    fn write8(&self, offset: usize, value: u8) {
        assert_ne!(*self.status.lock().unwrap() & transport::DRIVER, 0);
        self.selected.lock().unwrap()[offset - transport::CONFIG] = value;
    }
    fn read16(&self, offset: usize) -> u16 {
        panic!("read of two bytes at {offset:#x}")
    }
    fn write16(&self, offset: usize, _: u16) {
        panic!("write of two bytes at {offset:#x}")
    }
    fn read8(&self, offset: usize) -> u8 {
        assert!(offset < self.window, "read past the window");
        let bitmap = self.bitmap();
        match offset - transport::CONFIG {
            2 => bitmap.len() as u8,
            // What is past the size means nothing.
            at => bitmap.get(at - 8).copied().unwrap_or(0xff),
        }
    }
    fn window(&self) -> usize {
        self.window
    }
}

#[test]
fn input_devices_are_told_apart_by_their_events() {
    use crate::input::{BTN_LEFT, BTN_TOUCH, EV_ABS, EV_KEY, EV_REL, KEY_A, X, Y};
    const BTN_GAMEPAD: u32 = 0x130;
    const KEY_POWER: u32 = 116;
    let subtype = |events| {
        let device = FakeInput::new(events);
        let subtype = crate::subtype_name(device_type::INPUT, &device);
        assert_eq!(*device.status.lock().unwrap(), 0, "it is left reset");
        subtype
    };
    assert_eq!(subtype(&[(EV_KEY, KEY_A), (EV_KEY, KEY_POWER)]), Some("keyboard"));
    let tablet = &[(EV_KEY, BTN_LEFT), (EV_ABS, X), (EV_ABS, Y)];
    assert_eq!(subtype(tablet), Some("tablet"));
    let mouse = &[(EV_KEY, BTN_LEFT), (EV_REL, X), (EV_REL, Y)];
    assert_eq!(subtype(mouse), Some("mouse"));
    let touchscreen = &[(EV_KEY, BTN_TOUCH), (EV_ABS, X), (EV_ABS, Y)];
    assert_eq!(subtype(touchscreen), Some("tablet"));
    // A keyboard with a pointer on it is for the keyboard's driver.
    let both = &[(EV_KEY, KEY_A), (EV_KEY, BTN_LEFT), (EV_REL, X), (EV_REL, Y)];
    assert_eq!(subtype(both), Some("keyboard"));
    // A gamepad's stick has the axes of a tablet.
    let gamepad = &[(EV_KEY, BTN_GAMEPAD), (EV_ABS, X), (EV_ABS, Y)];
    assert_eq!(subtype(gamepad), None);
    // A power button, a volume knob, and a device with no events at all.
    assert_eq!(subtype(&[(EV_KEY, KEY_POWER)]), None);
    assert_eq!(subtype(&[(EV_ABS, X)]), None);
    assert_eq!(subtype(&[]), None);
}

#[test]
fn an_input_device_with_no_room_for_its_events_has_no_subtype() {
    use crate::input::{EV_KEY, KEY_A};
    for window in [transport::MIN_WINDOW, transport::CONFIG + 8] {
        let mut device = FakeInput::new(&[(EV_KEY, KEY_A)]);
        device.window = window;
        assert_eq!(crate::subtype_name(device_type::INPUT, &device), None);
    }
}

#[test]
fn only_input_devices_have_subtypes() {
    let (_, device, events) = rig!(transport::VERSION_1);
    assert_eq!(crate::subtype_name(device_type::ENTROPY, device), None);
    assert!(events.lock().unwrap().is_empty(), "the device was not touched");
}

/// What the test knows of a buffer: its bytes.
type Kept = (Buffer, Vec<u8>);

/// A chain in flight: for each part, its bytes, and how many of those the device
/// may write.
type Sent = Vec<(Vec<u8>, usize)>;

/// The made-up driver of a device, and what it should find.
struct Driver {
    dma: &'static TestDma,
    session: Session,
    sizes: Vec<u16>,
    kept: Vec<Kept>,
    /// By queue and token.
    sent: BTreeMap<(usize, u16), Sent>,
}

impl Driver {
    fn new(dma: &'static TestDma, device: &'static FakeRng, random: &mut Random) -> Driver {
        let sizes: Vec<u16> = (0..=random.below(2)).map(|_| 1 << random.below(4)).collect();
        Driver {
            dma,
            session: Session::start(device, dma, 0, &sizes).unwrap(),
            sizes,
            kept: Vec::new(),
            sent: BTreeMap::new(),
        }
    }

    /// An offset or a length: one that fits into `size`, or any.
    fn number(random: &mut Random, size: u32) -> u32 {
        match random.below(6) {
            0 => random.number() as u32,
            1 => size,
            2 => size.wrapping_add(1),
            3 => 0,
            _ => random.below(size as usize) as u32,
        }
    }

    fn allocate(&mut self, random: &mut Random) {
        let size = match random.below(8) {
            0 => random.number() as u32,
            1 => 0,
            _ => 1 + random.below(3 * PAGE_SIZE / 2) as u32,
        };
        match Buffer::new(self.dma, size) {
            Ok(buffer) => self.kept.push((buffer, vec![0; size as usize])),
            Err(e) => {
                assert_eq!(e, BufferError::BadSize(size));
                assert!(size == 0 || size > crate::MAX_BUFFER);
            }
        }
    }

    fn write(&mut self, random: &mut Random) {
        let at = random.below(self.kept.len());
        let Some((buffer, bytes)) = self.kept.get_mut(at) else {
            return;
        };
        let offset = Self::number(random, buffer.size());
        let len = Self::number(random, buffer.size()).min(2 * PAGE_SIZE as u32) as usize;
        let part = vec![random.number() as u8; len];
        let place = bytes
            .get_mut(offset as usize..)
            .and_then(|rest| rest.get_mut(..len));
        let written = buffer.write(offset, &part);
        assert_eq!(written.is_ok(), place.is_some(), "{len} bytes at {offset}");
        if let Some(place) = place {
            place.copy_from_slice(&part);
        }
    }

    fn submit(&mut self, random: &mut Random) {
        let queue = random.below(self.sizes.len());
        let count = random.below(6).min(self.kept.len());
        // Parts for the device to read come first, but for a few.
        let readable = random.below(count + 1);
        let mut chain = Vec::new();
        let mut sent = Vec::new();
        for i in 0..count {
            let (buffer, bytes) = self.kept.swap_remove(random.below(self.kept.len()));
            let len = match random.below(8) {
                0 => Self::number(random, buffer.size()),
                _ => 1 + random.below(buffer.size() as usize) as u32,
            };
            let device_writes = (i >= readable) != (random.below(20) == 0);
            sent.push((bytes, if device_writes { len as usize } else { 0 }));
            chain.push(Part {
                buffer,
                len,
                device_writes,
            });
        }
        let room = self.session.queue(queue).unwrap().room();
        let writes: Vec<bool> = chain.iter().map(|part| part.device_writes).collect();
        let is_good = !chain.is_empty()
            && chain.len() <= room
            && chain
                .iter()
                .all(|part| part.len > 0 && part.len <= part.buffer.size())
            && writes.is_sorted();
        match self.session.submit(queue, chain) {
            Ok(token) => {
                assert!(is_good);
                let before = self.sent.insert((queue, token), sent);
                assert!(before.is_none(), "a token of a chain in flight");
            }
            Err((_, back)) => {
                assert!(!is_good);
                assert_eq!(back.len(), sent.len());
                let back = back.into_iter().map(|part| part.buffer);
                self.kept
                    .extend(back.zip(sent.into_iter().map(|(bytes, _)| bytes)));
            }
        }
    }

    fn poll(&mut self, random: &mut Random) {
        let queue = random.below(self.sizes.len());
        let Some(used) = self.session.pop_used(queue).unwrap() else {
            return;
        };
        let sent = self.sent.remove(&(queue, used.token)).expect("in flight");
        let writable: usize = sent.iter().map(|&(_, writable)| writable).sum();
        assert_eq!(used.written as usize, writable);
        assert_eq!(used.buffers.len(), sent.len());
        for (buffer, (mut bytes, writable)) in used.buffers.into_iter().zip(sent) {
            assert_eq!(buffer.size() as usize, bytes.len());
            buffer.read(0, &mut bytes[..writable]).unwrap();
            self.kept.push((buffer, bytes));
        }
    }

    /// The driver has what it should, and the queues have the rest.
    fn check(&mut self) {
        for (buffer, bytes) in &self.kept {
            let mut found = vec![0; bytes.len()];
            buffer.read(0, &mut found).unwrap();
            assert!(found == *bytes, "a buffer changed that the driver has");
        }
        for (index, &size) in self.sizes.iter().enumerate() {
            let of_queue = self.sent.iter().filter(|((queue, _), _)| *queue == index);
            let (chains, parts) = of_queue.fold((0, 0), |(n, parts), (_, sent)| (n + 1, parts + sent.len()));
            let queue = self.session.queue(index).unwrap();
            assert_eq!(
                (queue.in_flight(), queue.room()),
                (chains, usize::from(size) - parts)
            );
        }
        let in_flight: usize = self.sent.values().map(Vec::len).sum();
        assert_eq!(self.dma.live(), self.sizes.len() + self.kept.len() + in_flight);
    }
}

/// Whatever a driver asks for, and in any order: the device only ever touches what
/// the driver gave it, the driver gets back what it gave, and nothing is left once
/// it is gone. (The fake device checks each address.)
#[test]
fn queues_stand_whatever_a_driver_does() {
    let (dma, device, events) = rig!(transport::VERSION_1);
    squire_made_up::cases(if cfg!(miri) { 2 } else { 500 }, |mut random| {
        device.set_serving(true);
        let mut driver = Driver::new(dma, device, &mut random);
        for _ in 0..random.below(200) {
            match random.below(12) {
                0..3 => driver.allocate(&mut random),
                3..5 => driver.write(&mut random),
                5..8 => driver.submit(&mut random),
                8..10 => driver.poll(&mut random),
                10 => device.set_serving(random.below(3) > 0),
                _ => {
                    let at = random.below(driver.kept.len());
                    if at < driver.kept.len() {
                        driver.kept.swap_remove(at);
                    }
                }
            }
            driver.check();
        }
        // The device says that it is done with a chain, but which one?
        let queue = random.below(driver.sizes.len());
        let (id, len) = (Driver::number(&mut random, 8), random.number() as u32);
        device.say_used(queue, id, len);
        match driver.session.pop_used(queue) {
            Ok(used) => {
                let used = used.expect("it said so");
                let sent = &driver.sent[&(queue, used.token)];
                assert!(used.written as usize <= sent.iter().map(|(_, writable)| writable).sum());
            }
            Err(e) => assert_eq!(e.id, id),
        }
        let kept = driver.kept.len();
        let before = events.lock().unwrap().len();
        drop(driver.session);
        assert_eq!(events.lock().unwrap()[before], Event::Reset);
        assert_eq!(dma.live(), kept);
        drop(driver.kept);
        assert_eq!(dma.live(), 0);
        events.lock().unwrap().clear();
    });
}
