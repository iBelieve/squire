//! The devices that init can give drivers (milestone 8).
//!
//! For now that is the PL011 UART's input: the kernel keeps the UART's
//! output and setup for its own console (`uart.rs`), and a driver
//! component gets the registers it needs to read what is typed and echo
//! it, and the UART's interrupt. What it sends goes through the kernel's
//! console, so the two take turns line by line rather than byte by byte. `squire-runtime` checks every register
//! access against [`PL011_REGISTERS`]; this module only does the volatile
//! reads and writes, and routes the interrupt.

use crate::{gic, uart};
use core::ptr::{read_volatile, write_volatile};
use squire_runtime::devices::{Device, DeviceIo, Register};
use squire_sched::Signal;

/// The UART's interrupt: SPI 1 on QEMU's `virt` machine.
const UART_IRQ: u32 = 33;

// PL011 registers and bits a driver may use.
const DR: u32 = 0x00;
const FR: u32 = 0x18;
const IMSC: u32 = 0x38;
const RIS: u32 = 0x3c;
const MIS: u32 = 0x40;
const ICR: u32 = 0x44;
/// Receive, receive timeout, and the four receive error interrupts.
const RX_INTERRUPTS: u32 = 1 << 4 | 1 << 6 | 0b1111 << 7;

/// What the UART's driver may touch: read a byte and send one, read the
/// flags and interrupt status, and mask and clear the receive interrupts.
/// Not the line setup (baud rate, format, enabling the UART), which the
/// kernel's console depends on, and not the transmit interrupt, which it
/// does not use.
static PL011_REGISTERS: [Register; 6] = [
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
        offset: RIS,
        read: true,
        write: 0,
    },
    Register {
        offset: MIS,
        read: true,
        write: 0,
    },
    Register {
        offset: ICR,
        read: false,
        write: RX_INTERRUPTS,
    },
];

struct Pl011;

impl DeviceIo for Pl011 {
    fn read32(&self, offset: u32) -> u32 {
        // SAFETY: `offset` is one of PL011_REGISTERS (squire-runtime checks
        // before calling), so this is a PL011 register in its MMIO region.
        unsafe { read_volatile((uart::PL011_BASE + offset as usize) as *const u32) }
    }

    fn write32(&self, offset: u32, value: u32) {
        // Output goes through the kernel's console, which waits for room in
        // the FIFO and keeps the kernel's lines whole.
        if offset == DR {
            uart::send_for_driver(terminal_safe(value as u8));
            return;
        }
        // SAFETY: as in `read32`, and `value` only has bits that
        // PL011_REGISTERS lets the driver write.
        unsafe { write_volatile((uart::PL011_BASE + offset as usize) as *mut u32, value) }
    }

    fn unmask_irq(&self) {
        gic::enable(UART_IRQ);
    }

    fn mask_irq(&self) {
        gic::disable(UART_IRQ);
    }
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

static UART_SIGNAL: Signal = Signal::new();

/// The PL011 UART at 0x0900_0000.
pub static UART: Device = Device::new("uart", "arm,pl011", &PL011_REGISTERS, &Pl011, &UART_SIGNAL);

/// Every device, for init.
pub static DEVICES: [&Device; 1] = [&UART];

/// Called from the IRQ vector for interrupt `intid`: if it is a device's,
/// mask it until its driver waits again and raise the device's signal, so
/// the scheduler wakes the driver. Returns whether it was a device's.
pub fn handle_irq(intid: u32) -> bool {
    match intid {
        UART_IRQ => {
            gic::disable(intid);
            UART_SIGNAL.raise();
            true
        }
        _ => false,
    }
}
