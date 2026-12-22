//! The chip at the cable's end (the PHY, a Broadcom BCM54213PE), which
//! agrees on a speed with whatever is at the cable's other end. Most of its
//! registers are the same in every such chip (IEEE 802.3, clause 22).

use crate::Registers;
use crate::registers::*;
use core::fmt;

/// Its address on the management bus of the Raspberry Pi 4.
const ADDRESS: u32 = 1;

const CONTROL: u32 = 0;
const CONTROL_NEGOTIATE: u16 = 1 << 12 | 1 << 9;
const STATUS: u32 = 1;
const STATUS_LINK: u16 = 1 << 2;
const STATUS_NEGOTIATED: u16 = 1 << 5;
/// What each side can do, up to 100 Mbit/s and at 1000.
const OURS: u32 = 4;
const THEIRS: u32 = 5;
const OURS_1000: u32 = 9;
const THEIRS_1000: u32 = 10;

/// Broadcom's own registers, which lead to more of them.
const AUXILIARY: u32 = 0x18;
const AUXILIARY_MISC: u16 = 7;
const SHADOW: u32 = 0x1c;
const SHADOW_CLOCK: u16 = 3 << 10;
/// In both, to change a register.
const CHANGE: u16 = 1 << 15;

/// A link's speed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    /// In Mbit/s: 10, 100 or 1000.
    pub speed: u32,
    /// Whether both sides can send at once.
    pub full_duplex: bool,
}

impl Link {
    /// The bits for it in [`COMMAND`].
    pub(crate) fn command(self) -> u32 {
        let speed = match self.speed {
            10 => 0,
            100 => 1,
            _ => 2,
        };
        let duplex = if self.full_duplex { 0 } else { COMMAND_HALF_DUPLEX };
        speed << COMMAND_SPEED | duplex
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let duplex = if self.full_duplex { "full" } else { "half" };
        write!(f, "{} Mbit/s, {duplex} duplex", self.speed)
    }
}

const NO_ANSWER: &str = "the chip at its cable's end does not answer";

/// Do one operation on the chip's register `register`.
fn operate(registers: &dyn Registers, operation: u32, register: u32) -> Result<u16, &'static str> {
    let command = operation | ADDRESS << 21 | register << 16;
    registers.write32(MDIO, command);
    registers.write32(MDIO, command | MDIO_BUSY);
    // About 30 us.
    for _ in 0..1000 {
        let result = registers.read32(MDIO);
        if result & MDIO_BUSY == 0 {
            let failed = operation & MDIO_READ != 0 && result & MDIO_FAILED != 0;
            return if failed { Err(NO_ANSWER) } else { Ok(result as u16) };
        }
        registers.delay_us(1);
    }
    Err(NO_ANSWER)
}

fn read(registers: &dyn Registers, register: u32) -> Result<u16, &'static str> {
    operate(registers, MDIO_READ, register)
}

fn write(registers: &dyn Registers, register: u32, value: u16) -> Result<(), &'static str> {
    operate(registers, MDIO_WRITE | u32::from(value), register).map(|_| ())
}

/// Set the chip up, and have it look for a link unless it has one: the
/// firmware's stays, as finding a new one takes seconds.
pub fn init(registers: &dyn Registers) -> Result<(), &'static str> {
    // It delays the clock of what it receives (and the controller that of
    // what it sends): the board's wires do not.
    write(registers, AUXILIARY, AUXILIARY_MISC << 12 | AUXILIARY_MISC)?;
    let misc = read(registers, AUXILIARY)?;
    let delay_received = 1 << 8;
    write(
        registers,
        AUXILIARY,
        misc & 0x0ff8 | CHANGE | delay_received | AUXILIARY_MISC,
    )?;
    write(registers, SHADOW, SHADOW_CLOCK)?;
    let clock = read(registers, SHADOW)?;
    let delay_sent = 1 << 9;
    write(
        registers,
        SHADOW,
        clock & 0x3ff & !delay_sent | CHANGE | SHADOW_CLOCK,
    )?;

    if link(registers)?.is_none() {
        write(registers, CONTROL, CONTROL_NEGOTIATE)?;
    }
    Ok(())
}

/// The link the two sides agreed on, if they did.
pub fn link(registers: &dyn Registers) -> Result<Option<Link>, &'static str> {
    // It remembers that the link was gone until it is read, so the second
    // time is what it is now.
    read(registers, STATUS)?;
    let status = read(registers, STATUS)?;
    if status == !0 {
        return Err(NO_ANSWER);
    }
    if status & (STATUS_LINK | STATUS_NEGOTIATED) != STATUS_LINK | STATUS_NEGOTIATED {
        return Ok(None);
    }
    // Their bits are two further up.
    let both_1000 = read(registers, OURS_1000)? & read(registers, THEIRS_1000)? >> 2;
    let both = read(registers, OURS)? & read(registers, THEIRS)?;
    let choices = [
        (both_1000 & 1 << 9, 1000, true),
        (both_1000 & 1 << 8, 1000, false),
        (both & 1 << 8, 100, true),
        (both & 1 << 7, 100, false),
        (both & 1 << 6, 10, true),
        (both & 1 << 5, 10, false),
    ];
    let best = choices.into_iter().find(|(can, ..)| *can != 0);
    Ok(best.map(|(_, speed, full_duplex)| Link { speed, full_duplex }))
}
