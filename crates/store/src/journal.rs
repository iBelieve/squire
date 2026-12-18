//! The ext4 journal (JBD2), as Squire writes it: every change to the disk
//! goes through it, file contents included (what Linux calls
//! `data=journal`).
//!
//! A transaction is a set of whole blocks. Committing one takes four steps,
//! each ended by a flush, so that a crash anywhere leaves a disk that
//! `e2fsck` and Linux recover to either all of the transaction or none of
//! it:
//!
//! 1. The blocks go into the journal, after a descriptor block that says
//!    where each belongs, and the superblock gets the `needs_recovery`
//!    flag. Until step 2 lands, the journal is empty as far as anyone
//!    reading it knows, and nothing in place has changed.
//! 2. A commit block ends the transaction, and the journal's superblock
//!    points at it: from here on, a crash replays it.
//! 3. The blocks are written in place.
//! 4. The journal is marked empty again, and the `needs_recovery` flag
//!    cleared.
//!
//! The journal holds one transaction at a time, from its first block, so
//! it never wraps. On open, [`Journal::replay`] finishes a transaction a
//! crash interrupted, the way `e2fsck` would.
//!
//! The journal is big-endian, unlike the rest of ext4. Only what Squire
//! writes is supported: no journal features (no checksums, no 64-bit
//! block numbers, no revoke blocks). A journal Linux left needing recovery
//! with features is refused: `e2fsck` can recover it first.

use crate::blocks::Device;
use crate::{Error, error};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

/// Every journal block starts with this.
const MAGIC: u32 = 0xc03b_3998;

/// Block types.
const DESCRIPTOR: u32 = 1;
const COMMIT: u32 = 2;
const SUPERBLOCK_V1: u32 = 3;
const SUPERBLOCK_V2: u32 = 4;

/// Tag flags.
const FLAG_ESCAPE: u16 = 1;
const FLAG_SAME_UUID: u16 = 2;
const FLAG_LAST_TAG: u16 = 8;

/// A tag's size with no journal features: block number, checksum, flags.
const TAG_SIZE: usize = 8;

/// A block header's size: magic, type, sequence.
const HEADER_SIZE: usize = 12;

/// The ext4 superblock's offset on the disk, and fields of it.
pub(crate) const SUPERBLOCK_OFFSET: u64 = 1024;
const S_INODES_PER_GROUP: usize = 0x28;
const S_FIRST_DATA_BLOCK: usize = 0x14;
const S_LOG_BLOCK_SIZE: usize = 0x18;
const S_FEATURE_COMPAT: usize = 0x5c;
const S_FEATURE_INCOMPAT: usize = 0x60;
const S_FEATURE_RO_COMPAT: usize = 0x64;
const S_INODE_SIZE: usize = 0x58;
const S_JOURNAL_INUM: usize = 0xe0;
const S_DESC_SIZE: usize = 0xfe;
const S_BLOCKS_COUNT_LO: usize = 0x04;
const S_BLOCKS_COUNT_HI: usize = 0x150;
const S_MAGIC: usize = 0x38;

const COMPAT_HAS_JOURNAL: u32 = 0x4;
const INCOMPAT_FILETYPE: u32 = 0x2;
pub(crate) const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_FLEX_BG: u32 = 0x200;
/// What Squire can write: anything else might be data it would damage.
const INCOMPAT_KNOWN: u32 =
    INCOMPAT_FILETYPE | INCOMPAT_RECOVER | INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG;
/// Sparse superblocks, large files, huge files, many subdirectories,
/// extra inode fields. Notably not metadata checksums (yet): the journal
/// flips a superblock flag without updating its checksum.
const RO_COMPAT_KNOWN: u32 = 0x1 | 0x2 | 0x8 | 0x20 | 0x40;

/// What the store needs to know about the file system before it trusts
/// ext4plus with it: its block size, and where its journal is.
pub(crate) struct Geometry {
    pub block_size: usize,
    pub blocks: u64,
    /// Where each block of the journal is on the disk, in journal order.
    pub journal: Vec<u64>,
}

impl Geometry {
    /// Read the superblock and the journal inode's extents, and check the
    /// file system has only features Squire can write.
    pub(crate) fn read(device: &mut Device) -> Result<Geometry, Error> {
        let mut sb = vec![0; 1024];
        device.read_bytes(SUPERBLOCK_OFFSET, &mut sb)?;
        if le16(&sb, S_MAGIC) != 0xef53 {
            return Err(error("the disk has no ext4 file system"));
        }
        let log = le32(&sb, S_LOG_BLOCK_SIZE);
        if log > 6 {
            return Err(error("the file system's block size is too big"));
        }
        let block_size = 1024usize << log;
        let compat = le32(&sb, S_FEATURE_COMPAT);
        let incompat = le32(&sb, S_FEATURE_INCOMPAT);
        let ro_compat = le32(&sb, S_FEATURE_RO_COMPAT);
        if compat & COMPAT_HAS_JOURNAL == 0 {
            return Err(error("the file system has no journal"));
        }
        if incompat & !INCOMPAT_KNOWN != 0 || ro_compat & !RO_COMPAT_KNOWN != 0 {
            return Err(error(format!(
                "the file system has features Squire cannot write yet (incompat {:#x}, ro_compat {:#x})",
                incompat & !INCOMPAT_KNOWN,
                ro_compat & !RO_COMPAT_KNOWN
            )));
        }
        let is_64bit = incompat & INCOMPAT_64BIT != 0;
        let mut blocks = u64::from(le32(&sb, S_BLOCKS_COUNT_LO));
        if is_64bit {
            blocks |= u64::from(le32(&sb, S_BLOCKS_COUNT_HI)) << 32;
        }
        let journal_inum = le32(&sb, S_JOURNAL_INUM);
        if journal_inum == 0 {
            return Err(error("the file system's journal is on another device"));
        }
        let inodes_per_group = le32(&sb, S_INODES_PER_GROUP);
        let inode_size = usize::from(le16(&sb, S_INODE_SIZE));
        let desc_size = match is_64bit {
            true => usize::from(le16(&sb, S_DESC_SIZE)).max(32),
            false => 32,
        };
        if inodes_per_group == 0 || inode_size < 128 {
            return Err(error("the file system's superblock is corrupt"));
        }

        // The journal inode's group descriptor, for its inode table.
        let group = u64::from((journal_inum - 1) / inodes_per_group);
        let index = u64::from((journal_inum - 1) % inodes_per_group);
        let first_data_block = u64::from(le32(&sb, S_FIRST_DATA_BLOCK));
        let descriptors = (first_data_block + 1) * block_size as u64;
        let mut desc = vec![0; desc_size];
        device.read_bytes(descriptors + group * desc_size as u64, &mut desc)?;
        let mut table = u64::from(le32(&desc, 0x8));
        if is_64bit && desc_size >= 64 {
            table |= u64::from(le32(&desc, 0x28)) << 32;
        }
        let mut inode = vec![0; inode_size];
        device.read_bytes(table * block_size as u64 + index * inode_size as u64, &mut inode)?;
        let journal = extents(&inode[0x28..0x28 + 60], blocks)?;
        if journal.len() < 64 {
            return Err(error("the file system's journal is too small"));
        }
        Ok(Geometry {
            block_size,
            blocks,
            journal,
        })
    }
}

/// The blocks of a file whose inode's block map is `i_block`, which must
/// be an extent tree with no index levels (as `mke2fs` makes journals of
/// up to 512 MiB), in file order. Every block must be below `blocks`.
fn extents(i_block: &[u8], blocks: u64) -> Result<Vec<u64>, Error> {
    if le16(i_block, 0) != 0xf30a {
        return Err(error("the journal inode has no extents"));
    }
    let entries = usize::from(le16(i_block, 2));
    let depth = le16(i_block, 6);
    if depth != 0 || entries > 4 {
        return Err(error("the journal is too fragmented for Squire"));
    }
    let mut map = Vec::new();
    for i in 0..entries {
        let e = &i_block[12 + i * 12..24 + i * 12];
        let logical = u64::from(le32(e, 0));
        let len = u64::from(le16(e, 4));
        let start = u64::from(le16(e, 6)) << 32 | u64::from(le32(e, 8));
        if logical != map.len() as u64 || len > 32768 || start + len > blocks {
            return Err(error("the journal's extents are corrupt"));
        }
        map.extend(start..start + len);
    }
    Ok(map)
}

/// The journal, and where it is.
pub(crate) struct Journal {
    /// Where each journal block is on the disk.
    map: Vec<u64>,
    block_size: usize,
    /// The first block of the log (after the superblock).
    first: u32,
    /// The sequence number of the next transaction.
    sequence: u32,
    /// The journal superblock as read, to write back with changes.
    superblock: Vec<u8>,
    /// Set while a commit is under way, and left set if it fails: the disk
    /// may then be neither before nor after the transaction (or have the
    /// `needs_recovery` flag on an empty journal) until a replay, so
    /// nothing more is written until the journal is opened again.
    broken: bool,
}

impl Journal {
    /// Read the journal's superblock.
    pub(crate) fn open(device: &mut Device, geometry: &Geometry) -> Result<Journal, Error> {
        let block_size = geometry.block_size;
        let mut superblock = vec![0; block_size];
        device.read_block(geometry.journal[0], &mut superblock)?;
        let kind = be32(&superblock, 4);
        if be32(&superblock, 0) != MAGIC || !matches!(kind, SUPERBLOCK_V1 | SUPERBLOCK_V2) {
            return Err(error("the journal has no superblock"));
        }
        if be32(&superblock, 0xc) as usize != block_size {
            return Err(error("the journal's block size is not the file system's"));
        }
        let maxlen = be32(&superblock, 0x10) as usize;
        let first = be32(&superblock, 0x14);
        if maxlen > geometry.journal.len() || first == 0 || first as usize >= maxlen {
            return Err(error("the journal's superblock is corrupt"));
        }
        let mut map = geometry.journal.clone();
        map.truncate(maxlen);
        Ok(Journal {
            map,
            block_size,
            first,
            sequence: be32(&superblock, 0x18),
            superblock,
            broken: false,
        })
    }

    pub(crate) fn broken(&self) -> bool {
        self.broken
    }

    pub(crate) fn set_broken(&mut self) {
        self.broken = true;
    }

    /// Never use the next sequence number: a failed commit may have
    /// written blocks with it.
    pub(crate) fn skip_sequence(&mut self) {
        self.sequence = self.sequence.wrapping_add(1);
    }

    /// Whether the journal has a transaction to replay.
    fn start(&self) -> u32 {
        be32(&self.superblock, 0x1c)
    }

    /// Features the journal uses, if it is version 2.
    fn features(&self) -> (u32, u32, u32) {
        if be32(&self.superblock, 4) != SUPERBLOCK_V2 {
            return (0, 0, 0);
        }
        (
            be32(&self.superblock, 0x24),
            be32(&self.superblock, 0x28),
            be32(&self.superblock, 0x2c),
        )
    }

    /// The most blocks one transaction can change.
    pub(crate) fn capacity(&self) -> usize {
        let log = self.map.len() - self.first as usize;
        // One commit block, and a descriptor block for every so many
        // blocks.
        let per_descriptor = self.tags_per_descriptor();
        let mut n = log - 1;
        n -= n.div_ceil(per_descriptor + 1);
        n
    }

    fn tags_per_descriptor(&self) -> usize {
        // The first tag has the journal's UUID after it.
        (self.block_size - HEADER_SIZE - 16) / TAG_SIZE
    }

    /// Finish a transaction a crash interrupted, if there is one: write its
    /// blocks in place, then mark the journal empty and clear the
    /// superblock's `needs_recovery` flag. Also clears features a journal
    /// that Linux wrote may have, once it is empty, since Squire writes
    /// none. Returns how many blocks it wrote in place.
    pub(crate) fn replay(&mut self, device: &mut Device) -> Result<usize, Error> {
        let mut replayed = 0;
        if self.start() != 0 {
            let (_, incompat, _) = self.features();
            if incompat != 0 {
                return Err(error(
                    "the journal needs recovery with features Squire does not read (let e2fsck recover it)",
                ));
            }
            let blocks = self.scan(device)?;
            replayed = blocks.len();
            for (block, data) in &blocks {
                device.write_block(*block, data)?;
            }
            device.flush()?;
        }
        let features = self.features();
        let mut sb = vec![0; 1024];
        device.read_bytes(SUPERBLOCK_OFFSET, &mut sb)?;
        let recover = le32(&sb, S_FEATURE_INCOMPAT) & INCOMPAT_RECOVER != 0;
        if self.start() != 0 || features != (0, 0, 0) {
            if features != (0, 0, 0) {
                put_be32(&mut self.superblock, 0x24, 0);
                put_be32(&mut self.superblock, 0x28, 0);
                put_be32(&mut self.superblock, 0x2c, 0);
            }
            self.write_superblock(device, 0)?;
            device.flush()?;
        }
        if recover {
            set_recover(&mut sb, false);
            device.write_bytes(SUPERBLOCK_OFFSET, &sb)?;
            device.flush()?;
        }
        Ok(replayed)
    }

    /// The blocks of the committed transactions in the journal, from its
    /// start, the last copy of each block winning. Advances the sequence
    /// past them.
    fn scan(&mut self, device: &mut Device) -> Result<BTreeMap<u64, Vec<u8>>, Error> {
        let mut committed = BTreeMap::new();
        let mut pending: Vec<(u64, Vec<u8>)> = Vec::new();
        let log = self.map.len() - self.first as usize;
        // The log is circular: Squire's transactions never wrap, but
        // another writer's may.
        let first = self.first as usize;
        let wrap = |at: usize| if at >= self.map.len() { first } else { at };
        let mut at = self.start() as usize;
        if at < first || at >= self.map.len() {
            return Err(error("the journal's superblock is corrupt"));
        }
        let mut read = 0;
        let mut buf = vec![0; self.block_size];
        loop {
            // A log longer than the journal is a corrupt one.
            if read >= log {
                break;
            }
            device.read_block(self.map[at], &mut buf)?;
            read += 1;
            if be32(&buf, 0) != MAGIC || be32(&buf, 8) != self.sequence {
                break;
            }
            match be32(&buf, 4) {
                DESCRIPTOR => {
                    let tags = parse_tags(&buf)?;
                    for (block, flags) in tags {
                        at = wrap(at + 1);
                        read += 1;
                        if read > log {
                            return Ok(committed);
                        }
                        let mut data = vec![0; self.block_size];
                        device.read_block(self.map[at], &mut data)?;
                        if flags & FLAG_ESCAPE != 0 {
                            data[..4].copy_from_slice(&MAGIC.to_be_bytes());
                        }
                        pending.push((block, data));
                    }
                    at = wrap(at + 1);
                }
                COMMIT => {
                    committed.extend(pending.drain(..));
                    self.sequence = self.sequence.wrapping_add(1);
                    at = wrap(at + 1);
                }
                _ => break,
            }
        }
        Ok(committed)
    }

    /// Commit `blocks` (block number and contents, in order) as one
    /// transaction, as the module docs say. `superblock` is the block
    /// holding the ext4 superblock as it will be once the transaction is
    /// in place: it may be among `blocks`; if not, it is what is on the
    /// disk now.
    pub(crate) fn commit(
        &mut self,
        device: &mut Device,
        blocks: &BTreeMap<u64, Vec<u8>>,
        superblock: (u64, &[u8]),
    ) -> Result<(), Error> {
        if self.broken {
            return Err(error(
                "an earlier write to the disk failed partway; the journal must be opened again",
            ));
        }
        if blocks.is_empty() {
            return Ok(());
        }
        if blocks.len() > self.capacity() {
            return Err(error(format!(
                "a change of {} blocks is too big for the journal ({} blocks)",
                blocks.len(),
                self.capacity()
            )));
        }
        let sequence = self.sequence;
        let uuid: [u8; 16] = self.superblock[0x30..0x40].try_into().expect("16 bytes");
        let (sb_block, sb_after) = superblock;
        let sb_offset = (SUPERBLOCK_OFFSET as usize) % self.block_size;
        // Until the end, a failure leaves the disk to be replayed.
        self.broken = true;

        // 1. The blocks, behind descriptors, and the recovery flag.
        let mut at = self.first as usize;
        let entries: Vec<(&u64, &Vec<u8>)> = blocks.iter().collect();
        for chunk in entries.chunks(self.tags_per_descriptor()) {
            let mut descriptor = vec![0; self.block_size];
            header(&mut descriptor, DESCRIPTOR, sequence);
            let mut offset = HEADER_SIZE;
            for (i, (block, data)) in chunk.iter().enumerate() {
                let block =
                    u32::try_from(**block).map_err(|_| error("the disk is too big for Squire's journal"))?;
                let mut flags = 0;
                if i > 0 {
                    flags |= FLAG_SAME_UUID;
                }
                if i == chunk.len() - 1 {
                    flags |= FLAG_LAST_TAG;
                }
                let escape = be32(data, 0) == MAGIC;
                if escape {
                    flags |= FLAG_ESCAPE;
                }
                put_be32(&mut descriptor, offset, block);
                descriptor[offset + 6..offset + 8].copy_from_slice(&flags.to_be_bytes());
                offset += TAG_SIZE;
                if i == 0 {
                    descriptor[offset..offset + 16].copy_from_slice(&uuid);
                    offset += 16;
                }
            }
            device.write_block(self.map[at], &descriptor)?;
            at += 1;
            for (_, data) in chunk {
                if be32(data, 0) == MAGIC {
                    let mut escaped = data.to_vec();
                    escaped[..4].fill(0);
                    device.write_block(self.map[at], &escaped)?;
                } else {
                    device.write_block(self.map[at], data)?;
                }
                at += 1;
            }
        }
        let mut sb_now = vec![0; 1024];
        device.read_bytes(SUPERBLOCK_OFFSET, &mut sb_now)?;
        set_recover(&mut sb_now, true);
        device.write_bytes(SUPERBLOCK_OFFSET, &sb_now)?;
        device.flush()?;

        // 2. The commit block, and the journal's superblock pointing at
        // the transaction.
        let mut commit = vec![0; self.block_size];
        header(&mut commit, COMMIT, sequence);
        device.write_block(self.map[at], &commit)?;
        self.write_superblock(device, self.first)?;
        device.flush()?;
        self.sequence = sequence.wrapping_add(1);

        // 3. In place. The superblock keeps the recovery flag until the
        // journal is empty.
        for (block, data) in blocks {
            if *block == sb_block {
                let mut data = data.clone();
                set_recover(&mut data[sb_offset..sb_offset + 1024], true);
                device.write_block(*block, &data)?;
            } else {
                device.write_block(*block, data)?;
            }
        }
        device.flush()?;

        // 4. Empty again.
        self.write_superblock(device, 0)?;
        let mut sb = sb_after[sb_offset..sb_offset + 1024].to_vec();
        set_recover(&mut sb, false);
        device.write_bytes(SUPERBLOCK_OFFSET, &sb)?;
        device.flush()?;
        self.broken = false;
        Ok(())
    }

    /// Write the journal's superblock with the log starting at `start` (0:
    /// empty) and the current sequence number.
    fn write_superblock(&mut self, device: &mut Device, start: u32) -> Result<(), Error> {
        put_be32(&mut self.superblock, 0x18, self.sequence);
        put_be32(&mut self.superblock, 0x1c, start);
        device.write_block(self.map[0], &self.superblock)
    }
}

/// The tags of a descriptor block: block number and flags.
fn parse_tags(block: &[u8]) -> Result<Vec<(u64, u16)>, Error> {
    let mut tags = Vec::new();
    let mut offset = HEADER_SIZE;
    loop {
        if offset + TAG_SIZE > block.len() {
            return Err(error("a journal descriptor block is corrupt"));
        }
        let number = u64::from(be32(block, offset));
        let flags = u16::from_be_bytes([block[offset + 6], block[offset + 7]]);
        offset += TAG_SIZE;
        if flags & FLAG_SAME_UUID == 0 {
            offset += 16;
        }
        tags.push((number, flags));
        if flags & FLAG_LAST_TAG != 0 {
            return Ok(tags);
        }
    }
}

fn header(block: &mut [u8], kind: u32, sequence: u32) {
    put_be32(block, 0, MAGIC);
    put_be32(block, 4, kind);
    put_be32(block, 8, sequence);
}

/// Set or clear `needs_recovery` in an ext4 superblock (its 1024 bytes).
pub(crate) fn set_recover(sb: &mut [u8], on: bool) {
    let mut incompat = le32(sb, S_FEATURE_INCOMPAT);
    match on {
        true => incompat |= INCOMPAT_RECOVER,
        false => incompat &= !INCOMPAT_RECOVER,
    }
    sb[S_FEATURE_INCOMPAT..S_FEATURE_INCOMPAT + 4].copy_from_slice(&incompat.to_le_bytes());
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn put_be32(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().expect("2 bytes"))
}
