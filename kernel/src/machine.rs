//! What machine the kernel is on, from the device tree the boot loader
//! hands it: RAM, what is already in it, and where the devices the kernel
//! drives itself have their registers. Nothing about QEMU's `virt` machine
//! or the Raspberry Pi 4 is built into the kernel; both describe
//! themselves here.

use crate::devicetree::{Cells, Node, Tree, cell, number};
use crate::ranges::Ranges;
use core::ops::Range;

const PAGE: usize = 4096;

/// How the firmware takes PSCI calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conduit {
    Hvc = 1,
    Smc = 2,
}

/// The PL011 UART of the serial console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uart {
    pub registers: Range<usize>,
    /// Its interrupt's ID at the GIC.
    pub intid: u32,
}

/// The GICv2 interrupt controller's two register windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gic {
    pub distributor: Range<usize>,
    pub cpu_interface: Range<usize>,
}

/// The power button: a pin of a PL061 GPIO controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowerButton {
    pub registers: Range<usize>,
    pub pin: u32,
}

/// A virtio-mmio transport: its registers and interrupt. QEMU's `virt`
/// machine has 32, most of them with no device behind them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtioSlot {
    pub registers: Range<usize>,
    /// Its interrupt's ID at the GIC.
    pub intid: u32,
}

/// A Raspberry Pi 4's PCI Express host bridge. Its USB controller is behind
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pcie {
    pub registers: Range<usize>,
    /// The CPU's addresses that lead to PCI's memory space.
    pub window: Range<usize>,
    /// The address in PCI's memory space where `window` starts.
    pub window_target: usize,
    /// The ID at the GIC of the interrupt that devices raise with INTA.
    pub intid: u32,
}

/// The Raspberry Pi 4's Ethernet controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ethernet {
    pub registers: Range<usize>,
    /// Its interrupt's ID at the GIC.
    pub intid: u32,
    /// The board's MAC address, which its firmware puts in the tree.
    pub mac: Option<[u8; 6]>,
}

/// The controller of a Raspberry Pi 4's SD card slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdController {
    pub registers: Range<usize>,
    /// Its interrupt's ID at the GIC.
    pub intid: u32,
}

impl Pcie {
    /// Where the USB controller's registers can be: the window's first
    /// MiB, where the kernel puts them. They take less.
    pub fn usb_registers(&self) -> Range<usize> {
        self.window.start..self.window.end.min(self.window.start + (1 << 20))
    }
}

pub struct Machine {
    /// RAM, in whole pages, without what nothing may map (`no-map`,
    /// and the page at address 0).
    pub ram: Ranges<16>,
    /// The parts of RAM that are taken: the device tree, the boot image, and
    /// what the firmware reserved. Not the kernel, which knows where it is.
    pub reserved: Ranges<32>,
    /// Where the device tree blob sits.
    pub dtb: Range<usize>,
    /// The boot image the boot loader loaded next to the kernel (the initrd).
    pub initrd: Option<Range<usize>>,
    /// The kernel command line (`-append` in QEMU).
    pub bootargs: &'static str,
    /// How to make PSCI calls, if the firmware (QEMU) supports them.
    pub psci: Option<Conduit>,
    pub uart: Option<Uart>,
    pub gic: Option<Gic>,
    /// The PL031 real-time clock's registers, if there is one.
    pub rtc: Option<Range<usize>>,
    pub power_button: Option<PowerButton>,
    /// The registers of the mailbox to a Raspberry Pi's firmware.
    pub firmware_mailbox: Option<Range<usize>>,
    pub pcie: Option<Pcie>,
    pub ethernet: Option<Ethernet>,
    pub sd_controller: Option<SdController>,
    /// The registers of a Raspberry Pi 4's random number generator. (The tree
    /// does not say which interrupt it has.)
    pub rng: Option<Range<usize>>,
    /// The registers of a Raspberry Pi's power manager, which has a
    /// watchdog.
    pub power_manager: Option<Range<usize>>,
    /// Memory for the devices that do not see what is in the CPU's caches
    /// (`ethernet`, and those behind `pcie`), so it is mapped without caching. It is not in
    /// `ram`.
    pub uncached: Option<Range<usize>>,
    tree: Tree<'static>,
}

/// Read the device tree at `dtb_addr`.
///
/// # Safety
///
/// `dtb_addr` must be what the boot loader passed as the device tree's
/// address, and that memory must stay as it is forever.
pub unsafe fn tree(dtb_addr: usize) -> Tree<'static> {
    assert!(
        dtb_addr != 0 && dtb_addr.is_multiple_of(8),
        "boot loader passed no device tree"
    );
    // SAFETY: the boot protocol puts the device tree's address in x0;
    // it is RAM, readable with the MMU off, and 8-byte aligned.
    let header = unsafe { (dtb_addr as *const [u8; 8]).read() };
    let len = Tree::size(&header).unwrap_or_else(|| panic!("no device tree at {dtb_addr:#x}"));
    // SAFETY: the header says the tree is this long, and the caller keeps
    // this memory as it is, so the 'static borrow holds.
    let blob = unsafe { core::slice::from_raw_parts(dtb_addr as *const u8, len) };
    Tree::new(blob).expect("invalid device tree")
}

impl Machine {
    /// What `tree`, the device tree at `dtb_addr`, says.
    pub fn new(tree: Tree<'static>, dtb_addr: usize) -> Machine {
        let dtb = dtb_addr..dtb_addr + tree.total_size();

        let chosen = tree.find("/chosen");
        let chosen_addr = |name| chosen?.property(name)?.as_number();
        let initrd = match (chosen_addr("linux,initrd-start"), chosen_addr("linux,initrd-end")) {
            (Some(start), Some(end)) if start < end => Some(start..end),
            _ => None,
        };
        let bootargs = chosen
            .and_then(|node| node.property("bootargs")?.as_str())
            .unwrap_or("");

        let mut ram = ram(&tree);
        let mut reserved = Ranges::default();
        reserved.insert(dtb.clone());
        if let Some(initrd) = &initrd {
            reserved.insert(initrd.clone());
        }
        for (start, len) in tree.reservations() {
            reserved.insert(start..start.saturating_add(len));
        }
        // What has no `reg` is Linux's to place, such as its DMA pool.
        let children = tree.find("/reserved-memory").into_iter();
        for node in children.flat_map(|n| n.children()).filter(|n| n.enabled()) {
            for i in 0.. {
                let Some(region) = registers(&tree, node, i) else {
                    break;
                };
                if node.property("no-map").is_some() {
                    ram.remove(region.start & !(PAGE - 1)..region.end.next_multiple_of(PAGE));
                }
                reserved.insert(region);
            }
        }

        let psci = tree
            .find_compatible(&["arm,psci-1.0", "arm,psci-0.2"])
            .and_then(|node| match node.property("method")?.as_str()? {
                "hvc" => Some(Conduit::Hvc),
                "smc" => Some(Conduit::Smc),
                _ => None,
            });
        // GIC-400 is the Raspberry Pi's, the Cortex-A15's QEMU's.
        let gic = tree
            .find_compatible(&["arm,gic-400", "arm,cortex-a15-gic"])
            .and_then(|node| {
                Some(Gic {
                    distributor: registers(&tree, node, 0)?,
                    cpu_interface: registers(&tree, node, 1)?,
                })
            });
        let rtc = tree
            .find_compatible(&["arm,pl031"])
            .and_then(|node| registers(&tree, node, 0));

        Machine {
            ram,
            reserved,
            dtb,
            initrd,
            bootargs,
            psci,
            uart: uart(&tree),
            gic,
            rtc,
            power_button: power_button(&tree),
            firmware_mailbox: tree
                .find_compatible(&["brcm,bcm2835-mbox"])
                .and_then(|node| registers(&tree, node, 0)),
            pcie: pcie(&tree),
            ethernet: ethernet(&tree),
            sd_controller: tree.find_compatible(&["brcm,bcm2711-emmc2"]).and_then(|node| {
                Some(SdController {
                    registers: registers(&tree, node, 0)?,
                    intid: gic_intid(node)?,
                })
            }),
            rng: tree
                .find_compatible(&["brcm,bcm2711-rng200"])
                .and_then(|node| registers(&tree, node, 0)),
            power_manager: tree
                .find_compatible(&["brcm,bcm2835-pm-wdt"])
                .and_then(|node| registers(&tree, node, 0)),
            uncached: None,
            tree,
        }
    }

    /// Take `len` bytes out of RAM as [`Machine::uncached`], if there is a
    /// device that needs it. `len` is a power of two, and `kernel` is where
    /// the kernel is.
    pub fn set_uncached_apart(&mut self, kernel: Range<usize>, len: usize) {
        if self.pcie.is_none() && self.ethernet.is_none() {
            return;
        }
        let mut taken = self.reserved.clone();
        taken.insert(kernel);
        // The first there is: the devices reach no more than 3 GiB, and the
        // firmware 1.
        let memory = self
            .ram
            .find_free(&taken, len, len)
            .expect("no memory for devices");
        self.ram.remove(memory.clone());
        self.uncached = Some(memory);
    }

    /// The virtio-mmio transports (`virtio,mmio` nodes), in device tree
    /// order.
    pub fn virtio_slots(&self) -> impl Iterator<Item = VirtioSlot> + '_ {
        self.tree
            .nodes()
            .filter(|node| node.is("virtio,mmio") && node.enabled())
            .filter_map(|node| {
                Some(VirtioSlot {
                    registers: registers(&self.tree, node, 0)?,
                    intid: gic_intid(node)?,
                })
            })
    }

    /// The memory to map for the registers of every device above, in whole
    /// blocks of `granule` bytes.
    pub fn device_memory(&self, granule: usize) -> Ranges<16> {
        let gic = self
            .gic
            .iter()
            .flat_map(|g| [g.distributor.clone(), g.cpu_interface.clone()]);
        let mut memory = Ranges::default();
        for registers in gic
            .chain(self.uart.iter().map(|u| u.registers.clone()))
            .chain(self.rtc.clone())
            .chain(self.firmware_mailbox.clone())
            .chain(self.pcie.iter().map(|p| p.registers.clone()))
            .chain(self.pcie.iter().map(Pcie::usb_registers))
            .chain(self.ethernet.iter().map(|e| e.registers.clone()))
            .chain(self.sd_controller.iter().map(|c| c.registers.clone()))
            .chain(self.rng.clone())
            .chain(self.power_manager.clone())
            .chain(self.power_button.iter().map(|b| b.registers.clone()))
            .chain(self.virtio_slots().map(|s| s.registers))
        {
            memory.insert(registers.start & !(granule - 1)..registers.end.next_multiple_of(granule));
        }
        memory
    }
}

/// RAM: every `memory` node's regions. There can be several of both, in any
/// order.
fn ram(tree: &Tree<'static>) -> Ranges<16> {
    let mut ram = Ranges::default();
    let root = tree.root().expect("device tree has no root");
    for node in root.children() {
        let device_type = node.property("device_type").and_then(|p| p.as_str());
        if device_type != Some("memory") || !node.enabled() {
            continue;
        }
        for i in 0.. {
            let Some(region) = registers(tree, node, i) else {
                break;
            };
            ram.insert(region.start.next_multiple_of(PAGE)..region.end & !(PAGE - 1));
        }
    }
    // Nothing may use address 0, so that a null pointer always faults.
    ram.remove(0..PAGE);
    assert!(!ram.as_slice().is_empty(), "device tree has no memory");
    ram
}

/// The serial console: the UART `/chosen` names in `stdout-path`, if it is a
/// PL011, else the first PL011 in use.
pub fn uart(tree: &Tree<'static>) -> Option<Uart> {
    let is_pl011 = |node: &Node| node.is("arm,pl011") && node.enabled();
    let stdout = || {
        let path = tree.find("/chosen")?.property("stdout-path")?.as_str()?;
        // Options, such as the speed, come after a colon.
        let path = path.split(':').next()?;
        // `find` looks up aliases too.
        tree.find(path)
    };
    let node = stdout()
        .filter(is_pl011)
        .or_else(|| tree.nodes().find(is_pl011))?;
    Some(Uart {
        registers: registers(tree, node, 0)?,
        intid: gic_intid(node)?,
    })
}

/// Linux's code for the power key (KEY_POWER), in `gpio-keys` nodes.
const KEY_POWER: usize = 116;

/// The power button: a `gpio-keys` key with the power key's code, on a
/// PL061 GPIO controller (`gpios = <&controller pin flags>`), as QEMU's
/// `virt` machine has when it boots without firmware.
fn power_button(tree: &Tree<'static>) -> Option<PowerButton> {
    let keys = tree.find_compatible(&["gpio-keys"])?;
    keys.children().find_map(|key| {
        if key.property("linux,code")?.as_number()? != KEY_POWER {
            return None;
        }
        let gpios = key.property("gpios")?.value;
        let controller = tree.find_phandle(cell(gpios, 0)?)?;
        if !controller.is("arm,pl061") {
            return None;
        }
        Some(PowerButton {
            registers: registers(tree, controller, 0)?,
            pin: cell(gpios, 1)?,
        })
    })
}

/// The host bridge, with the first window in its `ranges` and the first
/// interrupt in its `interrupt-map`, INTA's.
fn pcie(tree: &Tree<'static>) -> Option<Pcie> {
    let node = tree.find_compatible(&["brcm,bcm2711-pcie"])?;
    // An address in PCI's space takes 3 cells: what kind it is, and 64 bits.
    // The parent's takes as many as it says, and the size 2.
    let ranges = node.property("ranges")?.value;
    let parent_cells = ranges.len() / 4 - 5;
    let window = number(ranges, 3, parent_cells)?;
    let len = number(ranges, 3 + parent_cells, 2)?;
    // PCI's address, the pin, the controller, and the interrupt there.
    let map = node.property("interrupt-map")?.value;
    let intid = (cell(map, 5)? == 0).then_some(32 + cell(map, 6)?)?;
    Some(Pcie {
        registers: registers(tree, node, 0)?,
        window: window..window.checked_add(len)?,
        window_target: number(ranges, 1, 2)?,
        intid,
    })
}

fn ethernet(tree: &Tree<'static>) -> Option<Ethernet> {
    let node = tree.find_compatible(&["brcm,bcm2711-genet-v5"])?;
    let mac = node.property("local-mac-address");
    Some(Ethernet {
        registers: registers(tree, node, 0)?,
        intid: gic_intid(node)?,
        // All zeros until the firmware fills it in.
        mac: mac.and_then(|p| p.value.try_into().ok()).filter(|m| *m != [0; 6]),
    })
}

/// The GIC interrupt ID in `node`'s `interrupts`, of three cells: type (0
/// shared, 1 per-core), number, flags.
fn gic_intid(node: Node) -> Option<u32> {
    let cells = node.property("interrupts")?.value;
    match cell(cells, 0)? {
        0 => Some(32 + cell(cells, 1)?),
        1 => Some(16 + cell(cells, 1)?),
        _ => None,
    }
}

/// Where the CPU finds the registers (or memory) in entry `index` of
/// `node`'s `reg`. That is an address on the bus the node is on, and each
/// bus on the way up to the root says in its `ranges` where its parent has
/// it: on a Raspberry Pi 4, 0x7e20_1000 is at 0xfe20_1000.
///
/// `None` if there is no such entry, or the CPU cannot reach it.
fn registers(tree: &Tree, node: Node, index: usize) -> Option<Range<usize>> {
    let (start, len) = locate(tree.root()?, None, node, index)??;
    Some(start..start.checked_add(len)?)
}

/// Look for `node` below `bus`, and return entry `index` of its `reg` (address
/// and length) as `bus`'s parent addresses it. The outer `None` is for no such
/// node here, the inner one for no such address. `parent` is how `bus`'s
/// parent writes addresses; the root has none, and its addresses are the
/// CPU's.
fn locate(bus: Node, parent: Option<Cells>, node: Node, index: usize) -> Option<Option<(usize, usize)>> {
    let cells = bus.cells();
    let found = bus.children().find_map(|child| {
        if child == node {
            return Some(child.property("reg").and_then(|reg| {
                let entry = index * (cells.address + cells.size);
                let address = number(reg.value, entry, cells.address)?;
                Some((address, number(reg.value, entry + cells.address, cells.size)?))
            }));
        }
        locate(child, Some(cells), node, index)
    })?;
    Some(found.and_then(|(address, len)| {
        let Some(parent) = parent else {
            return Some((address, len));
        };
        Some((to_parent(bus, cells, parent, address, len)?, len))
    }))
}

/// What `bus`'s parent calls the `len` bytes at `address` on `bus`.
fn to_parent(bus: Node, cells: Cells, parent: Cells, address: usize, len: usize) -> Option<usize> {
    // Without `ranges` there is no way through; an empty one changes nothing.
    let ranges = bus.property("ranges")?.value;
    if ranges.is_empty() {
        return Some(address);
    }
    let entry = cells.address + parent.address + cells.size;
    (0..ranges.len() / (4 * entry)).find_map(|i| {
        let at = i * entry;
        let child_base = number(ranges, at, cells.address)?;
        let parent_base = number(ranges, at + cells.address, parent.address)?;
        let size = number(ranges, at + cells.address + parent.address, cells.size)?;
        let offset = address.checked_sub(child_base)?;
        (offset.checked_add(len)? <= size).then_some(parent_base.checked_add(offset)?)
    })
}

#[cfg(test)]
// Sets of one range are what these tests compare with.
#[expect(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;
    use crate::devicetree::tests::Writer;
    use std::boxed::Box;
    use std::sync::Mutex;
    use std::vec::Vec;

    fn machine(tree: Writer) -> Machine {
        // The real one stays in memory forever, and so does this one. Kept
        // in a static, so that Miri does not call it a leak.
        static BLOBS: Mutex<Vec<&'static [u8]>> = Mutex::new(Vec::new());
        let blob: &'static [u8] = Box::leak(tree.finish().into_boxed_slice());
        BLOBS.lock().unwrap().push(blob);
        Machine::new(Tree::new(blob).unwrap(), 0x0800_0000)
    }

    /// The parts of a Raspberry Pi 4's tree the kernel reads, as its
    /// firmware completes it for a board with 2 GiB.
    fn raspberry_pi_4(stdout: &str) -> Machine {
        let mut tree = Writer::default();
        tree.reservations.push((0, 0x1000));
        tree.node("", |t| {
            t.cells("#address-cells", &[2]).cells("#size-cells", &[1]);
            t.node("aliases", |t| {
                t.text("serial0", "/soc/serial@7e201000");
                t.text("serial1", "/soc/serial@7e215040");
                t.text("serial2", "/soc/serial@7e201400");
            });
            t.node("chosen", |t| {
                t.text("stdout-path", stdout).text("bootargs", "a=1 b");
                t.cells("linux,initrd-start", &[0x1000_0000]);
                t.cells("linux,initrd-end", &[0x1200_0000]);
            });
            t.node("reserved-memory", |t| {
                t.cells("#address-cells", &[2]).cells("#size-cells", &[1]);
                t.prop("ranges", &[]);
                t.node("linux,cma", |t| {
                    t.cells("size", &[0x400_0000]);
                });
                t.node("nvram@0", |t| {
                    t.cells("reg", &[0, 0, 0]).text("status", "disabled");
                });
                t.node("secure@3000000", |t| {
                    t.cells("reg", &[0, 0x300_0800, 0x1000]).prop("no-map", &[]);
                });
            });
            t.node("soc", |t| {
                t.cells("#address-cells", &[1]).cells("#size-cells", &[1]);
                t.cells(
                    "ranges",
                    &[
                        0x7e00_0000,
                        0,
                        0xfe00_0000,
                        0x180_0000,
                        0x7c00_0000,
                        0,
                        0xfc00_0000,
                        0x200_0000,
                        0x4000_0000,
                        0,
                        0xff80_0000,
                        0x80_0000,
                    ],
                );
                t.node("mailbox@7e00b880", |t| {
                    t.text("compatible", "brcm,bcm2835-mbox");
                    t.cells("reg", &[0x7e00_b880, 0x40]);
                });
                t.node("serial@7e215040", |t| {
                    t.text("compatible", "brcm,bcm2835-aux-uart");
                    t.cells("reg", &[0x7e21_5040, 0x40]);
                    t.cells("interrupts", &[0, 93, 4]);
                });
                t.node("serial@7e201400", |t| {
                    t.text("compatible", "arm,pl011").text("status", "disabled");
                    t.cells("reg", &[0x7e20_1400, 0x200]);
                    t.cells("interrupts", &[0, 121, 4]);
                });
                t.node("serial@7e201000", |t| {
                    t.text("compatible", "arm,pl011-axi\0arm,pl011\0arm,primecell");
                    t.cells("reg", &[0x7e20_1000, 0x200]);
                    t.cells("interrupts", &[0, 121, 4]).text("status", "okay");
                });
                t.node("watchdog@7e100000", |t| {
                    t.text("compatible", "brcm,bcm2711-pm\0brcm,bcm2835-pm-wdt");
                    t.cells("reg", &[0x7e10_0000, 0x114, 0x7e00_a000, 0x24]);
                });
                t.node("rng@7e104000", |t| {
                    t.text("compatible", "brcm,bcm2711-rng200");
                    t.cells("reg", &[0x7e10_4000, 0x28]);
                });
                t.node("interrupt-controller@40041000", |t| {
                    t.text("compatible", "arm,gic-400");
                    t.cells("reg", &[0x4004_1000, 0x1000, 0x4004_2000, 0x2000]);
                });
            });
            t.node("emmc2bus", |t| {
                t.cells("#address-cells", &[2]).cells("#size-cells", &[1]);
                t.cells("ranges", &[0, 0x7e00_0000, 0, 0xfe00_0000, 0x180_0000]);
                t.node("mmc@7e340000", |t| {
                    t.text("compatible", "brcm,bcm2711-emmc2");
                    t.cells("reg", &[0, 0x7e34_0000, 0x100]);
                    t.cells("interrupts", &[0, 126, 4]);
                });
            });
            t.node("scb", |t| {
                t.cells("#address-cells", &[2]).cells("#size-cells", &[2]);
                t.cells("ranges", &[0, 0x7c00_0000, 0, 0xfc00_0000, 0, 0x380_0000]);
                t.node("pcie@7d500000", |t| {
                    t.text("compatible", "brcm,bcm2711-pcie");
                    t.cells("reg", &[0, 0x7d50_0000, 0, 0x9310]);
                    t.cells("ranges", &[0x200_0000, 0, 0xc000_0000, 6, 0, 0, 0x4000_0000]);
                    t.cells(
                        "interrupt-map",
                        &[0, 0, 0, 1, 1, 0, 143, 4, 0, 0, 0, 2, 1, 0, 144, 4],
                    );
                });
                t.node("ethernet@7d580000", |t| {
                    t.text("compatible", "brcm,bcm2711-genet-v5");
                    t.cells("reg", &[0, 0x7d58_0000, 0, 0x1_0000]);
                    t.cells("interrupts", &[0, 157, 4, 0, 158, 4]);
                    t.prop("local-mac-address", &[0xdc, 0xa6, 0x32, 1, 2, 3]);
                });
            });
            // One node with two regions, the upper one first.
            t.node("memory@0", |t| {
                t.text("device_type", "memory");
                t.cells("reg", &[0, 0x4000_0000, 0x4000_0000, 0, 0, 0x3b40_0000]);
            });
        });
        machine(tree)
    }

    #[test]
    fn reads_a_raspberry_pi_4() {
        let machine = raspberry_pi_4("serial0:115200n8");
        assert_eq!(
            machine.ram.as_slice(),
            [
                0x1000..0x300_0000,
                0x300_2000..0x3b40_0000,
                0x4000_0000..0x8000_0000
            ]
        );
        assert_eq!(machine.dtb.start, 0x0800_0000);
        assert_eq!(
            machine.reserved.as_slice(),
            [
                0..0x1000,
                0x300_0800..0x300_1800,
                machine.dtb.clone(),
                0x1000_0000..0x1200_0000,
            ]
        );
        assert_eq!(machine.initrd, Some(0x1000_0000..0x1200_0000));
        assert_eq!(machine.bootargs, "a=1 b");
        assert_eq!(
            machine.uart,
            Some(Uart {
                registers: 0xfe20_1000..0xfe20_1200,
                intid: 153,
            })
        );
        assert_eq!(
            machine.gic,
            Some(Gic {
                distributor: 0xff84_1000..0xff84_2000,
                cpu_interface: 0xff84_2000..0xff84_4000,
            })
        );
        assert_eq!((machine.psci, machine.rtc.clone()), (None, None));
        assert_eq!(machine.power_button, None);
        assert_eq!(machine.firmware_mailbox, Some(0xfe00_b880..0xfe00_b8c0));
        assert_eq!(
            machine.ethernet,
            Some(Ethernet {
                registers: 0xfd58_0000..0xfd59_0000,
                intid: 189,
                mac: Some([0xdc, 0xa6, 0x32, 1, 2, 3]),
            })
        );
        assert_eq!(
            machine.sd_controller,
            Some(SdController {
                registers: 0xfe34_0000..0xfe34_0100,
                intid: 158,
            })
        );
        assert_eq!(machine.rng, Some(0xfe10_4000..0xfe10_4028));
        assert_eq!(machine.power_manager, Some(0xfe10_0000..0xfe10_0114));
        assert_eq!(machine.virtio_slots().count(), 0);
        assert_eq!(
            machine.device_memory(0x20_0000).as_slice(),
            [
                0xfd40_0000..0xfd60_0000,
                0xfe00_0000..0xfe40_0000,
                0xff80_0000..0xffa0_0000,
                0x6_0000_0000..0x6_0020_0000
            ]
        );
    }

    #[test]
    fn finds_the_way_to_the_usb_controller() {
        let mut machine = raspberry_pi_4("serial0");
        assert_eq!(
            machine.pcie,
            Some(Pcie {
                registers: 0xfd50_0000..0xfd50_9310,
                window: 0x6_0000_0000..0x6_4000_0000,
                window_target: 0xc000_0000,
                intid: 175,
            })
        );
        machine.set_uncached_apart(0x20_0000..0x50_0000, 0x20_0000);
        assert_eq!(machine.uncached, Some(0x60_0000..0x80_0000));
        assert_eq!(
            machine.ram.as_slice()[..2],
            [0x1000..0x60_0000, 0x80_0000..0x300_0000]
        );
    }

    #[test]
    fn the_console_is_a_pl011_in_use() {
        let registers = Some(0xfe20_1000..0xfe20_1200);
        // The mini UART, one that is off, one that is not there.
        for stdout in ["serial1:115200n8", "/soc/serial@7e201400", "serial9"] {
            let uart = raspberry_pi_4(stdout).uart;
            assert_eq!(uart.map(|u| u.registers), registers, "{stdout}");
        }
    }

    #[test]
    fn reads_qemus_virt_machine() {
        let mut tree = Writer::default();
        tree.node("", |t| {
            t.cells("#address-cells", &[2]).cells("#size-cells", &[2]);
            t.node("psci", |t| {
                t.text("compatible", "arm,psci-1.0\0arm,psci-0.2\0arm,psci");
                t.text("method", "hvc");
            });
            t.node("memory@40000000", |t| {
                t.text("device_type", "memory");
                t.cells("reg", &[0, 0x4000_0000, 0, 0x4000_0000]);
            });
            t.node("intc@8000000", |t| {
                t.text("compatible", "arm,cortex-a15-gic");
                t.cells("reg", &[0, 0x800_0000, 0, 0x1_0000, 0, 0x801_0000, 0, 0x1_0000]);
            });
            t.node("pl061@9030000", |t| {
                t.text("compatible", "arm,pl061\0arm,primecell");
                t.cells("reg", &[0, 0x903_0000, 0, 0x1000]);
                t.cells("phandle", &[0x8003]);
            });
            t.node("gpio-keys", |t| {
                t.text("compatible", "gpio-keys");
                t.node("poweroff", |t| {
                    t.cells("gpios", &[0x8003, 3, 0]).cells("linux,code", &[116]);
                });
            });
            t.node("pl031@9010000", |t| {
                t.text("compatible", "arm,pl031\0arm,primecell");
                t.cells("reg", &[0, 0x901_0000, 0, 0x1000]);
            });
            t.node("pl011@9000000", |t| {
                t.text("compatible", "arm,pl011\0arm,primecell");
                t.cells("reg", &[0, 0x900_0000, 0, 0x1000]);
                t.cells("interrupts", &[0, 1, 4]);
            });
            for i in 0..2 {
                t.node(["virtio_mmio@a000000", "virtio_mmio@a000200"][i as usize], |t| {
                    t.text("compatible", "virtio,mmio");
                    t.cells("reg", &[0, 0xa00_0000 + 0x200 * i, 0, 0x200]);
                    t.cells("interrupts", &[0, 16 + i, 1]);
                });
            }
        });
        let machine = machine(tree);
        assert_eq!(machine.ram.as_slice(), [0x4000_0000..0x8000_0000]);
        assert_eq!((machine.initrd.clone(), machine.bootargs), (None, ""));
        assert_eq!(machine.psci, Some(Conduit::Hvc));
        assert_eq!(
            machine.uart,
            Some(Uart {
                registers: 0x900_0000..0x900_1000,
                intid: 33,
            })
        );
        assert_eq!(machine.rtc, Some(0x901_0000..0x901_1000));
        assert_eq!(
            machine.power_button,
            Some(PowerButton {
                registers: 0x903_0000..0x903_1000,
                pin: 3,
            })
        );
        let slots: Vec<VirtioSlot> = machine.virtio_slots().collect();
        assert_eq!(slots.len(), 2);
        assert_eq!(
            slots[1],
            VirtioSlot {
                registers: 0xa00_0200..0xa00_0400,
                intid: 49,
            }
        );
        assert_eq!(
            machine.device_memory(0x20_0000).as_slice(),
            [
                0x800_0000..0x820_0000,
                0x900_0000..0x920_0000,
                0xa00_0000..0xa20_0000
            ]
        );
    }
}
