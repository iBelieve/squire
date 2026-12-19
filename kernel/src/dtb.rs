//! Find what we need from the device tree QEMU hands us.

use core::ops::Range;
use fdt::Fdt;

use crate::psci::Conduit;

const FDT_MAGIC: u32 = 0xd00d_feed;

pub struct Machine {
    /// The first RAM region.
    pub ram: Range<usize>,
    /// Where the device tree blob sits, so it is not handed out as free memory.
    pub dtb: Range<usize>,
    /// The boot image the boot loader loaded next to the kernel (the initrd).
    pub initrd: Option<Range<usize>>,
    /// The kernel command line (`-append` in QEMU).
    pub bootargs: &'static str,
    /// How to make PSCI calls, if the firmware (QEMU) supports them.
    pub psci: Option<Conduit>,
    /// Where the PL031 real-time clock's registers are, if there is one.
    pub rtc: Option<usize>,
    /// The power button, if there is one: the PL061 GPIO controller's
    /// registers and the button's pin on it.
    pub power_button: Option<(usize, u32)>,
    fdt: Fdt<'static>,
}

/// A virtio-mmio transport, from the device tree: its register window and
/// interrupt. QEMU's `virt` machine has 32, most of them with no device
/// behind them.
pub struct VirtioSlot {
    pub base: usize,
    pub size: usize,
    /// Its interrupt's ID at the GIC.
    pub intid: u32,
}

impl Machine {
    pub fn probe(dtb_addr: usize) -> Machine {
        assert!(
            dtb_addr != 0 && dtb_addr.is_multiple_of(8),
            "boot loader passed no device tree"
        );
        // SAFETY: the boot protocol puts the device tree's address in x0;
        // it is RAM, readable with the MMU off, and 8-byte aligned.
        let is_fdt = unsafe { looks_like_fdt(dtb_addr) };
        assert!(is_fdt, "no device tree at {dtb_addr:#x}");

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

        let rtc = fdt
            .find_compatible(&["arm,pl031"])
            .and_then(|node| node.reg()?.next())
            .map(|reg| reg.starting_address as usize);

        let power_button = power_button(&fdt);

        let chosen = fdt.find_node("/chosen");
        let chosen_addr = |name| {
            chosen
                .and_then(|node| node.property(name))
                .and_then(|prop| prop.as_usize())
        };
        let initrd = match (chosen_addr("linux,initrd-start"), chosen_addr("linux,initrd-end")) {
            (Some(start), Some(end)) if start < end => Some(start..end),
            _ => None,
        };

        Machine {
            ram: ram_start..ram_start + ram_size,
            dtb: dtb_addr..dtb_addr + fdt.total_size(),
            initrd,
            bootargs: fdt.chosen().bootargs().unwrap_or(""),
            psci,
            rtc,
            power_button,
            fdt,
        }
    }

    /// The virtio-mmio transports (`virtio,mmio` nodes), in device tree
    /// order.
    pub fn virtio_slots(&self) -> impl Iterator<Item = VirtioSlot> + '_ {
        self.fdt
            .all_nodes()
            .filter(|node| {
                node.compatible()
                    .is_some_and(|c| c.all().any(|c| c == "virtio,mmio"))
            })
            .filter_map(|node| {
                let reg = node.reg()?.next()?;
                Some(VirtioSlot {
                    base: reg.starting_address as usize,
                    size: reg.size?,
                    intid: gic_intid(node.property("interrupts")?.value)?,
                })
            })
    }
}

/// Linux's code for the power key (KEY_POWER), in `gpio-keys` nodes.
const KEY_POWER: usize = 116;

/// The power button: a `gpio-keys` key with the power key's code, on a
/// PL061 GPIO controller (`gpios = <&controller pin flags>`), as QEMU's
/// `virt` machine has when it boots without firmware.
fn power_button(fdt: &Fdt<'static>) -> Option<(usize, u32)> {
    let keys = fdt.find_compatible(&["gpio-keys"])?;
    keys.children().find_map(|key| {
        if key.property("linux,code")?.as_usize()? != KEY_POWER {
            return None;
        }
        let gpios = key.property("gpios")?.value;
        let cell = |i: usize| Some(u32::from_be_bytes(gpios.get(4 * i..4 * i + 4)?.try_into().ok()?));
        let controller = fdt.find_phandle(cell(0)?)?;
        if !controller.compatible()?.all().any(|c| c == "arm,pl061") {
            return None;
        }
        Some((controller.reg()?.next()?.starting_address as usize, cell(1)?))
    })
}

/// The GIC interrupt ID in an `interrupts` property of three cells: type
/// (0 shared, 1 per-core), number, flags.
fn gic_intid(cells: &[u8]) -> Option<u32> {
    let cell = |i: usize| Some(u32::from_be_bytes(cells.get(4 * i..4 * i + 4)?.try_into().ok()?));
    match cell(0)? {
        0 => Some(32 + cell(1)?),
        1 => Some(16 + cell(1)?),
        _ => None,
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
