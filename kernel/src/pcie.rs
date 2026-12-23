//! The Raspberry Pi 4's PCI Express host bridge (in the BCM2711), and the USB
//! controller behind it, the only device there is. There is no public
//! documentation of the bridge: the registers are those that Linux's
//! `pcie-brcmstb` driver names.

use crate::mailbox::{Mailbox, Message};
use crate::timer;
use crate::uncached::UncachedDma;
use core::ops::Range;
use core::ptr::{read_volatile, write_volatile};
use squire_kernel::machine::{Machine, Pcie};
use squire_usb::Registers;
use squire_virtio::Dma;

// The bridge's registers. The first 4 KiB are its configuration space as a
// PCI device.
const CLASS_CODE: usize = 0x043c;
const INBOUND_ENDIANNESS: usize = 0x0188;
const MISC_CTRL: usize = 0x4008;
const OUTBOUND_TARGET_LOW: usize = 0x400c;
const OUTBOUND_TARGET_HIGH: usize = 0x4010;
const INBOUND1_LOW: usize = 0x402c;
const INBOUND2_LOW: usize = 0x4034;
const INBOUND2_HIGH: usize = 0x4038;
const INBOUND3_LOW: usize = 0x403c;
const STATUS: usize = 0x4068;
const OUTBOUND_BASE_LIMIT: usize = 0x4070;
const OUTBOUND_BASE_HIGH: usize = 0x4080;
const OUTBOUND_LIMIT_HIGH: usize = 0x4084;
const HARD_DEBUG: usize = 0x4204;
/// A device's configuration space, of the device that `CONFIG_INDEX` says.
const CONFIG_DATA: usize = 0x8000;
const CONFIG_INDEX: usize = 0x9000;
const RESET: usize = 0x9210;

/// In [`RESET`]: the reset of the devices, and of the bridge.
const RESET_DEVICES: u32 = 1 << 0;
const RESET_BRIDGE: u32 = 1 << 1;
/// In [`STATUS`]: both layers of the link work.
const LINK_UP: u32 = 1 << 4 | 1 << 5;
/// In [`HARD_DEBUG`]: the link's analog part is off.
const SERDES_OFF: u32 = 1 << 27;
/// In [`HARD_DEBUG`]: what turns the link's clock off when it is idle.
const CLOCK_SAVING: u32 = 1 << 1 | 1 << 16 | 1 << 20 | 1 << 21;

// A PCI configuration space's registers.
const ID: usize = 0x00;
const COMMAND: usize = 0x04;
const CLASS: usize = 0x08;
const BAR0: usize = 0x10;
const BAR1: usize = 0x14;
/// Of a bridge: the numbers of the buses on both sides.
const BUSES: usize = 0x18;
/// Of a bridge: the memory addresses behind it, in MiB.
const MEMORY_WINDOW: usize = 0x20;
const COMMAND_MEMORY: u32 = 1 << 1;
const COMMAND_MASTER: u32 = 1 << 2;

/// The class of an xHCI controller: serial bus, USB, xHCI.
const XHCI: u32 = 0x0c_0330;
/// The controller on the board, a VIA VL805.
const VL805: u32 = 0x3483_1106;

/// Asks the firmware to load the VL805's own firmware, which a reset of the
/// bus makes it lose on boards that have no flash memory for it. The device
/// is given as its place in the configuration space.
const LOAD_USB_FIRMWARE: u32 = 0x0003_0058;
/// Bus 1, device 0, function 0.
const USB_PLACE: u32 = 1 << 20;

/// The USB controller's registers.
pub struct UsbController(Range<usize>);

impl UsbController {
    fn at(&self, offset: usize) -> usize {
        assert!(
            offset.is_multiple_of(4) && offset < self.0.len(),
            "USB controller register {offset:#x} is outside its window"
        );
        self.0.start + offset
    }
}

impl Registers for UsbController {
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: a register in the controller's window (checked by `at`),
        // which is mapped as device memory.
        let value = unsafe { read_volatile(self.at(offset) as *const u32) };
        crate::arch::data_sync_barrier();
        value
    }

    fn write32(&self, offset: usize, value: u32) {
        crate::arch::data_sync_barrier();
        // SAFETY: as in `read32`. Only the kernel's own USB code writes these
        // registers.
        unsafe { write_volatile(self.at(offset) as *mut u32, value) }
    }
}

struct Bridge(usize);

impl Bridge {
    fn read(&self, offset: usize) -> u32 {
        // SAFETY: one of the bridge's registers above.
        unsafe { read_volatile((self.0 + offset) as *const u32) }
    }

    fn write(&self, offset: usize, value: u32) {
        // SAFETY: as in `read`.
        unsafe { write_volatile((self.0 + offset) as *mut u32, value) }
    }

    /// Clear the bits `clear` of a register, and set `set`.
    fn change(&self, offset: usize, clear: u32, set: u32) {
        self.write(offset, self.read(offset) & !clear | set);
    }
}

/// Bring the link up and find the USB controller. An error says why there is
/// none. Takes about 100 ms.
pub fn init(machine: &Machine, pcie: &Pcie) -> Result<UsbController, &'static str> {
    let bridge = Bridge(pcie.registers.start);
    start_bridge(&bridge, pcie)?;

    // Bus 0 is the bridge's own, and the USB controller is alone on bus 1,
    // with all of the window's memory from its start.
    bridge.write(BUSES, 1 << 16 | 1 << 8);
    let first_mib = (pcie.window_target >> 20) as u32;
    bridge.write(MEMORY_WINDOW, first_mib << 20 | first_mib << 4);
    bridge.change(COMMAND, 0, COMMAND_MEMORY | COMMAND_MASTER);
    bridge.write(CONFIG_INDEX, USB_PLACE);
    let id = bridge.read(CONFIG_DATA + ID);
    if id == !0 {
        return Err("there is no USB controller");
    }
    if bridge.read(CONFIG_DATA + CLASS) >> 8 != XHCI {
        return Err("the PCI device is not a USB controller");
    }
    if id == VL805 {
        load_firmware(machine);
    }

    // How large its register window is: the address bits it lets change.
    bridge.write(CONFIG_DATA + BAR0, !0);
    let size = !(bridge.read(CONFIG_DATA + BAR0) & !0xf) as usize + 1;
    let registers = pcie.usb_registers();
    if size > registers.len() {
        return Err("the USB controller's register window is too large");
    }
    bridge.write(CONFIG_DATA + BAR0, pcie.window_target as u32);
    bridge.write(CONFIG_DATA + BAR1, (pcie.window_target >> 32) as u32);
    bridge.change(CONFIG_DATA + COMMAND, 0, COMMAND_MEMORY | COMMAND_MASTER);
    Ok(UsbController(registers.start..registers.start + size))
}

/// Reset the bridge, set up its windows, and wait for the link.
fn start_bridge(bridge: &Bridge, pcie: &Pcie) -> Result<(), &'static str> {
    bridge.change(RESET, 0, RESET_BRIDGE | RESET_DEVICES);
    timer::delay_us(200);
    bridge.change(RESET, RESET_BRIDGE, 0);
    bridge.change(HARD_DEBUG, SERDES_OFF, 0);
    timer::delay_us(200);

    // Devices reach RAM at its own addresses, in a window of 4 GiB. Sizes
    // are written as a power of two, less 15. Bursts are of 128 bytes, and
    // reading the configuration of a device that is not there gives ones.
    const WINDOW_SIZE: u32 = 32 - 15;
    bridge.change(
        MISC_CTRL,
        0b11 << 20 | 0x1f << 27,
        1 << 7 | 1 << 10 | 1 << 12 | 1 << 13 | WINDOW_SIZE << 27,
    );
    bridge.write(INBOUND2_LOW, WINDOW_SIZE);
    bridge.write(INBOUND2_HIGH, 0);
    bridge.change(INBOUND1_LOW, 0x1f, 0);
    bridge.change(INBOUND3_LOW, 0x1f, 0);
    bridge.change(INBOUND_ENDIANNESS, 0b11 << 2, 0);

    // The CPU's window to the devices' memory, in MiB.
    let first = (pcie.window.start >> 20) as u32;
    let last = ((pcie.window.end - 1) >> 20) as u32;
    bridge.write(OUTBOUND_TARGET_LOW, pcie.window_target as u32);
    bridge.write(OUTBOUND_TARGET_HIGH, (pcie.window_target >> 32) as u32);
    bridge.write(OUTBOUND_BASE_LIMIT, (last & 0xfff) << 20 | (first & 0xfff) << 4);
    bridge.write(OUTBOUND_BASE_HIGH, first >> 12);
    bridge.write(OUTBOUND_LIMIT_HIGH, last >> 12);

    // It is a bridge to PCI.
    bridge.change(CLASS_CODE, 0xff_ffff, 0x06_0400);
    bridge.change(HARD_DEBUG, CLOCK_SAVING, 0);
    bridge.change(RESET, RESET_DEVICES, 0);
    // What devices get to wake up (PCI Express 5.0, 6.6.1), then as much
    // again for the link.
    timer::delay_us(100_000);
    for _ in 0..100 {
        if bridge.read(STATUS) & LINK_UP == LINK_UP {
            return Ok(());
        }
        timer::delay_us(1000);
    }
    Err("the PCI Express link does not come up")
}

/// Have the firmware load the VL805's. Without it, the controller does not
/// start, but it can have loaded it by itself: a failure is not the end.
fn load_firmware(machine: &Machine) {
    if let Err(e) = ask_for_firmware(machine) {
        println!("usb: the controller's firmware: {e}");
    }
    // The controller takes a moment to start it.
    timer::delay_us(1000);
}

fn ask_for_firmware(machine: &Machine) -> Result<(), &'static str> {
    let registers = machine.firmware_mailbox.as_ref();
    let registers = registers.ok_or("there is no mailbox to ask for it")?;
    let memory = UncachedDma.alloc(1).ok_or("no memory for a message")?;
    // SAFETY: the device tree says where the mailbox is. Nothing else uses
    // it now, or this memory, which is not cached, ever.
    let mut mailbox = unsafe { Mailbox::new(registers, memory.virt.cast::<Message>().as_ptr()) };
    mailbox
        .ask([(LOAD_USB_FIRMWARE, [USB_PLACE])])
        .map(|_| ())
        .ok_or("not loaded")
}
