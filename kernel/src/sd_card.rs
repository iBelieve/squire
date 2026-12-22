//! What the Raspberry Pi 4's SD card slot needs from the firmware: its power,
//! and the clock of its controller. A driver component does the rest
//! (`drivers/pi-sd-card`), with the controller's registers (`devices.rs`).

use crate::{mailbox, timer};
use core::ptr::read_volatile;
use squire_kernel::machine::{Machine, SdController};

const SET_CLOCK_RATE: u32 = 0x0003_8002;
const SET_GPIO_STATE: u32 = 0x0003_8041;

/// The firmware's number for the clock of the controller ("EMMC2").
const CLOCK: u32 = 12;

/// The pins of the chip that the firmware has for power: whether the card's
/// signals are of 1.8 volts, not 3.3, and whether the card has power.
const LOW_VOLTAGE_PIN: u32 = 128 + 4;
const POWER_PIN: u32 = 128 + 6;

/// The controller's register that says what it can do. In bits 8 to 15 is the
/// speed of its clock, in MHz.
const ABILITIES: usize = 0x40;

/// Turn the card off and on, with signals of 3.3 volts, and make the
/// controller's clock as fast as the controller says it is, as its driver
/// goes by that.
///
/// The firmware may have used the card to boot. If it switched the card to
/// 1.8 volts, only turning it off brings it back.
pub fn init(machine: &Machine, controller: &SdController) -> Result<(), &'static str> {
    let mut mailbox = mailbox::open(machine)?;
    // SAFETY: a register of the controller, which the memory map has, and
    // which reading does not change.
    let abilities = unsafe { read_volatile((controller.registers.start + ABILITIES) as *const u32) };
    let rate = (abilities >> 8 & 0xff) * 1_000_000;
    let [[_, actual, _]] = mailbox
        .ask([(SET_CLOCK_RATE, [CLOCK, rate, 1])])
        .ok_or("the firmware does not set its clock")?;
    if actual == 0 || actual > rate {
        return Err("its clock has another speed than it says");
    }
    for (pin, on, then_wait_us) in [
        (POWER_PIN, 0, 10_000),
        (LOW_VOLTAGE_PIN, 0, 5_000),
        (POWER_PIN, 1, 10_000),
    ] {
        mailbox
            .ask([(SET_GPIO_STATE, [pin, on])])
            .ok_or("the firmware does not turn it on")?;
        timer::delay_us(then_wait_us);
    }
    Ok(())
}
