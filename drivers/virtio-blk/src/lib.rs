//! The virtio block driver: moves sectors between a virtio block device
//! and whoever is linked to it (the storage milestone), and nothing else.
//! It knows nothing of what is in the sectors: the store component does.
//!
//! Like the entropy driver, it is an ordinary untrusted component in the
//! `squire:block/driver` world (`wit/block.wit`): it gets the console and a
//! virtio device (`device <- kernel virtio-blk`), and never sees a register
//! or an address. A request is a chain of three buffers on the device's one
//! queue: a header the device reads (what to do, and where), the data (the
//! device writes it for a read, reads it for a write), and a status byte
//! the device writes. The driver sends one request at a time.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/virtio.wit", "../../wit/block.wit"],
    world: "squire:block/driver",
    generate_all,
});

use exports::squire::block::block_device::Guest;
use squire::console::console::print;
use squire::virtio::device;
use squire::virtio::dma::{self, Buffer};
use squire::virtio::virtqueue::{Part, Queue};
use std::cell::RefCell;

/// The virtio device type of a block device.
const BLOCK: u32 = 2;

/// Feature bits (virtio 1.2, 5.2.3).
const F_RO: u64 = 1 << 5;
const F_FLUSH: u64 = 1 << 9;

/// Request types.
const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;

/// Status values.
const S_OK: u8 = 0;
const S_UNSUPP: u8 = 2;

const SECTOR: u32 = 512;

/// The most sectors one call reads or writes, and the size of the data
/// buffer (64 KiB, the most a DMA buffer holds) is what that takes.
const MAX_SECTORS: u32 = 128;

/// The size of its one queue: a request takes three descriptors.
const QUEUE_SIZE: u16 = 8;

struct Disk {
    queue: Queue,
    sectors: u64,
    read_only: bool,
    flush: bool,
    /// Its buffers, between requests (the queue's while the device has
    /// them): allocated on first use.
    buffers: Option<Buffers>,
}

struct Buffers {
    header: Buffer,
    data: Buffer,
    status: Buffer,
}

thread_local! {
    static DISK: RefCell<Option<Disk>> = const { RefCell::new(None) };
}

impl Disk {
    /// Start the device: one queue, and the features the driver uses.
    fn open() -> Result<Disk, String> {
        let device_type = device::device_type();
        if device_type != BLOCK {
            return Err(format!("not a block device: virtio type {device_type}"));
        }
        let offered = device::features();
        let features = offered & (F_RO | F_FLUSH);
        let mut queues = device::start(features, &[QUEUE_SIZE])?;
        // From here on anything that fails traps, so the kernel resets the
        // device and restarts the driver, rather than leave it started
        // with no queue.
        let queue = queues.pop().expect("the kernel set up the queue asked for");
        let sectors = capacity();
        let disk = Disk {
            queue,
            sectors,
            read_only: features & F_RO != 0,
            flush: features & F_FLUSH != 0,
            buffers: None,
        };
        print(&format!(
            "virtio-blk driver ready: {} MiB{}{}",
            sectors / 2048,
            if disk.read_only { ", read-only" } else { "" },
            if disk.flush {
                ""
            } else {
                ", no flush (writes are durable at once)"
            },
        ));
        Ok(disk)
    }

    /// Send one request, of type `kind` at `sector`, and wait for it.
    /// `data` is its data part, if it has one: how many bytes, and whether
    /// the device writes them; `fill` goes in the data buffer first. After
    /// a read, the data buffer has what the device wrote.
    fn request(
        &mut self,
        kind: u32,
        sector: u64,
        data: Option<(u32, bool)>,
        fill: &[u8],
    ) -> Result<(), String> {
        if self.buffers.is_none() {
            self.buffers = Some(Buffers {
                header: dma::allocate(16)?,
                data: dma::allocate(MAX_SECTORS * SECTOR)?,
                status: dma::allocate(1)?,
            });
        }
        let buffers = self
            .buffers
            .take()
            .expect("the buffers are back between requests");
        let mut header = [0u8; 16];
        header[..4].copy_from_slice(&kind.to_le_bytes());
        header[8..].copy_from_slice(&sector.to_le_bytes());
        buffers.header.write(0, &header);
        buffers.status.write(0, &[0xff]);
        if !fill.is_empty() {
            buffers.data.write(0, fill);
        }
        let mut chain = vec![Part {
            buffer: buffers.header,
            len: 16,
            device_writes: false,
        }];
        let mut data_buffer = Some(buffers.data);
        if let Some((len, device_writes)) = data {
            chain.push(Part {
                buffer: data_buffer.take().expect("not yet in the chain"),
                len,
                device_writes,
            });
        }
        chain.push(Part {
            buffer: buffers.status,
            len: 1,
            device_writes: true,
        });
        self.queue.submit(chain);
        let used = self.queue.wait();
        let mut back = used.buffers.into_iter();
        let header = back.next().expect("a chain comes back whole");
        let data = match data_buffer {
            Some(unused) => unused,
            None => back.next().expect("a chain comes back whole"),
        };
        let status = back.next().expect("a chain comes back whole");
        let code = status.read(0, 1)[0];
        self.buffers = Some(Buffers { header, data, status });
        match code {
            S_OK => Ok(()),
            S_UNSUPP => Err("the disk does not support that".into()),
            _ => Err(format!("the disk failed (status {code})")),
        }
    }

    fn check(&self, sector: u64, count: u32) -> Result<(), String> {
        if count == 0 || count > MAX_SECTORS {
            return Err(format!("1 to {MAX_SECTORS} sectors at a time, not {count}"));
        }
        if sector
            .checked_add(u64::from(count))
            .is_none_or(|end| end > self.sectors)
        {
            return Err(format!(
                "sectors {sector} to {} are past the end of the disk",
                sector + u64::from(count)
            ));
        }
        Ok(())
    }

    fn read(&mut self, sector: u64, count: u32) -> Result<Vec<u8>, String> {
        self.check(sector, count)?;
        let len = count * SECTOR;
        self.request(T_IN, sector, Some((len, true)), &[])?;
        let buffers = self.buffers.as_ref().expect("back after the request");
        Ok(buffers.data.read(0, len))
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String> {
        if !data.len().is_multiple_of(SECTOR as usize) {
            return Err("writes are whole sectors".into());
        }
        let count = (data.len() / SECTOR as usize) as u32;
        self.check(sector, count)?;
        if self.read_only {
            return Err("the disk is read-only".into());
        }
        self.request(T_OUT, sector, Some((count * SECTOR, false)), data)
    }

    fn flush(&mut self) -> Result<(), String> {
        match self.flush {
            true => self.request(T_FLUSH, 0, None, &[]),
            // A device without the flush feature writes through.
            false => Ok(()),
        }
    }
}

/// The disk's size in sectors, from its configuration (a 64-bit field
/// read in halves, again if it changed in between).
fn capacity() -> u64 {
    loop {
        let generation = device::config_generation();
        let low = u64::from(device::read_config(0, 4));
        let high = u64::from(device::read_config(4, 4));
        if device::config_generation() == generation {
            return high << 32 | low;
        }
    }
}

/// Run `f` on the disk, started on first use.
fn with_disk<T>(f: impl FnOnce(&mut Disk) -> Result<T, String>) -> Result<T, String> {
    DISK.with(|disk| {
        let mut disk = disk.borrow_mut();
        if disk.is_none() {
            *disk = Some(Disk::open()?);
        }
        f(disk.as_mut().expect("opened above"))
    })
}

struct Driver;

impl Guest for Driver {
    fn sectors() -> Result<u64, String> {
        with_disk(|disk| Ok(disk.sectors))
    }

    fn read_only() -> Result<bool, String> {
        with_disk(|disk| Ok(disk.read_only))
    }

    fn read(sector: u64, count: u32) -> Result<Vec<u8>, String> {
        with_disk(|disk| disk.read(sector, count))
    }

    fn write(sector: u64, data: Vec<u8>) -> Result<(), String> {
        with_disk(|disk| disk.write(sector, &data))
    }

    fn flush() -> Result<(), String> {
        with_disk(Disk::flush)
    }
}

export!(Driver);
