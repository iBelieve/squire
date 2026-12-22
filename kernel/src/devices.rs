//! The devices that init can give drivers.
//!
//! The PL011 UART's input: the kernel keeps the UART's output and setup for
//! its own console (`uart.rs`), and a driver component gets the registers
//! it needs to read what is typed and echo it, and the UART's interrupt.
//! What it sends goes through the kernel's console, so the two take turns
//! line by line rather than byte by byte. `squire-runtime` checks every
//! register access against [`PL011_REGISTERS`]; this module only does the
//! volatile reads and writes, and routes the interrupt.
//!
//! And the virtio devices in the device tree, named by type: `virtio-rng`,
//! then `virtio-rng-2` and so on. Their drivers get no registers: the kernel
//! drives the transport and owns their queues (`squire-virtio`), with DMA
//! memory from the frame allocator ([`FrameDma`]).
//!
//! And on a Raspberry Pi 4, its USB controller, `usb` (`pcie.rs` finds it),
//! and its Ethernet port, `ethernet` (`network.rs`), which the kernel drives
//! too, and the registers of its random number generator, `rng`, and of its
//! SD card slot, `sd-card` (`sd_card.rs` turns it on).

use crate::uncached::UncachedDma;
use crate::{frame, gic, network, output, pcie, sd_card};
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use core::ptr::{NonNull, read_volatile, write_volatile};
use spin::Once;
use squire_kernel::machine::{Machine, Uart};
use squire_runtime::devices::{Device, DeviceIo, Interrupt, Kind, Register};
use squire_sched::Signal;
use squire_virtio::{Dma, Mmio, Region, transport};

// PL011 registers and bits a driver may use.
const DR: u32 = 0x00;
const FR: u32 = 0x18;
const IMSC: u32 = 0x38;
const ICR: u32 = 0x44;
/// Receive, receive timeout, and the four receive error interrupts.
const RX_INTERRUPTS: u32 = 1 << 4 | 1 << 6 | 0b1111 << 7;

/// What the UART's driver may touch: read a byte and send one, read the
/// flags, and mask and clear the receive interrupts.
/// Not the line setup (baud rate, format, enabling the UART), which the
/// kernel's console depends on, and not the transmit interrupt, which it
/// does not use.
static PL011_REGISTERS: [Register; 4] = [
    Register {
        offset: DR,
        read: true,
        write: 0xff,
    },
    Register {
        offset: FR,
        read: true,
        write: 0,
    },
    Register {
        offset: IMSC,
        read: true,
        write: RX_INTERRUPTS,
    },
    Register {
        offset: ICR,
        read: false,
        write: RX_INTERRUPTS,
    },
];

/// What the driver of the Raspberry Pi 4's random number generator may
/// touch: turn it on, and read how much it made and the numbers. Not its
/// reset, or the clock it cannot do without.
static RNG_REGISTERS: [Register; 5] = [
    Register {
        offset: 0x00, // control
        read: true,
        write: 0x1f_ffff,
    },
    Register {
        offset: 0x0c, // bits so far
        read: true,
        write: 0,
    },
    Register {
        offset: 0x10, // bits to throw away at the start
        read: false,
        write: u32::MAX,
    },
    Register {
        offset: 0x20, // the next word
        read: true,
        write: 0,
    },
    Register {
        offset: 0x24, // how many words wait
        read: true,
        write: 0,
    },
];

/// What the driver of the Raspberry Pi 4's SD card slot may touch, of the
/// registers of an SD host controller (SDHCI): send commands, move data
/// through the controller's buffer, and set its clock and power.
///
/// Not where the controller puts data in memory by itself, nor the bits that
/// make it do so: with those, the driver could read and write all of RAM. So
/// the registers at 0 and 0x58, bit 0 of the command, and bits 3 and 4 of the
/// control register are not here. Nor is the switch to 1.8 volts, which takes
/// more than this controller.
static SD_REGISTERS: [Register; 15] = [
    // How many blocks, and of what size.
    register(0x04, true, 0xffff_0fff),
    // The command's argument, the command, and the answer.
    register(0x08, true, u32::MAX),
    register(0x0c, true, 0x3ffb_003e),
    register(0x10, true, 0),
    register(0x14, true, 0),
    register(0x18, true, 0),
    register(0x1c, true, 0),
    // Data in and out.
    register(0x20, true, u32::MAX),
    // The state.
    register(0x24, true, 0),
    // Data lines, speed and power.
    register(0x28, true, 0x0f06),
    // Clocks, timeout and reset.
    register(0x2c, true, 0x070f_ffc5),
    // What happened, what to notice, and what raises the interrupt.
    register(0x30, true, 0x01ff_00ff),
    register(0x34, true, 0x01ff_00ff),
    register(0x38, true, 0x01ff_00ff),
    // What the controller can do.
    register(0x40, true, 0),
];

const fn register(offset: u32, read: bool, write: u32) -> Register {
    Register { offset, read, write }
}

/// Registers that a driver uses as they are, which start here.
struct PlainRegisters(usize);

impl DeviceIo for PlainRegisters {
    fn read32(&self, offset: u32) -> u32 {
        // SAFETY: `offset` is one of the registers on the device's list
        // (squire-runtime checks before calling), in its MMIO region.
        unsafe { read_volatile((self.0 + offset as usize) as *const u32) }
    }

    fn write32(&self, offset: u32, value: u32) {
        // SAFETY: as in `read32`, and `value` only has bits that the list
        // lets the driver write.
        unsafe { write_volatile((self.0 + offset as usize) as *mut u32, value) }
    }
}

/// The PL011 UART, whose registers start here.
struct Pl011(usize);

impl DeviceIo for Pl011 {
    fn read32(&self, offset: u32) -> u32 {
        // SAFETY: `offset` is one of PL011_REGISTERS (squire-runtime checks
        // before calling), so this is a PL011 register in its MMIO region.
        unsafe { read_volatile((self.0 + offset as usize) as *const u32) }
    }

    fn write32(&self, offset: u32, value: u32) {
        // Output goes through the kernel's console, which waits for room in
        // the FIFO and keeps the kernel's lines whole.
        if offset == DR {
            output::send_for_driver(terminal_safe(value as u8));
            return;
        }
        // SAFETY: as in `read32`, and `value` only has bits that
        // PL011_REGISTERS lets the driver write.
        unsafe { write_volatile((self.0 + offset as usize) as *mut u32, value) }
    }
}

/// A device's interrupt line at the GIC.
struct GicLine(u32);

impl Interrupt for GicLine {
    fn unmask(&self) {
        gic::enable(self.0);
    }

    fn mask(&self) {
        gic::disable(self.0);
    }
}

/// For a device whose interrupt is not used.
struct NoLine;

impl Interrupt for NoLine {
    fn unmask(&self) {}

    fn mask(&self) {}
}

/// `byte`, if the driver may send it to the terminal: printable ASCII and
/// what a line editor needs (CR, LF, backspace, tab). Anything else,
/// escape sequences above all, which could move the cursor over the
/// kernel's lines or change the terminal, becomes `?`. The driver can
/// still write whole lines of its own; labelling every line with who wrote
/// it is the trusted console's job, later.
fn terminal_safe(byte: u8) -> u8 {
    match byte {
        b' '..=b'~' | b'\r' | b'\n' | 0x08 | b'\t' => byte,
        _ => b'?',
    }
}

/// The serial console's UART, for its driver.
fn uart_device(uart: &Uart, signal: &'static Signal) -> &'static Device {
    Box::leak(Box::new(Device::new(
        "uart",
        &["dt:arm,pl011"],
        Kind::Registers {
            registers: &PL011_REGISTERS,
            io: Box::leak(Box::new(Pl011(uart.registers.start))),
        },
        Box::leak(Box::new(GicLine(uart.intid))),
        signal,
    )))
}

/// Every device, for init.
static DEVICES: Once<Vec<&'static Device>> = Once::new();

/// The devices' interrupts, and the signal each raises.
static IRQS: Once<Vec<(u32, &'static Signal)>> = Once::new();

/// Every device init can give a driver.
pub fn all() -> &'static [&'static Device] {
    DEVICES.get().map_or(&[], Vec::as_slice)
}

/// A virtio-mmio register window, identity mapped as device memory.
struct VirtioMmio {
    base: usize,
    size: usize,
}

impl VirtioMmio {
    fn at(&self, offset: usize, width: usize) -> usize {
        assert!(
            offset + width <= self.size && offset.is_multiple_of(width),
            "virtio register {offset:#x} is outside the device's window"
        );
        self.base + offset
    }
}

impl Mmio for VirtioMmio {
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: a register in the device's window (checked by `at`),
        // which the MMU maps as device memory.
        unsafe { read_volatile(self.at(offset, 4) as *const u32) }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: as in `read32`. Only the kernel's own virtio code
        // writes these registers.
        unsafe { write_volatile(self.at(offset, 4) as *mut u32, value) }
    }

    fn read16(&self, offset: usize) -> u16 {
        // SAFETY: as in `read32`.
        unsafe { read_volatile(self.at(offset, 2) as *const u16) }
    }

    fn read8(&self, offset: usize) -> u8 {
        // SAFETY: as in `read32`.
        unsafe { read_volatile(self.at(offset, 1) as *const u8) }
    }

    fn window(&self) -> usize {
        self.size
    }
}

/// DMA memory from the frame allocator: frames outside the heap, which
/// the identity map makes reachable at their physical address. QEMU's
/// virtio devices are cache coherent (`dma-coherent` in the device tree),
/// so no cache maintenance is needed.
struct FrameDma;

// SAFETY: frames from the allocator are owned by nobody else until freed,
// contiguous, page aligned, and identity mapped as normal memory, which
// the devices reach at the same address. They are zeroed here.
unsafe impl Dma for FrameDma {
    fn alloc(&self, pages: usize) -> Option<Region> {
        let phys = frame::alloc_contiguous(pages)?;
        let virt = NonNull::new(phys as *mut u8)?;
        // SAFETY: the frames were just allocated, for this alone.
        unsafe { virt.write_bytes(0, pages * frame::FRAME_SIZE) };
        Some(Region {
            phys: phys as u64,
            virt,
            pages,
        })
    }

    unsafe fn free(&self, region: Region) {
        frame::free(region.phys as usize, region.pages);
    }
}

/// Find the devices init can hand out: the UART, the virtio devices in the
/// device tree that a driver component may have (see
/// [`squire_virtio::driver_may_have`]), and a Raspberry Pi 4's own. Call once, with
/// the heap up.
pub fn init(machine: &Machine) {
    let mut devices: Vec<&'static Device> = Vec::new();
    let mut irqs: Vec<(u32, &'static Signal)> = Vec::new();
    if let Some(uart) = &machine.uart {
        let signal = Box::leak(Box::new(Signal::new()));
        devices.push(uart_device(uart, signal));
        irqs.push((uart.intid, signal));
    }
    for slot in machine.virtio_slots() {
        let (base, size) = (slot.registers.start, slot.registers.len());
        if size < transport::MIN_WINDOW {
            println!(
                "virtio: {:#x}: a register window of {:#x} bytes is too small",
                base, size
            );
            continue;
        }
        let io: &'static VirtioMmio = Box::leak(Box::new(VirtioMmio { base, size }));
        let device_type = match transport::probe(io) {
            Ok(device_type) => device_type,
            Err(transport::ProbeError::Empty) => continue,
            Err(e) => {
                println!("virtio: {:#x}: {e}", base);
                continue;
            }
        };
        let kind = squire_virtio::type_name(device_type);
        if !squire_virtio::driver_may_have(device_type) {
            println!(
                "virtio: {:#x}: a {} device (type {device_type}), which no driver may have yet",
                base,
                kind.unwrap_or("unknown")
            );
            continue;
        }
        let kind = kind.expect("drivers only get known types");
        let name = format!("virtio-{kind}");
        let same = devices.iter().filter(|d| is_numbered(d.name, &name)).count();
        let name = match same {
            0 => name,
            n => format!("{name}-{}", n + 1),
        };
        let signal: &'static Signal = Box::leak(Box::new(Signal::new()));
        let device: &'static Device = Box::leak(Box::new(Device::new(
            name.leak(),
            // Not its device tree entry's, which is the transport's: the
            // kernel drives that itself.
            Box::leak(Box::new([&*format!("virtio:{kind}").leak()])),
            Kind::Virtio { io, dma: &FrameDma },
            Box::leak(Box::new(GicLine(slot.intid))),
            signal,
        )));
        // Quiet until a driver starts it.
        transport::reset(io);
        println!("virtio: {} at {:#x}, interrupt {}", device.name, base, slot.intid);
        devices.push(device);
        irqs.push((slot.intid, signal));
    }
    if let Some(rng) = &machine.rng {
        devices.push(Box::leak(Box::new(Device::new(
            "rng",
            &["dt:brcm,bcm2711-rng200"],
            Kind::Registers {
                registers: &RNG_REGISTERS,
                io: Box::leak(Box::new(PlainRegisters(rng.start))),
            },
            &NoLine,
            Box::leak(Box::new(Signal::new())),
        ))));
    }
    if let Some(controller) = &machine.sd_controller {
        match sd_card::init(machine, controller) {
            Ok(()) => {
                println!("sd-card: a slot, interrupt {}", controller.intid);
                let signal = Box::leak(Box::new(Signal::new()));
                devices.push(Box::leak(Box::new(Device::new(
                    "sd-card",
                    &["dt:brcm,bcm2711-emmc2"],
                    Kind::Registers {
                        registers: &SD_REGISTERS,
                        io: Box::leak(Box::new(PlainRegisters(controller.registers.start))),
                    },
                    Box::leak(Box::new(GicLine(controller.intid))),
                    signal,
                ))));
                irqs.push((controller.intid, signal));
            }
            Err(e) => println!("sd-card: {e}"),
        }
    }
    if let Some(ethernet) = &machine.ethernet {
        match network::init(ethernet) {
            Ok(()) => {
                println!("ethernet: a port, interrupt {}", ethernet.intid);
                let signal = Box::leak(Box::new(Signal::new()));
                devices.push(Box::leak(Box::new(Device::new(
                    "ethernet",
                    &["dt:brcm,bcm2711-genet-v5"],
                    Kind::NetworkCard(&network::SharedPort),
                    Box::leak(Box::new(GicLine(ethernet.intid))),
                    signal,
                ))));
                irqs.push((ethernet.intid, signal));
            }
            Err(e) => println!("ethernet: {e}"),
        }
    }
    if let Some(pcie) = &machine.pcie {
        match pcie::init(machine, pcie) {
            Ok(registers) => {
                println!("usb: a controller, interrupt {}", pcie.intid);
                let signal = Box::leak(Box::new(Signal::new()));
                devices.push(Box::leak(Box::new(Device::new(
                    "usb",
                    &["usb:xhci"],
                    Kind::Usb {
                        registers: Box::leak(Box::new(registers)),
                        dma: &UncachedDma,
                    },
                    Box::leak(Box::new(GicLine(pcie.intid))),
                    signal,
                ))));
                irqs.push((pcie.intid, signal));
            }
            Err(e) => println!("usb: {e}"),
        }
    }
    IRQS.call_once(|| irqs);
    DEVICES.call_once(|| devices);
}

/// Whether `name` is `base` or `base-N`.
fn is_numbered(name: &str, base: &str) -> bool {
    match name.strip_prefix(base) {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix('-')
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// Called from the IRQ vector for interrupt `intid`: if it is a device's,
/// mask it until its driver waits again and raise the device's signal, so
/// the scheduler wakes the driver. Returns whether it was a device's.
pub fn handle_irq(intid: u32) -> bool {
    let irqs = IRQS.get().map_or(&[][..], Vec::as_slice);
    let Some((_, signal)) = irqs.iter().find(|(i, _)| *i == intid) else {
        return false;
    };
    gic::disable(intid);
    signal.raise();
    true
}
