//! Turning on the MMU with an identity map.
//!
//! Virtual addresses equal physical ones, so nothing moves when the MMU comes
//! on. What the MMU buys us now:
//!
//! - RAM becomes normal, cacheable memory. With the MMU off every access is
//!   treated as device memory, which is slow on real hardware and faults on
//!   unaligned accesses, which Wasmtime and its Pulley interpreter make.
//! - W^X for the kernel: code is read-only, everything else non-executable.
//! - An unmapped guard page below the boot stack.
//!
//! Guard pages around WebAssembly linear memories come later, with native
//! code: Pulley checks every memory access explicitly.

use crate::arch::read_sysreg;
use crate::dtb::Machine;
use crate::frame::{self, FRAME_SIZE};
use core::arch::asm;
use squire_kernel::paging::{self, AddressSpace, MAIR, Permissions, Table, TableAllocator, VA_BITS};

unsafe extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __stack_guard: u8;
    static __stack_bottom: u8;
    static __kernel_end: u8;
}

/// Translation tables come from the frame allocator and are reached through
/// the identity map (or directly, while the MMU is still off).
struct FrameTables;

// SAFETY: frames from the allocator are used by nothing else, and they are
// zeroed before being handed out.
unsafe impl TableAllocator for FrameTables {
    fn alloc_table(&mut self) -> Option<usize> {
        let pa = frame::alloc()?;
        // SAFETY: a fresh frame, identity mapped (or the MMU is off).
        unsafe { (pa as *mut Table).write(Table::empty()) };
        Some(pa)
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
/// Disable walks through TTBR1_EL1: there is no upper half.
const TCR_EPD1: u64 = 1 << 23;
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

/// Build the identity map and turn on the MMU and caches. Call once, early,
/// after the frame allocator is up.
pub fn init(machine: &Machine) {
    // SAFETY: only the addresses of these linker symbols are taken.
    let (kernel_start, text_end, rodata_start, rodata_end, data_start, guard, stack, kernel_end) = unsafe {
        (
            addr(&__kernel_start),
            addr(&__text_end),
            addr(&__rodata_start),
            addr(&__rodata_end),
            addr(&__data_start),
            addr(&__stack_guard),
            addr(&__stack_bottom),
            addr(&__kernel_end),
        )
    };
    let ram = machine.ram.start..machine.ram.end & !(FRAME_SIZE - 1);
    assert!(ram.start.is_multiple_of(FRAME_SIZE) && kernel_start >= ram.start && kernel_end <= ram.end);

    let mut space = AddressSpace::new(FrameTables).expect("no memory for translation tables");
    let regions = [
        // QEMU's `virt` machine has all its devices below RAM.
        (0, ram.start, Permissions::DEVICE),
        (ram.start, kernel_start, Permissions::DATA),
        (kernel_start, text_end, Permissions::CODE),
        (rodata_start, rodata_end, Permissions::READ_ONLY),
        (data_start, guard, Permissions::DATA),
        // The stack guard page stays unmapped.
        (stack, kernel_end, Permissions::DATA),
        (kernel_end, ram.end, Permissions::DATA),
    ];
    for (start, end, perms) in regions {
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
        | TCR_EPD1
        | (ips << TCR_IPS_SHIFT);

    // SAFETY: the tables identity map all of RAM, including this code, its
    // stack and its data, with the permissions they need, and the devices
    // the kernel uses, so execution carries on unchanged once the MMU is on.
    unsafe {
        asm!(
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {ttbr0}",
            // Make the table writes visible to the table walker and drop any
            // stale TLB entries before turning translation on.
            "dsb ish",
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
    println!(
        "mmu: on, {} MiB of RAM identity mapped, kernel code read-only, {} KiB pages",
        (ram.end - ram.start) >> 20,
        paging::PAGE_SIZE >> 10
    );
}
