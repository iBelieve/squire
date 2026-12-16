//! Find what we need from the device tree QEMU hands us.

use core::ops::Range;
use fdt::Fdt;

use crate::psci::Conduit;

/// QEMU puts the device tree at the start of RAM when booting an ELF kernel.
const QEMU_VIRT_DTB: usize = 0x4000_0000;
const FDT_MAGIC: u32 = 0xd00d_feed;

pub struct Machine {
    /// The first RAM region.
    pub ram: Range<usize>,
    /// Where the device tree blob sits, so it is not handed out as free memory.
    pub dtb: Range<usize>,
    /// The kernel command line (`-append` in QEMU).
    pub bootargs: &'static str,
    /// How to make PSCI calls, if the firmware (QEMU) supports them.
    pub psci: Option<Conduit>,
}

impl Machine {
    pub fn probe(boot_arg: usize) -> Machine {
        let dtb_addr = [boot_arg, QEMU_VIRT_DTB]
            .into_iter()
            .find(|&addr| {
                // SAFETY: both candidates are RAM addresses (QEMU passes the
                // DTB's, the other is the start of RAM), readable with the MMU off.
                addr != 0 && unsafe { looks_like_fdt(addr) }
            })
            .expect("no device tree found");

        // SAFETY: the magic matched, and the frame allocator keeps this
        // memory reserved forever, so the 'static borrow holds.
        let fdt = unsafe { Fdt::from_ptr(dtb_addr as *const u8) }.expect("invalid device tree");
        let region = fdt.memory().regions().next().expect("device tree has no memory");
        let ram_start = region.starting_address as usize;
        let ram_size = region.size.expect("memory region has no size");

        let psci = fdt
            .find_compatible(&["arm,psci-1.0", "arm,psci-0.2"])
            .and_then(|node| node.property("method"))
            .and_then(|method| method.as_str())
            .and_then(|method| match method {
                "hvc" => Some(Conduit::Hvc),
                "smc" => Some(Conduit::Smc),
                _ => None,
            });

        Machine {
            ram: ram_start..ram_start + ram_size,
            dtb: dtb_addr..dtb_addr + fdt.total_size(),
            bootargs: fdt.chosen().bootargs().unwrap_or(""),
            psci,
        }
    }
}

/// # Safety
///
/// `addr` must be readable and 4-byte aligned.
unsafe fn looks_like_fdt(addr: usize) -> bool {
    // SAFETY: guaranteed by the caller.
    let magic = unsafe { (addr as *const u32).read_volatile() };
    u32::from_be(magic) == FDT_MAGIC
}
