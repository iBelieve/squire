//! The disk as ext4plus sees it: a cache of blocks, and the blocks the
//! current transaction changed, which go to the disk only when it commits
//! (through the [`journal`](crate::journal)).

use crate::journal::{Geometry, Journal, SUPERBLOCK_OFFSET};
use crate::{Disk, Error, SECTOR_SIZE, error};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;

/// The most blocks the cache keeps that no transaction changed.
const CACHED_BLOCKS: usize = 2048;

/// How many blocks a read of a block that is not cached reads, counting
/// it, when the ones after it are not cached either.
const READ_AHEAD: u64 = 16;

/// The most bytes [`Device`] gathers into one write: what the block driver
/// takes in one request.
const MAX_WRITE: usize = 64 * 1024;

/// A [`Disk`], read and written in bytes and blocks.
///
/// Block writes to consecutive blocks are gathered into one write to the
/// disk, up to [`MAX_WRITE`] bytes: a disk request costs far more than the
/// bytes in it. Gathered writes go to the disk before anything else does,
/// so the disk sees the same writes in the same order between flushes.
pub(crate) struct Device {
    disk: Box<dyn Disk>,
    pub block_size: usize,
    /// Blocks written but not yet sent: the first block's number and the
    /// blocks' bytes.
    gathered: Option<(u64, Vec<u8>)>,
}

impl Device {
    pub(crate) fn new(disk: Box<dyn Disk>) -> Self {
        Device {
            disk,
            block_size: 1024,
            gathered: None,
        }
    }

    /// Forget the gathered writes: what is on the disk is unknown anyway.
    fn discard(&mut self) {
        self.gathered = None;
    }

    /// Send the gathered writes to the disk.
    fn send(&mut self) -> Result<(), Error> {
        match self.gathered.take() {
            Some((block, data)) => self.write_bytes(block * self.block_size as u64, &data),
            None => Ok(()),
        }
    }

    /// The disk's size in bytes.
    pub(crate) fn len(&self) -> u64 {
        self.disk.sectors() * SECTOR_SIZE as u64
    }

    /// Read `buf.len()` bytes from byte `offset`, which need not be
    /// aligned to sectors.
    pub(crate) fn read_bytes(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.send()?;
        let sector = offset / SECTOR_SIZE as u64;
        let skip = (offset % SECTOR_SIZE as u64) as usize;
        let len = (skip + buf.len()).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        if skip == 0 && len == buf.len() {
            return self.read_sectors(sector, buf);
        }
        let mut all = vec![0; len];
        self.read_sectors(sector, &mut all)?;
        buf.copy_from_slice(&all[skip..skip + buf.len()]);
        Ok(())
    }

    /// Write `data` at byte `offset`; whole sectors only, except that the
    /// ext4 superblock (1024 bytes at 1024) may be written alone.
    pub(crate) fn write_bytes(&mut self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.send()?;
        if !offset.is_multiple_of(SECTOR_SIZE as u64) || !data.len().is_multiple_of(SECTOR_SIZE) {
            return Err(error("a write that is not whole sectors"));
        }
        if offset + data.len() as u64 > self.len() {
            return Err(error("a write past the end of the disk"));
        }
        self.disk.write(offset / SECTOR_SIZE as u64, data).map_err(Error)
    }

    fn read_sectors(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
        if (sector * SECTOR_SIZE as u64) + buf.len() as u64 > self.len() {
            return Err(error("a read past the end of the disk"));
        }
        self.disk.read(sector, buf).map_err(Error)
    }

    pub(crate) fn read_block(&mut self, block: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.read_bytes(block * self.block_size as u64, buf)
    }

    /// Write block `block`, perhaps later: with the blocks after it, if
    /// they are written next.
    pub(crate) fn write_block(&mut self, block: u64, data: &[u8]) -> Result<(), Error> {
        debug_assert_eq!(data.len(), self.block_size);
        if let Some((first, gathered)) = &mut self.gathered
            && *first + (gathered.len() / self.block_size) as u64 == block
            && gathered.len() + data.len() <= MAX_WRITE
        {
            gathered.extend_from_slice(data);
            return Ok(());
        }
        self.send()?;
        self.gathered = Some((block, data.to_vec()));
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<(), Error> {
        self.send()?;
        self.disk.flush().map_err(Error)
    }
}

/// The block cache and the current transaction.
pub(crate) struct Blocks {
    device: Device,
    journal: Journal,
    block_size: usize,
    blocks: u64,
    /// Blocks as they are on the disk, oldest first out.
    clean: BTreeMap<u64, Vec<u8>>,
    order: VecDeque<u64>,
    /// Blocks the current transaction changed.
    dirty: BTreeMap<u64, Vec<u8>>,
    /// The first error writing or reading the disk in this transaction:
    /// ext4plus may have carried on past it, so the transaction cannot
    /// commit.
    failed: Option<String>,
}

impl Blocks {
    /// Open the file system on `disk`, replaying its journal if a crash
    /// left a transaction in it. Returns how many blocks were replayed too.
    pub(crate) fn open(disk: Box<dyn Disk>) -> Result<(Blocks, usize), Error> {
        let mut device = Device::new(disk);
        let geometry = Geometry::read(&mut device)?;
        device.block_size = geometry.block_size;
        if geometry.blocks * geometry.block_size as u64 > device.len() {
            return Err(error("the file system is bigger than the disk"));
        }
        let mut journal = Journal::open(&mut device, &geometry)?;
        let replayed = journal.replay(&mut device)?;
        Ok((
            Blocks {
                device,
                journal,
                block_size: geometry.block_size,
                blocks: geometry.blocks,
                clean: BTreeMap::new(),
                order: VecDeque::new(),
                dirty: BTreeMap::new(),
                failed: None,
            },
            replayed,
        ))
    }

    /// Whether a commit failed partway, so that nothing more can be
    /// written until [`Blocks::reopen`].
    pub(crate) fn broken(&self) -> bool {
        self.journal.broken()
    }

    /// Stop writing until [`Blocks::reopen`].
    pub(crate) fn set_broken(&mut self) {
        self.journal.set_broken();
    }

    /// Read the file system from the disk again, as [`Blocks::open`] does,
    /// replaying the journal: after a failed commit, the way to a disk
    /// that is all before the transaction or all after it. Returns how
    /// many blocks were replayed. On an error, stays broken.
    pub(crate) fn reopen(&mut self) -> Result<usize, Error> {
        self.device.discard();
        self.dirty.clear();
        self.failed = None;
        self.clean.clear();
        self.order.clear();
        let geometry = Geometry::read(&mut self.device)?;
        if geometry.block_size != self.block_size || geometry.blocks != self.blocks {
            return Err(error("the file system changed under the store"));
        }
        let mut journal = Journal::open(&mut self.device, &geometry)?;
        let replayed = journal.replay(&mut self.device)?;
        journal.skip_sequence();
        self.journal = journal;
        Ok(replayed)
    }

    /// The most blocks one transaction may change.
    pub(crate) fn capacity(&self) -> usize {
        self.journal.capacity()
    }

    /// How many blocks the file system has.
    pub(crate) fn blocks(&self) -> u64 {
        self.blocks
    }

    pub(crate) fn block_size(&self) -> usize {
        self.block_size
    }

    /// How many blocks the current transaction changed so far.
    pub(crate) fn changed(&self) -> usize {
        self.dirty.len()
    }

    /// Commit the current transaction. Afterwards its blocks are clean,
    /// and on the disk.
    pub(crate) fn commit(&mut self) -> Result<(), Error> {
        if let Some(e) = self.failed.take() {
            self.dirty.clear();
            return Err(error(e));
        }
        if self.dirty.is_empty() {
            return Ok(());
        }
        let sb_block = SUPERBLOCK_OFFSET / self.block_size as u64;
        // Whatever happens, the transaction ends here: on an error its
        // changes are gone.
        let result = self.block(sb_block).and_then(|sb| {
            self.journal
                .commit(&mut self.device, &self.dirty, (sb_block, &sb))
        });
        let dirty = core::mem::take(&mut self.dirty);
        match result {
            Ok(()) => {
                for (block, data) in dirty {
                    self.keep(block, data);
                }
                Ok(())
            }
            Err(e) => {
                // What is on the disk is unknown now: read it again.
                self.clean.clear();
                self.order.clear();
                Err(e)
            }
        }
    }

    /// Forget the current transaction's changes.
    pub(crate) fn abort(&mut self) {
        self.dirty.clear();
        self.failed = None;
    }

    /// Block `block` as the current transaction sees it.
    fn block(&mut self, block: u64) -> Result<Vec<u8>, Error> {
        if let Some(data) = self.dirty.get(&block).or_else(|| self.clean.get(&block)) {
            return Ok(data.clone());
        }
        if block >= self.blocks {
            return Err(error("a block past the end of the file system"));
        }
        // Read ahead: the blocks after it are likely next (the rest of a
        // file, or of a table), and one request for them all costs little
        // more than one for the block alone.
        let mut run = 1;
        while run < READ_AHEAD
            && block + run < self.blocks
            && !self.dirty.contains_key(&(block + run))
            && !self.clean.contains_key(&(block + run))
        {
            run += 1;
        }
        let mut data = vec![0; run as usize * self.block_size];
        self.device.read_block(block, &mut data)?;
        let mut blocks = data.chunks_exact(self.block_size).map(<[u8]>::to_vec);
        let first = blocks.next().expect("a block was read");
        for (i, later) in blocks.enumerate() {
            self.keep(block + 1 + i as u64, later);
        }
        self.keep(block, first.clone());
        Ok(first)
    }

    /// Cache `data` as block `block`'s contents on the disk.
    fn keep(&mut self, block: u64, data: Vec<u8>) {
        if self.clean.insert(block, data).is_none() {
            self.order.push_back(block);
        }
        while self.clean.len() > CACHED_BLOCKS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.clean.remove(&oldest);
        }
    }

    fn read(&mut self, offset: u64, dst: &mut [u8]) -> Result<(), Error> {
        let bs = self.block_size as u64;
        let mut done = 0;
        while done < dst.len() {
            let at = offset + done as u64;
            let block = at / bs;
            let skip = (at % bs) as usize;
            let n = (self.block_size - skip).min(dst.len() - done);
            // Long reads of blocks that are not cached go to the disk in
            // one piece.
            if skip == 0
                && dst.len() - done >= 2 * self.block_size
                && !self.dirty.contains_key(&block)
                && !self.clean.contains_key(&block)
            {
                let mut run = 1;
                let most = ((dst.len() - done) / self.block_size).min(256) as u64;
                while run < most
                    && !self.dirty.contains_key(&(block + run))
                    && !self.clean.contains_key(&(block + run))
                {
                    run += 1;
                }
                if block + run > self.blocks {
                    return Err(error("a read past the end of the file system"));
                }
                let len = run as usize * self.block_size;
                self.device.read_block(block, &mut dst[done..done + len])?;
                done += len;
                continue;
            }
            let data = self.block(block)?;
            dst[done..done + n].copy_from_slice(&data[skip..skip + n]);
            done += n;
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, src: &[u8]) -> Result<(), Error> {
        let bs = self.block_size as u64;
        let mut done = 0;
        while done < src.len() {
            let at = offset + done as u64;
            let block = at / bs;
            let skip = (at % bs) as usize;
            let n = (self.block_size - skip).min(src.len() - done);
            let mut data = match n == self.block_size {
                true => vec![0; self.block_size],
                false => self.block(block)?,
            };
            if block >= self.blocks {
                return Err(error("a write past the end of the file system"));
            }
            data[skip..skip + n].copy_from_slice(&src[done..done + n]);
            self.dirty.insert(block, data);
            done += n;
        }
        Ok(())
    }
}

/// [`Blocks`], shared with ext4plus, which reads and writes through it.
#[derive(Clone)]
pub(crate) struct Shared(pub Rc<RefCell<Blocks>>);

/// An error ext4plus passes on from a read or write.
#[derive(Debug)]
struct IoError(String);

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for IoError {}

type BoxedError = Box<dyn core::error::Error + Send + Sync + 'static>;

impl ext4plus::Ext4Read for Shared {
    fn read(&self, start_byte: u64, dst: &mut [u8]) -> Result<(), BoxedError> {
        let mut blocks = self.0.borrow_mut();
        blocks.read(start_byte, dst).map_err(|e| {
            blocks.failed.get_or_insert_with(|| e.0.clone());
            Box::new(IoError(e.0)) as BoxedError
        })
    }
}

impl ext4plus::Ext4Write for Shared {
    fn write(&self, start_byte: u64, src: &[u8]) -> Result<(), BoxedError> {
        let mut blocks = self.0.borrow_mut();
        blocks.write(start_byte, src).map_err(|e| {
            blocks.failed.get_or_insert_with(|| e.0.clone());
            Box::new(IoError(e.0)) as BoxedError
        })
    }
}
