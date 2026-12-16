//! The PL011 UART driver: Squire's first driver, and an ordinary component
//! (milestone 7).
//!
//! It is in the `squire:serial/driver` world (`wit/serial.wit`): all it
//! gets from the kernel is the console to log on and a device
//! (`squire:hw/device` in `wit/hw.wit`), which init's composition graph
//! links to the UART (`device <- kernel uart`). The device is the UART's
//! registers, as many of them as the kernel shares (it keeps the line
//! setup for its own console), and its interrupt line. With them it serves
//! `squire:serial/port`: `read` waits for the interrupt and returns what
//! was typed, `write` sends bytes.
//!
//! A driver that crashes must not take the system down, so this one can
//! crash on purpose: typing Ctrl-\ makes it trap. The kernel then restarts
//! it, if the graph says so, and its caller (the shell) gets an error for
//! the read that was in progress and carries on with the fresh driver.

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/hw.wit", "../../wit/serial.wit"],
    world: "squire:serial/driver",
    generate_all,
});

use exports::squire::serial::port::Guest;
use squire::console::console::print;
use squire::hw::device;
use squire::hw::irq::Line;
use squire::hw::mmio::Registers;
use std::cell::OnceCell;

// PL011 registers (ARM PrimeCell UART, DDI 0183).
const DR: u32 = 0x00;
const FR: u32 = 0x18;
const IMSC: u32 = 0x38;
const ICR: u32 = 0x44;

// Flags.
const FR_RXFE: u32 = 1 << 4;
/// Framing, parity, break and overrun errors, which come with a byte in DR.
const DR_ERRORS: u32 = 0xf00;

// Interrupts.
const RXIM: u32 = 1 << 4;
const RTIM: u32 = 1 << 6;
const ERRORS_IM: u32 = 0b1111 << 7;

/// The most values the kernel writes for one `write32-each`.
const MAX_EACH: usize = 4096;

/// The byte that makes the driver trap on purpose: Ctrl-\ (ASCII FS), which
/// makes a Unix program quit with a core dump.
pub const CRASH: u8 = 0x1c;

/// The UART, once the driver has set it up.
struct Uart {
    registers: Registers,
    interrupt: Line,
}

thread_local! {
    static UART: OnceCell<Uart> = const { OnceCell::new() };
}

impl Uart {
    /// Take the device and turn on its receive interrupts.
    fn open() -> Uart {
        let compatible = device::compatible();
        if compatible != "arm,pl011" {
            panic!("not a PL011: {compatible}");
        }
        let uart = Uart {
            registers: device::mmio(),
            interrupt: device::interrupt(),
        };
        uart.registers.write32(ICR, RXIM | RTIM | ERRORS_IM);
        uart.registers.write32(IMSC, RXIM | RTIM);
        print("PL011 driver ready");
        uart
    }

    /// Wait for bytes, and return them.
    fn read(&self) -> Vec<u8> {
        loop {
            // Clear the interrupt before emptying the FIFO: a byte that
            // comes after that raises it again, so it cannot sit unseen.
            self.registers.write32(ICR, RXIM | RTIM | ERRORS_IM);
            let mut bytes = Vec::new();
            while self.registers.read32(FR) & FR_RXFE == 0 {
                let data = self.registers.read32(DR);
                if data & DR_ERRORS != 0 {
                    continue;
                }
                let byte = data as u8;
                if byte == CRASH {
                    print("Ctrl-\\ typed: trapping on purpose");
                    panic!("Ctrl-\\ typed");
                }
                bytes.push(byte);
            }
            if !bytes.is_empty() {
                return bytes;
            }
            self.interrupt.wait();
        }
    }

    /// Send `bytes`. The kernel shares the UART's output with its own
    /// console, so it waits for room in the FIFO for each byte, and sends
    /// each `write32-each` in one go, without other output in between.
    fn write(&self, bytes: &[u8]) {
        for chunk in bytes.chunks(MAX_EACH) {
            let values: Vec<u32> = chunk.iter().map(|&b| u32::from(b)).collect();
            self.registers.write32_each(DR, &values);
        }
    }
}

/// Run `f` with the UART, set up on first use.
fn with_uart<R>(f: impl FnOnce(&Uart) -> R) -> R {
    UART.with(|uart| f(uart.get_or_init(Uart::open)))
}

struct Driver;

impl Guest for Driver {
    fn read() -> Result<Vec<u8>, String> {
        Ok(with_uart(Uart::read))
    }

    fn write(bytes: Vec<u8>) -> Result<(), String> {
        with_uart(|uart| uart.write(&bytes));
        Ok(())
    }
}

export!(Driver);
