//! Turning on the MMU with an identity map.
//!
//! Virtual addresses equal physical ones, so nothing moves when the MMU comes
//! on. What the MMU buys us now:
//!
//! - RAM becomes normal, cacheable memory. With the MMU off every access is
//!   treated as device memory, which is slow on real hardware and faults on
//!   unaligned accesses, which Wasmtime makes.
//! - W^X for the kernel: code is read-only, everything else non-executable.
//! - Unmapped guard pages below each core's stacks.
//! - Nothing at address 0: reading through null faults. Cranelift's code
//!   counts on that to raise some of WebAssembly's traps, such as a call
//!   through a null function reference, without a check of its own.
//!
//! - Memory made executable on purpose, page by page, for native code that
//!   Wasmtime loads. It is read-only while
//!   executable ([`make_executable`]), and only data again once Wasmtime is
//!   done with it ([`make_data`]).
//!
//! The upper half of the address space (`TTBR1_EL1`, from [`UPPER`] up) is
//! for memory whose place matters: WebAssembly's garbage-collected heaps
//! (`gc_heap.rs`), each in a range of addresses that is mostly unmapped. What
//! is mapped there comes from the kernel's heap, so it is in the identity
//! map too.
//!
//! Every core uses the same translation tables and settings (`cores.rs`), and
//! what changes in the tables goes for all of them: the TLB maintenance here
//! is for the whole inner shareable domain, which is every core.
//!
//! Guard pages around WebAssembly linear memories come later: native code
//! checks every access to those explicitly for now.

use crate::arch::{read_sysreg, write_sysreg};
use crate::cores;
use alloc::alloc::{Layout, alloc_zeroed};
use core::arch::asm;
use core::cell::UnsafeCell;
use core::ops::Range;
use spin::Mutex;
use squire_kernel::machine::Machine;
use squire_kernel::paging::{
    self, AddressSpace, MAIR, PAGE_SIZE, Permissions, Table, TableAllocator, Tlb, VA_BITS,
};

unsafe extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __stacks_start: u8;
    static __kernel_end: u8;
}

/// Most translation tables the identity map can need: the root, a level 2
/// table per GiB with RAM or devices in it, level 3 tables for the kernel
/// image and the uneven ends of RAM, and a level 3 table for each 2 MiB
/// block of the heap that executable code was loaded into (the native
/// compiler takes about 25).
const MAX_TABLES: usize = 128;

/// Devices are mapped in blocks of this size, which need no table of pages.
const DEVICE_BLOCK: usize = 2 << 20;

/// The identity map, once the MMU is on.
static SPACE: Mutex<Option<AddressSpace<PoolTables>>> = Mutex::new(None);

/// Where translation tables come from: a pool in the kernel image (512
/// KiB of `.bss`), which is mapped with its own blocks and pages, apart
/// from the heap's. Splitting a heap block unmaps it for a moment while
/// its parent table is written, so no table may live in the heap's blocks
/// (frames from the frame allocator could sit at the heap's edges, in the
/// same 2 MiB block).
struct TablePool(UnsafeCell<[Table; MAX_TABLES]>);

// SAFETY: tables are handed out once each, by `PoolTables` under the
// `SPACE` lock (or before there is a second core or an interrupt).
unsafe impl Sync for TablePool {}

static POOL: TablePool = TablePool(UnsafeCell::new([const { Table::empty() }; MAX_TABLES]));

/// The pool's address range, for cache maintenance.
fn pool_range() -> Range<usize> {
    let start = POOL.0.get().addr();
    start..start + size_of::<[Table; MAX_TABLES]>()
}

/// Hands out the tables of [`POOL`], in order. They are reached through the
/// identity map (or directly, while the MMU is still off).
struct PoolTables {
    count: usize,
}

// SAFETY: each table is handed out once and used by nothing else; `.bss`
// starts zeroed, and nothing writes a table before it is handed out.
unsafe impl TableAllocator for PoolTables {
    fn alloc_table(&mut self) -> Option<usize> {
        if self.count == MAX_TABLES {
            return None;
        }
        // SAFETY: in bounds; only the address is taken.
        let table = unsafe { (&raw mut (*POOL.0.get())[self.count]).addr() };
        self.count += 1;
        Some(table)
    }

    fn table_at(&mut self, pa: usize) -> *mut Table {
        pa as *mut Table
    }
}

/// Where the upper half of the address space starts: 512 GiB before the end
/// of the 64-bit addresses.
pub const UPPER: usize = usize::MAX << VA_BITS;

/// The upper half, once [`init_upper`] was called. Its addresses here are
/// from [`UPPER`] on.
static UPPER_SPACE: Mutex<Option<AddressSpace<HeapTables>>> = Mutex::new(None);

/// Translation tables from the kernel's heap, for the upper half. (They may
/// be in a heap block that [`protect`] splits: it does not read them, and the
/// table walker reads them at their physical addresses.)
struct HeapTables;

// SAFETY: each table is a zeroed allocation of its own, never freed, and is
// reached at its address in the identity map.
unsafe impl TableAllocator for HeapTables {
    fn alloc_table(&mut self) -> Option<usize> {
        // SAFETY: a table is not of size zero.
        let table = unsafe { alloc_zeroed(Layout::new::<Table>()) };
        // It is about to be linked into tables in use, and the walker must
        // not see it with what was in that memory before.
        // SAFETY: a barrier only.
        unsafe { asm!("dsb ishst", options(nostack)) };
        (!table.is_null()).then(|| table.addr())
    }

    fn table_at(&mut self, pa: usize) -> *mut Table {
        pa as *mut Table
    }
}

// TCR_EL1 fields.
const TCR_T0SZ: u64 = 64 - VA_BITS as u64;
const TCR_IRGN0_WBWA: u64 = 0b01 << 8;
const TCR_ORGN0_WBWA: u64 = 0b01 << 10;
const TCR_SH0_INNER: u64 = 0b11 << 12;
const TCR_TG0_4K: u64 = 0b00 << 14;
const TCR_T1SZ: u64 = (64 - VA_BITS as u64) << 16;
/// Disable walks through TTBR1_EL1: there is no upper half until
/// [`init_upper`].
const TCR_EPD1: u64 = 1 << 23;
const TCR_IRGN1_WBWA: u64 = 0b01 << 24;
const TCR_ORGN1_WBWA: u64 = 0b01 << 26;
const TCR_SH1_INNER: u64 = 0b11 << 28;
const TCR_TG1_4K: u64 = 0b10 << 30;
const TCR_IPS_SHIFT: u64 = 32;

// SCTLR_EL1 bits.
const SCTLR_M: u64 = 1 << 0;
const SCTLR_A: u64 = 1 << 1;
const SCTLR_C: u64 = 1 << 2;
const SCTLR_I: u64 = 1 << 12;
const SCTLR_WXN: u64 = 1 << 19;

fn addr(symbol: &u8) -> usize {
    symbol as *const u8 as usize
}

/// The smallest data cache line, in bytes.
fn dcache_line() -> usize {
    // CTR_EL0.DminLine: log2 of its size, in words.
    4 << ((read_sysreg!(ctr_el0) >> 16) & 0xf)
}

/// Write what is in `range` back to memory, where a core whose caches are off
/// sees it.
pub fn write_back(range: Range<usize>) {
    for va in (range.start..range.end).step_by(dcache_line()) {
        // SAFETY: cleaning writes dirty lines back; memory is unchanged.
        unsafe { asm!("dc cvac, {}", in(reg) va, options(nostack)) };
    }
    crate::arch::data_sync_barrier();
}

/// Invalidate the data cache lines covering `range`, to the point of
/// coherency, so no stale line from before the kernel started shadows memory
/// the kernel wrote with the caches off.
fn invalidate_dcache(range: Range<usize>) {
    let line = dcache_line();
    let mut va = range.start & !(line - 1);
    while va < range.end {
        // SAFETY: invalidating discards cached copies only; with the caches
        // off since boot, everything the kernel wrote is in memory already.
        unsafe { asm!("dc ivac, {}", in(reg) va, options(nostack)) };
        va += line;
    }
}

/// Build the identity map, of `framebuffer` too, and turn on the MMU and
/// caches. Call once, before anything takes a lock or uses other memory than
/// the kernel's own.
pub fn init(machine: &Machine, framebuffer: Option<Range<usize>>) {
    // SAFETY: only the addresses of these linker symbols are taken.
    let (kernel_start, text_end, rodata_start, rodata_end, data_start, stacks_start, kernel_end) = unsafe {
        (
            addr(&__kernel_start),
            addr(&__text_end),
            addr(&__rodata_start),
            addr(&__rodata_end),
            addr(&__data_start),
            addr(&__stacks_start),
            addr(&__kernel_end),
        )
    };
    let ram = machine.ram.as_slice();
    let kernel_ram = ram
        .iter()
        .find(|r| r.start <= kernel_start && kernel_end <= r.end)
        .expect("the kernel is not in RAM");

    let mut space = AddressSpace::new(PoolTables { count: 0 }).expect("no memory for translation tables");
    let regions = [
        (kernel_ram.start, kernel_start, Permissions::DATA),
        (kernel_start, text_end, Permissions::CODE),
        (rodata_start, rodata_end, Permissions::READ_ONLY),
        (data_start, stacks_start, Permissions::DATA),
        (kernel_end, kernel_ram.end, Permissions::DATA),
    ];
    // The guard pages between the stacks stay unmapped.
    let stacks = cores::stack_memory().map(|r| (r.start, r.end, Permissions::DATA));
    let other_ram = ram
        .iter()
        .filter(|r| *r != kernel_ram)
        .map(|r| (r.start, r.end, Permissions::DATA));
    // Only what the kernel has a driver for (or a driver component's part
    // of one), in whole blocks: what else is there stays unmapped.
    let devices = machine.device_memory(DEVICE_BLOCK);
    let devices = devices
        .as_slice()
        .iter()
        .map(|r| (r.start, r.end, Permissions::DEVICE));
    let framebuffer = framebuffer.map(|r| (r.start, r.end, Permissions::FRAMEBUFFER));
    for (start, end, perms) in regions
        .into_iter()
        .chain(stacks)
        .chain(other_ram)
        .chain(devices)
        .chain(framebuffer)
    {
        if let Err(e) = space.map(start, start, end - start, perms) {
            panic!("cannot map {start:#x}..{end:#x}: {e}");
        }
    }

    // Physical address size the CPU supports, from ID_AA64MMFR0_EL1.PARange.
    let ips = read_sysreg!(id_aa64mmfr0_el1) & 0b111;
    let tcr = TCR_T0SZ
        | TCR_IRGN0_WBWA
        | TCR_ORGN0_WBWA
        | TCR_SH0_INNER
        | TCR_TG0_4K
        | TCR_T1SZ
        | TCR_EPD1
        | TCR_IRGN1_WBWA
        | TCR_ORGN1_WBWA
        | TCR_SH1_INNER
        | TCR_TG1_4K
        | (ips << TCR_IPS_SHIFT);

    // Everything the kernel wrote so far went straight to memory (the caches
    // are off). Make sure no stale cache line from before the kernel started
    // (the boot loader's, say) can shadow it once the table walker and the
    // CPU read through the caches: the tables, and the kernel's data (boot.s
    // relocates pointers in the read-only data too) and stacks. This is what
    // Linux does for its early tables.
    invalidate_dcache(pool_range());
    invalidate_dcache(rodata_start..kernel_end);
    // SAFETY: the tables identity map all of RAM, including this code, its
    // stack and its data, with the permissions they need, and the devices
    // the kernel uses, so execution carries on unchanged once the MMU is on.
    unsafe {
        asm!(
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {ttbr0}",
            // Wait for the cache maintenance and table writes to complete,
            // and drop any stale TLB entries, before turning translation on.
            "dsb sy",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            "mrs {sctlr}, sctlr_el1",
            "orr {sctlr}, {sctlr}, {set}",
            "bic {sctlr}, {sctlr}, {clear}",
            "msr sctlr_el1, {sctlr}",
            "isb",
            mair = in(reg) MAIR,
            tcr = in(reg) tcr,
            ttbr0 = in(reg) space.root() as u64,
            sctlr = out(reg) _,
            set = in(reg) SCTLR_M | SCTLR_C | SCTLR_I | SCTLR_WXN,
            clear = in(reg) SCTLR_A,
            options(nostack),
        );
    }
    *SPACE.lock() = Some(space);
}

/// Turn on the upper half of the address space, with nothing mapped in it.
/// Call once, after the heap is up.
pub fn init_upper() {
    let space = AddressSpace::new(HeapTables).expect("no memory for translation tables");
    write_sysreg!(ttbr1_el1, space.root() as u64);
    // SAFETY: the empty table is complete before the walker can see it, and
    // the walker sees it before anything uses the upper half. The lower
    // half, which everything uses, stays as it is.
    unsafe { asm!("dsb ishst", "isb", options(nostack)) };
    write_sysreg!(tcr_el1, read_sysreg!(tcr_el1) & !TCR_EPD1);
    // SAFETY: as above; dropping TLB entries only costs walks.
    unsafe { asm!("isb", "tlbi vmalle1", "dsb ish", "isb", options(nostack)) };
    *UPPER_SPACE.lock() = Some(space);
}

/// Map the memory at `memory` (an address in the heap) at `va`, in the upper
/// half, as data. Both addresses and `len` must be page aligned, and nothing
/// may be mapped there. On an error, nothing is.
pub fn map_upper(va: usize, memory: usize, len: usize) -> Result<(), paging::MapError> {
    let mut space = UPPER_SPACE.lock();
    let space = space.as_mut().expect("mmu::init_upper not called");
    let start = va.checked_sub(UPPER).ok_or(paging::MapError::OutOfRange)?;
    for offset in (0..len).step_by(PAGE_SIZE) {
        if let Err(e) = space.map(start + offset, memory + offset, PAGE_SIZE, Permissions::DATA) {
            space
                .unmap(start, offset, &mut CpuTlb { base: UPPER })
                .expect("these pages were just mapped");
            return Err(e);
        }
    }
    // No TLB holds an entry for what was not mapped, so the walker only has
    // to see the new descriptors.
    // SAFETY: barriers only.
    unsafe { asm!("dsb ishst", "isb", options(nostack)) };
    Ok(())
}

/// Unmap what [`map_upper`] mapped at `va`. Nothing may use it there any
/// more; the memory itself is the caller's again.
pub fn unmap_upper(va: usize, len: usize) -> Result<(), paging::MapError> {
    let mut space = UPPER_SPACE.lock();
    let space = space.as_mut().expect("mmu::init_upper not called");
    let start = va.checked_sub(UPPER).ok_or(paging::MapError::OutOfRange)?;
    space.unmap(start, len, &mut CpuTlb { base: UPPER })
}

/// Whether the kernel could write to `va` now, as the MMU sees it.
pub fn is_writable(va: usize) -> bool {
    // SAFETY: only asks the MMU to translate the address.
    unsafe { asm!("at s1e1w, {}", "isb", in(reg) va, options(nostack)) };
    // PAR_EL1.F: the translation failed.
    read_sysreg!(par_el1) & 1 == 0
}

/// TLB maintenance, on every core, for an [`AddressSpace`] whose addresses
/// are from `base` on.
struct CpuTlb {
    base: usize,
}

/// The bits of `tlbi`'s operand that hold the page's address; those above
/// have other meanings, and an address in the upper half would set them.
const TLBI_PAGE: u64 = (1 << 44) - 1;

impl Tlb for CpuTlb {
    fn invalidate(&mut self, va: usize) {
        // SAFETY: drops TLB entries only; the barriers order it after the
        // descriptor write and before anything that follows.
        unsafe {
            asm!(
                "dsb ishst",
                "tlbi vaae1is, {page}",
                "dsb ish",
                "isb",
                page = in(reg) ((self.base + va) >> 12) as u64 & TLBI_PAGE,
                options(nostack),
            )
        };
    }

    unsafe fn replace(&mut self, entry: *mut u64, desc: u64, va: usize) {
        // One block of assembly, so that nothing touches the stack (which
        // may be a fiber's, in the memory unmapped meanwhile) between the
        // break and the make. It runs from the kernel image, with the
        // other cores stopped and this one taking no interrupts (see
        // `protect`).
        // SAFETY: the caller promises `entry` is a live descriptor outside
        // the memory it maps; the barriers are those of `invalidate`.
        unsafe {
            asm!(
                "str xzr, [{entry}]",
                "dsb ishst",
                "tlbi vaae1is, {page}",
                "dsb ish",
                "isb",
                "str {desc}, [{entry}]",
                "dsb ishst",
                "tlbi vaae1is, {page}",
                "dsb ish",
                "isb",
                entry = in(reg) entry,
                desc = in(reg) desc,
                page = in(reg) ((self.base + va) >> 12) as u64 & TLBI_PAGE,
                options(nostack),
            )
        };
    }

    fn table_written(&mut self, _pa: usize) {
        // The table walker reads through the caches (TCR_EL1 says so), so
        // the writes only have to be complete before the table is linked.
        // SAFETY: a barrier only.
        unsafe { asm!("dsb ishst", options(nostack)) };
    }
}

/// Change the permissions of `range`, which must be page aligned and in
/// RAM, then run `then`. Meanwhile the other cores stand still, and this one
/// takes no interrupts: splitting a block unmaps it for a moment, and nobody
/// must find their data gone.
/// On an error, the part of `range` before the address it gives changed.
fn protect(
    range: Range<usize>,
    perms: Permissions,
    then: impl FnOnce(),
) -> Result<(), (usize, paging::MapError)> {
    // Waiting for this lock, a core takes interrupts, so it can be stopped.
    let mut space = SPACE.lock();
    let space = space.as_mut().expect("mmu::init not called");
    cores::with_others_stopped(|| {
        let result = space.protect_as_far_as_it_can(range.start, range.len(), perms, &mut CpuTlb { base: 0 });
        then();
        result
    })
}

/// Make `range` executable code: read-only and executable, with the
/// instruction caches seeing what was written there. `range` must be page
/// aligned, in the heap, and owned by the caller, who must not write to it
/// until [`make_data`]. On an error, the part of `range` before the address
/// it gives is code already.
pub fn make_executable(range: Range<usize>) -> Result<(), (usize, paging::MapError)> {
    if !(range.start | range.end).is_multiple_of(PAGE_SIZE) {
        return Err((range.start, paging::MapError::Unaligned));
    }
    // The code was written through the data cache: clean it to the point
    // of unification, where instruction fetches see it.
    for va in range.clone().step_by(dcache_line()) {
        // SAFETY: cleaning writes dirty lines back; memory is unchanged.
        unsafe { asm!("dc cvau, {}", in(reg) va, options(nostack)) };
    }
    // SAFETY: a barrier only.
    unsafe { asm!("dsb ish", options(nostack)) };
    protect(range, Permissions::CODE, || {
        // Drop stale instructions (this memory may have held other code), on
        // every core. This one fetches afresh from here on, and the others
        // do once they go on.
        // SAFETY: invalidating the instruction caches only costs refetches.
        unsafe { asm!("ic ialluis", "dsb ish", "isb", options(nostack)) };
    })
}

/// Make code from [`make_executable`] plain data again: read/write, never
/// executable. Nothing may run from it any more.
pub fn make_data(range: Range<usize>) -> Result<(), paging::MapError> {
    protect(range, Permissions::DATA, || {}).map_err(|(_, e)| e)
}
