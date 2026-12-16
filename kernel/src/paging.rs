//! aarch64 stage 1 translation tables: 4 KiB granule, 39-bit virtual
//! addresses, so a walk starts at level 1.
//!
//! [`AddressSpace::map`] picks the largest block that fits each piece of a
//! range: 1 GiB at level 1, 2 MiB at level 2, else 4 KiB pages at level 3.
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
}

/// MAIR_EL1 value matching [`MemoryKind`]: attribute 0 is normal write-back
/// read/write-allocate memory (0xff), attribute 1 is Device-nGnRE (0x04).
pub const MAIR: u64 = 0xff | (0x04 << 8);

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
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MapError::Unaligned => write!(f, "range is not page aligned"),
            MapError::OutOfRange => write!(f, "range is outside the {VA_BITS}-bit address space"),
            MapError::AlreadyMapped(va) => write!(f, "{va:#x} is already mapped"),
            MapError::OutOfMemory => write!(f, "out of memory for translation tables"),
        }
    }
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
            let kind = if (desc >> ATTR_INDEX_SHIFT) & 0b111 == MemoryKind::Device as u64 {
                MemoryKind::Device
            } else {
                MemoryKind::Normal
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
