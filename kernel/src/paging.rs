//! aarch64 stage 1 translation tables: 4 KiB granule, 39-bit virtual
//! addresses, so a walk starts at level 1.
//!
//! [`AddressSpace::map`] picks the largest block that fits each piece of a
//! range: 1 GiB at level 1, 2 MiB at level 2, else 4 KiB pages at level 3.
//! [`AddressSpace::protect`] changes the permissions of mapped memory,
//! splitting blocks where the change covers only part of one.
//! This module only builds descriptors in memory; loading them into the MMU is
//! the kernel's job (`mmu.rs`). It works on the host too, for unit tests.

use core::fmt;

pub const PAGE_SIZE: usize = 4096;
const ENTRIES: usize = 512;
/// Virtual addresses are 39 bits wide (TCR_EL1.T0SZ = 25).
pub const VA_BITS: u32 = 39;

/// One translation table: 512 descriptors, one 4 KiB page.
#[repr(C, align(4096))]
pub struct Table(pub [u64; ENTRIES]);

impl Table {
    pub const fn empty() -> Table {
        Table([0; ENTRIES])
    }
}

/// Memory types, as indexes into MAIR_EL1 (see [`MAIR`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryKind {
    /// Normal memory, inner and outer write-back cacheable.
    Normal = 0,
    /// Device-nGnRE: MMIO registers.
    Device = 1,
    /// Normal memory that is not cached, where writes may be combined: a
    /// framebuffer, which what shows it reads past the caches.
    Uncached = 2,
}

/// MAIR_EL1 value matching [`MemoryKind`]: attribute 0 is normal write-back
/// read/write-allocate memory (0xff), attribute 1 is Device-nGnRE (0x04),
/// attribute 2 is normal non-cacheable memory (0x44).
pub const MAIR: u64 = 0xff | (0x04 << 8) | (0x44 << 16);

/// What a mapping allows. Kernel (EL1) access only; EL0 gets nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions {
    pub kind: MemoryKind,
    pub writable: bool,
    pub executable: bool,
}

impl Permissions {
    /// Kernel code: read and execute.
    pub const CODE: Permissions = Permissions {
        kind: MemoryKind::Normal,
        writable: false,
        executable: true,
    };
    /// Read-only data.
    pub const READ_ONLY: Permissions = Permissions {
        kind: MemoryKind::Normal,
        writable: false,
        executable: false,
    };
    /// Read/write data, never executable.
    pub const DATA: Permissions = Permissions {
        kind: MemoryKind::Normal,
        writable: true,
        executable: false,
    };
    /// MMIO registers.
    pub const DEVICE: Permissions = Permissions {
        kind: MemoryKind::Device,
        writable: true,
        executable: false,
    };
    /// A framebuffer.
    pub const FRAMEBUFFER: Permissions = Permissions {
        kind: MemoryKind::Uncached,
        writable: true,
        executable: false,
    };
}

// Descriptor bits.
const VALID: u64 = 1 << 0;
/// At levels 1 and 2: points to a next-level table, not a block. At level 3
/// this bit must be set for a page.
const TABLE_OR_PAGE: u64 = 1 << 1;
const ATTR_INDEX_SHIFT: u64 = 2;
/// `AP[2]`: read-only at EL1.
const READ_ONLY: u64 = 1 << 7;
/// Inner shareable.
const SH_INNER: u64 = 0b11 << 8;
/// Access flag: without it the first access faults.
const ACCESSED: u64 = 1 << 10;
/// Privileged execute never.
const PXN: u64 = 1 << 53;
/// Unprivileged execute never.
const UXN: u64 = 1 << 54;
/// Output address bits `[47:12]`.
const ADDRESS_MASK: u64 = 0x0000_ffff_ffff_f000;

/// Bytes covered by one entry at `level` (1 to 3).
const fn entry_size(level: usize) -> usize {
    PAGE_SIZE << (9 * (3 - level))
}

fn index(va: usize, level: usize) -> usize {
    (va / entry_size(level)) % ENTRIES
}

fn leaf_descriptor(pa: usize, level: usize, perms: Permissions) -> u64 {
    let mut desc = pa as u64 | VALID | ACCESSED | ((perms.kind as u64) << ATTR_INDEX_SHIFT);
    if level == 3 {
        desc |= TABLE_OR_PAGE;
    }
    if perms.kind == MemoryKind::Normal {
        desc |= SH_INNER;
    }
    if !perms.writable {
        desc |= READ_ONLY;
    }
    // EL0 never runs anything; kernel code is the only executable memory.
    desc |= UXN;
    if !perms.executable {
        desc |= PXN;
    }
    desc
}

#[derive(Debug, PartialEq, Eq)]
pub enum MapError {
    /// The address, physical address or length is not page aligned.
    Unaligned,
    /// The range goes past the 39-bit virtual address space.
    OutOfRange,
    /// Part of the range is already mapped.
    AlreadyMapped(usize),
    /// No memory for another translation table.
    OutOfMemory,
    /// Part of the range is not mapped.
    NotMapped(usize),
    /// Changing permissions cannot change the memory kind.
    KindChange(usize),
    /// The block at this address would have to be split, but a table or
    /// something else in use while it is briefly unmapped lies in it.
    SplitInUse(usize),
    /// Only part of the block at this address would be unmapped.
    PartOfBlock(usize),
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MapError::Unaligned => write!(f, "range is not page aligned"),
            MapError::OutOfRange => write!(f, "range is outside the {VA_BITS}-bit address space"),
            MapError::AlreadyMapped(va) => write!(f, "{va:#x} is already mapped"),
            MapError::OutOfMemory => write!(f, "out of memory for translation tables"),
            MapError::NotMapped(va) => write!(f, "{va:#x} is not mapped"),
            MapError::KindChange(va) => write!(f, "{va:#x} would change its memory kind"),
            MapError::SplitInUse(va) => write!(f, "the block at {va:#x} is in use and cannot be split"),
            MapError::PartOfBlock(va) => write!(f, "only part of the block at {va:#x} would be unmapped"),
        }
    }
}

/// TLB maintenance for [`AddressSpace::protect`] and [`AddressSpace::unmap`].
/// The kernel's drops the CPU's TLB entries; tests can count calls.
pub trait Tlb {
    /// A descriptor translating `va` changed, or went away: no TLB entry
    /// from before may be used after this returns.
    fn invalidate(&mut self, va: usize);

    /// The table at physical address `pa` was filled in and is about to be
    /// linked into the tree: make the writes visible to the table walker.
    fn table_written(&mut self, pa: usize);

    /// Break, then make: clear the descriptor at `entry`, which translates
    /// `va`, invalidate it, then write `desc` there and invalidate again.
    /// Between the two writes nothing may touch memory but `entry`: the
    /// memory the old descriptor mapped, which may hold the caller's stack,
    /// is unmapped meanwhile.
    ///
    /// # Safety
    ///
    /// `entry` must point into a live table, outside the memory it maps.
    unsafe fn replace(&mut self, entry: *mut u64, desc: u64, va: usize);
}

/// Where new translation tables come from, and how to reach them.
///
/// # Safety
///
/// `alloc_table` must return a zeroed table that nothing else uses, and
/// `table_at` must return the table at a physical address `alloc_table`
/// handed out earlier (or the root).
pub unsafe trait TableAllocator {
    /// Allocate a zeroed table, returning its physical address.
    fn alloc_table(&mut self) -> Option<usize>;
    /// The table at physical address `pa`.
    fn table_at(&mut self, pa: usize) -> *mut Table;
}

/// A tree of translation tables rooted at a level 1 table.
pub struct AddressSpace<A: TableAllocator> {
    root: usize,
    alloc: A,
}

impl<A: TableAllocator> AddressSpace<A> {
    pub fn new(mut alloc: A) -> Result<Self, MapError> {
        let root = alloc.alloc_table().ok_or(MapError::OutOfMemory)?;
        Ok(AddressSpace { root, alloc })
    }

    /// The table allocator, for example to find the tables it handed out.
    pub fn allocator(&self) -> &A {
        &self.alloc
    }

    /// Physical address of the level 1 table, for TTBR0_EL1.
    pub fn root(&self) -> usize {
        self.root
    }

    /// Map `len` bytes at virtual address `va` to physical address `pa`.
    pub fn map(&mut self, va: usize, pa: usize, len: usize, perms: Permissions) -> Result<(), MapError> {
        if !(va | pa | len).is_multiple_of(PAGE_SIZE) {
            return Err(MapError::Unaligned);
        }
        let end = va.checked_add(len).ok_or(MapError::OutOfRange)?;
        if end > 1 << VA_BITS {
            return Err(MapError::OutOfRange);
        }
        let (mut va, mut pa) = (va, pa);
        while va < end {
            // The largest block that is aligned on both sides and fits.
            let level = (1..=3)
                .find(|&level| {
                    let size = entry_size(level);
                    (va | pa).is_multiple_of(size) && end - va >= size
                })
                .expect("level 3 always fits a page-aligned range");
            self.map_one(va, pa, level, perms)?;
            va += entry_size(level);
            pa += entry_size(level);
        }
        Ok(())
    }

    /// Install one leaf descriptor at `level`, creating tables on the way.
    fn map_one(&mut self, va: usize, pa: usize, level: usize, perms: Permissions) -> Result<(), MapError> {
        let mut table = self.root;
        for current in 1..level {
            let entry = self.entry(table, va, current);
            // SAFETY: `entry` points into a live table owned by this tree.
            let desc = unsafe { *entry };
            table = if desc & VALID == 0 {
                let next = self.alloc.alloc_table().ok_or(MapError::OutOfMemory)?;
                // SAFETY: as above.
                unsafe { *entry = next as u64 | VALID | TABLE_OR_PAGE };
                next
            } else if desc & TABLE_OR_PAGE != 0 {
                (desc & ADDRESS_MASK) as usize
            } else {
                // A block already covers this address.
                return Err(MapError::AlreadyMapped(va));
            };
        }
        let entry = self.entry(table, va, level);
        // SAFETY: `entry` points into a live table owned by this tree.
        unsafe {
            if *entry & VALID != 0 {
                return Err(MapError::AlreadyMapped(va));
            }
            *entry = leaf_descriptor(pa, level, perms);
        }
        Ok(())
    }

    fn entry(&mut self, table: usize, va: usize, level: usize) -> *mut u64 {
        let table = self.alloc.table_at(table);
        // SAFETY: the allocator hands out valid tables, and the index is
        // below 512.
        unsafe { (&raw mut (*table).0).cast::<u64>().add(index(va, level)) }
    }

    /// Change the permissions of the `len` bytes mapped at `va` to `perms`,
    /// keeping where they map to. A block only partly in the range is split
    /// into smaller ones first, with the mapping and permissions it had.
    /// The memory kind cannot change, and the whole range must be mapped;
    /// on an error, the part of the range before it may have changed.
    ///
    /// `tlb` hears of every descriptor that changed or went away, in time to
    /// drop stale TLB entries before the next change: a block being split is
    /// made invalid first and replaced by its table after `tlb` heard of it
    /// (the architecture's break-before-make rule), so its memory is briefly
    /// unmapped, and nothing may touch it meanwhile.
    pub fn protect(
        &mut self,
        va: usize,
        len: usize,
        perms: Permissions,
        tlb: &mut impl Tlb,
    ) -> Result<(), MapError> {
        self.protect_as_far_as_it_can(va, len, perms, tlb)
            .map_err(|(_, e)| e)
    }

    /// [`AddressSpace::protect`], but an error says where it stopped as well: the
    /// part of the range before that address changed, and nothing after.
    pub fn protect_as_far_as_it_can(
        &mut self,
        va: usize,
        len: usize,
        perms: Permissions,
        tlb: &mut impl Tlb,
    ) -> Result<(), (usize, MapError)> {
        if !(va | len).is_multiple_of(PAGE_SIZE) {
            return Err((va, MapError::Unaligned));
        }
        let end = va.checked_add(len).ok_or((va, MapError::OutOfRange))?;
        if end > 1 << VA_BITS {
            return Err((va, MapError::OutOfRange));
        }
        let mut at = va;
        while at < end {
            at += self.protect_one(at, end, perms, tlb).map_err(|e| (at, e))?;
        }
        Ok(())
    }

    /// Change the permissions of the leaf mapping `va`, splitting blocks
    /// until one starts at `va` and fits before `end`. Returns the size of
    /// the leaf changed.
    fn protect_one(
        &mut self,
        va: usize,
        end: usize,
        perms: Permissions,
        tlb: &mut impl Tlb,
    ) -> Result<usize, MapError> {
        let mut table = self.root;
        for level in 1..=3 {
            let entry = self.entry(table, va, level);
            // SAFETY: `entry` points into a live table owned by this tree.
            let desc = unsafe { *entry };
            if desc & VALID == 0 {
                return Err(MapError::NotMapped(va));
            }
            if level < 3 && desc & TABLE_OR_PAGE != 0 {
                table = (desc & ADDRESS_MASK) as usize;
                continue;
            }
            let size = entry_size(level);
            if level < 3 && !(va.is_multiple_of(size) && end - va >= size) {
                // Split the block into a table of the next level's blocks
                // (or pages), then carry on down into it.
                table = self.split(entry, va & !(size - 1), level, tlb)?;
                continue;
            }
            if (desc >> ATTR_INDEX_SHIFT) & 0b111 != perms.kind as u64 {
                return Err(MapError::KindChange(va));
            }
            let pa = (desc & ADDRESS_MASK) as usize;
            // Permissions only: no break-before-make needed.
            // SAFETY: as above.
            unsafe { *entry = leaf_descriptor(pa, level, perms) };
            tlb.invalidate(va);
            return Ok(size);
        }
        unreachable!("level 3 entries are always leaves")
    }

    /// Unmap the `len` bytes mapped at `va`. The whole range must be mapped,
    /// and in blocks and pages that lie in it: none is split. On an error,
    /// the part of the range before it is unmapped. The tables stay, for the
    /// next mapping there.
    ///
    /// `tlb` hears of every descriptor that went away. Until this returns,
    /// what the range mapped to may still be read and written through it.
    pub fn unmap(&mut self, va: usize, len: usize, tlb: &mut impl Tlb) -> Result<(), MapError> {
        if !(va | len).is_multiple_of(PAGE_SIZE) {
            return Err(MapError::Unaligned);
        }
        let end = va.checked_add(len).ok_or(MapError::OutOfRange)?;
        if end > 1 << VA_BITS {
            return Err(MapError::OutOfRange);
        }
        let mut va = va;
        while va < end {
            va += self.unmap_one(va, end, tlb)?;
        }
        Ok(())
    }

    /// Unmap the leaf that starts at `va` and ends by `end`. Returns its
    /// size.
    fn unmap_one(&mut self, va: usize, end: usize, tlb: &mut impl Tlb) -> Result<usize, MapError> {
        let mut table = self.root;
        for level in 1..=3 {
            let entry = self.entry(table, va, level);
            // SAFETY: `entry` points into a live table owned by this tree.
            let desc = unsafe { *entry };
            if desc & VALID == 0 {
                return Err(MapError::NotMapped(va));
            }
            if level < 3 && desc & TABLE_OR_PAGE != 0 {
                table = (desc & ADDRESS_MASK) as usize;
                continue;
            }
            let size = entry_size(level);
            if !va.is_multiple_of(size) || end - va < size {
                return Err(MapError::PartOfBlock(va & !(size - 1)));
            }
            // SAFETY: as above.
            unsafe { *entry = 0 };
            tlb.invalidate(va);
            return Ok(size);
        }
        unreachable!("level 3 entries are always leaves")
    }

    /// Replace the block descriptor at `entry` (at `level`, mapping `va`)
    /// with a table of the next level's descriptors mapping the same memory
    /// the same way. Returns the new table.
    fn split(
        &mut self,
        entry: *mut u64,
        va: usize,
        level: usize,
        tlb: &mut impl Tlb,
    ) -> Result<usize, MapError> {
        let child_level = level + 1;
        let child_size = entry_size(child_level);
        // The block is unmapped while its parent table is written, so
        // neither that table nor the new one may be in it. (Tables are
        // reached by their physical address, which is their address in an
        // identity map.) Anything else, such as the caller's stack, may be:
        // `Tlb::replace` touches nothing else meanwhile.
        let block_range = va..va + entry_size(level);
        let parent = (entry as usize) & !(PAGE_SIZE - 1);
        if block_range.contains(&parent) {
            return Err(MapError::SplitInUse(va));
        }
        let next = self.alloc.alloc_table().ok_or(MapError::OutOfMemory)?;
        if block_range.contains(&next) {
            return Err(MapError::SplitInUse(va));
        }
        // SAFETY: `entry` points into a live table owned by this tree.
        let block = unsafe { *entry };
        let attrs = block & !ADDRESS_MASK & !TABLE_OR_PAGE;
        let base = (block & ADDRESS_MASK) as usize;
        let page_bit = if child_level == 3 { TABLE_OR_PAGE } else { 0 };
        let children = self.alloc.table_at(next);
        for i in 0..ENTRIES {
            // SAFETY: a fresh table from the allocator; `i` is below 512.
            unsafe { (*children).0[i] = (base + i * child_size) as u64 | attrs | page_bit };
        }
        tlb.table_written(next);
        // SAFETY: as above; the parent table is outside the block.
        unsafe { tlb.replace(entry, next as u64 | VALID | TABLE_OR_PAGE, va) };
        Ok(next)
    }

    /// Walk the tables for `va`: the physical address it maps to and its
    /// permissions, or `None` if it is unmapped.
    pub fn translate(&mut self, va: usize) -> Option<(usize, Permissions)> {
        let mut table = self.root;
        for level in 1..=3 {
            // SAFETY: `entry` points into a live table owned by this tree.
            let desc = unsafe { *self.entry(table, va, level) };
            if desc & VALID == 0 {
                return None;
            }
            let is_leaf = level == 3 || desc & TABLE_OR_PAGE == 0;
            if !is_leaf {
                table = (desc & ADDRESS_MASK) as usize;
                continue;
            }
            let base = (desc & ADDRESS_MASK) as usize & !(entry_size(level) - 1);
            let kind = match (desc >> ATTR_INDEX_SHIFT) & 0b111 {
                1 => MemoryKind::Device,
                2 => MemoryKind::Uncached,
                _ => MemoryKind::Normal,
            };
            let perms = Permissions {
                kind,
                writable: desc & READ_ONLY == 0,
                executable: desc & PXN == 0,
            };
            return Some((base + va % entry_size(level), perms));
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::boxed::Box;
    use std::vec::Vec;

    /// Tables on the host heap; their "physical addresses" are their real
    /// addresses. Raw pointers (not `Box`es) are kept, since the tables are
    /// written through pointers handed out by `table_at`.
    #[derive(Default)]
    struct HostTables(Vec<*mut Table>);

    impl Drop for HostTables {
        fn drop(&mut self) {
            for &table in &self.0 {
                // SAFETY: from `Box::into_raw` in `alloc_table`, freed once.
                drop(unsafe { Box::from_raw(table) });
            }
        }
    }

    // SAFETY: every table is a fresh zeroed allocation owned by `self`.
    unsafe impl TableAllocator for HostTables {
        fn alloc_table(&mut self) -> Option<usize> {
            let table = Box::into_raw(Box::new(Table::empty()));
            self.0.push(table);
            Some(table.addr())
        }

        fn table_at(&mut self, pa: usize) -> *mut Table {
            // Look the pointer up rather than casting, to keep provenance.
            *self.0.iter().find(|t| t.addr() == pa).expect("not a table")
        }
    }

    const GIB: usize = 1 << 30;
    const MIB: usize = 1 << 20;

    fn space() -> AddressSpace<HostTables> {
        AddressSpace::new(HostTables::default()).unwrap()
    }

    #[test]
    fn uses_gib_blocks_when_aligned() {
        let mut s = space();
        s.map(0, 0, GIB, Permissions::DEVICE).unwrap();
        // One table: the root.
        assert_eq!(s.alloc.0.len(), 1);
        assert_eq!(s.translate(0x0900_0000), Some((0x0900_0000, Permissions::DEVICE)));
    }

    #[test]
    fn mixes_block_sizes() {
        let mut s = space();
        // 4 KiB pages up to the next 2 MiB boundary, then 2 MiB blocks.
        let start = GIB + 2 * MIB - 3 * PAGE_SIZE;
        s.map(start, start, 3 * PAGE_SIZE + 4 * MIB, Permissions::DATA)
            .unwrap();
        // Root, one level 2 table, one level 3 table.
        assert_eq!(s.alloc.0.len(), 3);
        for va in [start, start + PAGE_SIZE, GIB + 2 * MIB, GIB + 6 * MIB - 1] {
            assert_eq!(s.translate(va), Some((va, Permissions::DATA)), "{va:#x}");
        }
        assert_eq!(s.translate(start - 1), None);
        assert_eq!(s.translate(GIB + 6 * MIB), None);
    }

    #[test]
    fn keeps_permissions_apart() {
        let mut s = space();
        let base = GIB + 2 * MIB;
        s.map(base, base, PAGE_SIZE, Permissions::CODE).unwrap();
        s.map(
            base + PAGE_SIZE,
            base + PAGE_SIZE,
            PAGE_SIZE,
            Permissions::READ_ONLY,
        )
        .unwrap();
        s.map(
            base + 3 * PAGE_SIZE,
            base + 3 * PAGE_SIZE,
            PAGE_SIZE,
            Permissions::DATA,
        )
        .unwrap();
        assert_eq!(s.translate(base + 8), Some((base + 8, Permissions::CODE)));
        assert_eq!(
            s.translate(base + PAGE_SIZE),
            Some((base + PAGE_SIZE, Permissions::READ_ONLY))
        );
        // A guard page stays unmapped.
        assert_eq!(s.translate(base + 2 * PAGE_SIZE), None);
        assert_eq!(
            s.translate(base + 3 * PAGE_SIZE),
            Some((base + 3 * PAGE_SIZE, Permissions::DATA))
        );
    }

    #[test]
    fn maps_to_other_physical_addresses() {
        let mut s = space();
        s.map(0x10_0000_0000, 0x4000_0000, 2 * MIB, Permissions::DATA)
            .unwrap();
        assert_eq!(
            s.translate(0x10_0000_1234),
            Some((0x4000_1234, Permissions::DATA))
        );
    }

    #[test]
    fn descriptors_have_the_expected_bits() {
        let page = leaf_descriptor(0x4020_0000, 3, Permissions::CODE);
        assert_eq!(page, 0x4020_0000 | 0b11 | ACCESSED | SH_INNER | READ_ONLY | UXN);
        let block = leaf_descriptor(0x4000_0000, 1, Permissions::DEVICE);
        assert_eq!(block, 0x4000_0000 | 0b01 | (1 << 2) | ACCESSED | UXN | PXN);
    }

    /// Records the TLB maintenance `protect` asks for.
    #[derive(Default)]
    struct Recorder {
        invalidated: Vec<usize>,
        tables: usize,
    }

    impl Tlb for Recorder {
        fn invalidate(&mut self, va: usize) {
            self.invalidated.push(va);
        }

        unsafe fn replace(&mut self, entry: *mut u64, desc: u64, va: usize) {
            // SAFETY: the caller's.
            unsafe { *entry = 0 };
            self.invalidate(va);
            // SAFETY: as above.
            unsafe { *entry = desc };
            self.invalidate(va);
        }

        fn table_written(&mut self, _pa: usize) {
            self.tables += 1;
        }
    }

    #[test]
    fn protect_splits_blocks_down_to_pages() {
        let mut s = space();
        let base = GIB + 4 * MIB;
        s.map(base, base, 4 * MIB, Permissions::DATA).unwrap();
        assert_eq!(s.alloc.0.len(), 2);
        // Two pages in the middle of the second 2 MiB block become code.
        let code = base + 2 * MIB + 3 * PAGE_SIZE;
        let mut tlb = Recorder::default();
        s.protect(code, 2 * PAGE_SIZE, Permissions::CODE, &mut tlb)
            .unwrap();
        // One level 3 table for the split block; the first block is untouched.
        assert_eq!(s.alloc.0.len(), 3);
        assert_eq!(tlb.tables, 1);
        // The block went away and came back as a table, then two pages changed.
        assert_eq!(
            tlb.invalidated,
            [base + 2 * MIB, base + 2 * MIB, code, code + PAGE_SIZE]
        );
        assert_eq!(s.translate(code), Some((code, Permissions::CODE)));
        assert_eq!(
            s.translate(code + PAGE_SIZE + 8),
            Some((code + PAGE_SIZE + 8, Permissions::CODE))
        );
        // Everything around keeps its mapping and permissions.
        for va in [
            base,
            base + 2 * MIB,
            code - 1,
            code + 2 * PAGE_SIZE,
            base + 4 * MIB - 1,
        ] {
            assert_eq!(s.translate(va), Some((va, Permissions::DATA)), "{va:#x}");
        }
        // Back to data: the table stays, and no new one is needed.
        s.protect(code, 2 * PAGE_SIZE, Permissions::DATA, &mut tlb)
            .unwrap();
        assert_eq!(s.alloc.0.len(), 3);
        assert_eq!(s.translate(code), Some((code, Permissions::DATA)));
    }

    #[test]
    fn protect_changes_whole_blocks_in_place() {
        let mut s = space();
        // Not 1 GiB aligned, so 2 MiB blocks (and pages before them).
        let base = GIB + 2 * MIB;
        s.map(base, base, 6 * MIB, Permissions::DATA).unwrap();
        let tables = s.alloc.0.len();
        let mut tlb = Recorder::default();
        s.protect(base + 2 * MIB, 2 * MIB, Permissions::READ_ONLY, &mut tlb)
            .unwrap();
        assert_eq!(s.alloc.0.len(), tables);
        assert_eq!(tlb.invalidated, [base + 2 * MIB]);
        assert_eq!(
            s.translate(base + 3 * MIB),
            Some((base + 3 * MIB, Permissions::READ_ONLY))
        );
        assert_eq!(
            s.translate(base + 4 * MIB),
            Some((base + 4 * MIB, Permissions::DATA))
        );
    }

    #[test]
    fn protect_splits_gib_blocks_twice() {
        let mut s = space();
        s.map(GIB, 0x8000_0000, GIB, Permissions::DATA).unwrap();
        let mut tlb = Recorder::default();
        s.protect(GIB + PAGE_SIZE, PAGE_SIZE, Permissions::CODE, &mut tlb)
            .unwrap();
        // A level 2 table, then a level 3 table.
        assert_eq!(tlb.tables, 2);
        assert_eq!(
            s.translate(GIB + PAGE_SIZE),
            Some((0x8000_1000, Permissions::CODE))
        );
        assert_eq!(s.translate(GIB), Some((0x8000_0000, Permissions::DATA)));
        assert_eq!(
            s.translate(GIB + 512 * MIB),
            Some((0x8000_0000 + 512 * MIB, Permissions::DATA))
        );
    }

    #[test]
    fn protect_refuses_what_it_cannot_do() {
        let mut s = space();
        let mut tlb = Recorder::default();
        s.map(GIB, GIB, 2 * PAGE_SIZE, Permissions::DATA).unwrap();
        assert_eq!(
            s.protect(GIB, 3 * PAGE_SIZE, Permissions::CODE, &mut tlb),
            Err(MapError::NotMapped(GIB + 2 * PAGE_SIZE))
        );
        // The first two pages changed before it stopped.
        assert_eq!(
            s.protect_as_far_as_it_can(GIB, 3 * PAGE_SIZE, Permissions::CODE, &mut tlb),
            Err((GIB + 2 * PAGE_SIZE, MapError::NotMapped(GIB + 2 * PAGE_SIZE)))
        );
        assert_eq!(
            s.translate(GIB + PAGE_SIZE),
            Some((GIB + PAGE_SIZE, Permissions::CODE))
        );
        assert_eq!(
            s.protect(GIB, PAGE_SIZE, Permissions::DEVICE, &mut tlb),
            Err(MapError::KindChange(GIB))
        );
        assert_eq!(
            s.protect(GIB + 1, PAGE_SIZE, Permissions::CODE, &mut tlb),
            Err(MapError::Unaligned)
        );
    }

    #[test]
    fn unmap_undoes_map_and_keeps_the_tables() {
        let mut s = space();
        let va = GIB + 2 * MIB;
        s.map(va, 0x8000_1000, 3 * PAGE_SIZE, Permissions::DATA).unwrap();
        let tables = s.alloc.0.len();
        let mut tlb = Recorder::default();
        s.unmap(va + PAGE_SIZE, 2 * PAGE_SIZE, &mut tlb).unwrap();
        assert_eq!(tlb.invalidated, [va + PAGE_SIZE, va + 2 * PAGE_SIZE]);
        assert_eq!(s.translate(va), Some((0x8000_1000, Permissions::DATA)));
        assert_eq!(s.translate(va + PAGE_SIZE), None);
        assert_eq!(s.translate(va + 2 * PAGE_SIZE), None);
        // The pages can be mapped again, to other memory, with no new table.
        s.map(va + PAGE_SIZE, 0x9000_0000, 2 * PAGE_SIZE, Permissions::READ_ONLY)
            .unwrap();
        assert_eq!(s.alloc.0.len(), tables);
        assert_eq!(
            s.translate(va + PAGE_SIZE + 8),
            Some((0x9000_0008, Permissions::READ_ONLY))
        );
    }

    #[test]
    fn unmap_refuses_what_it_cannot_do() {
        let mut s = space();
        let mut tlb = Recorder::default();
        s.map(2 * MIB, 2 * MIB, 2 * MIB + PAGE_SIZE, Permissions::DATA)
            .unwrap();
        assert_eq!(
            s.unmap(2 * MIB, PAGE_SIZE, &mut tlb),
            Err(MapError::PartOfBlock(2 * MIB))
        );
        assert_eq!(
            s.unmap(3 * MIB, MIB, &mut tlb),
            Err(MapError::PartOfBlock(2 * MIB))
        );
        assert_eq!(
            s.unmap(2 * MIB + 1, PAGE_SIZE, &mut tlb),
            Err(MapError::Unaligned)
        );
        assert_eq!(
            s.unmap(1 << VA_BITS, PAGE_SIZE, &mut tlb),
            Err(MapError::OutOfRange)
        );
        assert!(tlb.invalidated.is_empty());
        // The block goes whole, then the page, and nothing is left.
        assert_eq!(
            s.unmap(2 * MIB, 2 * MIB + 2 * PAGE_SIZE, &mut tlb),
            Err(MapError::NotMapped(4 * MIB + PAGE_SIZE))
        );
        assert_eq!(tlb.invalidated, [2 * MIB, 4 * MIB]);
        assert_eq!(s.translate(2 * MIB), None);
        assert_eq!(s.translate(4 * MIB), None);
    }

    #[test]
    fn rejects_bad_ranges() {
        let mut s = space();
        assert_eq!(
            s.map(1, 0, PAGE_SIZE, Permissions::DATA),
            Err(MapError::Unaligned)
        );
        assert_eq!(s.map(0, 0, 100, Permissions::DATA), Err(MapError::Unaligned));
        assert_eq!(
            s.map(1 << VA_BITS, 0, PAGE_SIZE, Permissions::DATA),
            Err(MapError::OutOfRange)
        );
        s.map(0, 0, 4 * MIB, Permissions::DATA).unwrap();
        assert_eq!(
            s.map(2 * MIB, 2 * MIB, PAGE_SIZE, Permissions::DATA),
            Err(MapError::AlreadyMapped(2 * MIB))
        );
        assert_eq!(
            s.map(0, 0, PAGE_SIZE, Permissions::DATA),
            Err(MapError::AlreadyMapped(0))
        );
    }
}
