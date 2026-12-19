//! The virtio-mmio transport, version 2 (virtio 1.2, section 4.2.2): a
//! device's registers, which only the kernel touches.
//!
//! QEMU's `virt` machine offers the legacy version 1 unless started with
//! `-global virtio-mmio.force-legacy=false`; the kernel takes version 2
//! only.

use core::fmt;

/// A device's register window, as the platform reaches it.
pub trait Mmio: Sync {
    /// The 32-bit register at byte `offset`.
    fn read32(&self, offset: usize) -> u32;

    /// Write the 32-bit register at byte `offset`.
    fn write32(&self, offset: usize, value: u32);

    /// The 16-bit field at byte `offset` (of the configuration space).
    fn read16(&self, offset: usize) -> u16;

    /// The byte at `offset` (of the configuration space).
    fn read8(&self, offset: usize) -> u8;

    /// Write the 16-bit field at byte `offset` (of the configuration
    /// space).
    fn write16(&self, offset: usize, value: u16);

    /// Write the byte at `offset` (of the configuration space).
    fn write8(&self, offset: usize, value: u8);

    /// How many bytes the window has: at least [`MIN_WINDOW`], and the
    /// configuration space ends there or at `CONFIG + CONFIG_SIZE`,
    /// whichever comes first.
    fn window(&self) -> usize {
        CONFIG + CONFIG_SIZE
    }
}

/// The smallest window the kernel drives: every register up to the
/// configuration space.
pub const MIN_WINDOW: usize = CONFIG;

// Registers.
pub const MAGIC_VALUE: usize = 0x000;
pub const VERSION: usize = 0x004;
pub const DEVICE_ID: usize = 0x008;
pub const DEVICE_FEATURES: usize = 0x010;
pub const DEVICE_FEATURES_SEL: usize = 0x014;
pub const DRIVER_FEATURES: usize = 0x020;
pub const DRIVER_FEATURES_SEL: usize = 0x024;
pub const QUEUE_SEL: usize = 0x030;
pub const QUEUE_NUM_MAX: usize = 0x034;
pub const QUEUE_NUM: usize = 0x038;
pub const QUEUE_READY: usize = 0x044;
pub const QUEUE_NOTIFY: usize = 0x050;
pub const INTERRUPT_STATUS: usize = 0x060;
pub const INTERRUPT_ACK: usize = 0x064;
pub const STATUS: usize = 0x070;
pub const QUEUE_DESC_LOW: usize = 0x080;
pub const QUEUE_DESC_HIGH: usize = 0x084;
pub const QUEUE_DRIVER_LOW: usize = 0x090;
pub const QUEUE_DRIVER_HIGH: usize = 0x094;
pub const QUEUE_DEVICE_LOW: usize = 0x0a0;
pub const QUEUE_DEVICE_HIGH: usize = 0x0a4;
pub const CONFIG_GENERATION: usize = 0x0fc;
pub const CONFIG: usize = 0x100;

/// How big the configuration space can be: the rest of QEMU's 0x200-byte
/// window.
pub const CONFIG_SIZE: usize = 0x100;

/// "virt", little-endian.
pub const MAGIC: u32 = 0x7472_6976;

// Device status bits.
pub const ACKNOWLEDGE: u32 = 1;
pub const DRIVER: u32 = 2;
pub const DRIVER_OK: u32 = 4;
pub const FEATURES_OK: u32 = 8;
pub const FAILED: u32 = 128;

/// The device follows virtio 1.0 or later, not the legacy interface.
pub const VERSION_1: u64 = 1 << 32;

/// The feature bits a driver chooses: the device type's own (0 to 23).
/// The transport's (24 to 40 and on) are the kernel's: it accepts
/// [`VERSION_1`] and nothing else, so no indirect descriptors (whose
/// tables the driver would write), no packed rings and no event index,
/// which its queues do not implement.
pub const DEVICE_FEATURES_MASK: u64 = (1 << 24) - 1;

/// Why a register window is not a device the kernel can use.
#[derive(Debug, PartialEq, Eq)]
pub enum ProbeError {
    /// It is not virtio-mmio.
    NotVirtio(u32),
    /// The legacy interface (version 1), or one the kernel does not know.
    Version(u32),
    /// An empty slot: QEMU has 32 transports, most with no device.
    Empty,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProbeError::NotVirtio(magic) => write!(f, "not virtio-mmio (magic {magic:#x})"),
            ProbeError::Version(1) => write!(
                f,
                "legacy virtio-mmio (QEMU needs -global virtio-mmio.force-legacy=false)"
            ),
            ProbeError::Version(v) => write!(f, "virtio-mmio version {v}, not 2"),
            ProbeError::Empty => write!(f, "no device"),
        }
    }
}

/// The virtio device type of the device behind `io`.
pub fn probe(io: &dyn Mmio) -> Result<u32, ProbeError> {
    let magic = io.read32(MAGIC_VALUE);
    if magic != MAGIC {
        return Err(ProbeError::NotVirtio(magic));
    }
    let version = io.read32(VERSION);
    if version != 2 {
        return Err(ProbeError::Version(version));
    }
    match io.read32(DEVICE_ID) {
        0 => Err(ProbeError::Empty),
        id => Ok(id),
    }
}

/// Reset the device: it forgets its queues and stops using their memory.
/// Waits until it says it is done.
pub fn reset(io: &dyn Mmio) {
    io.write32(STATUS, 0);
    while io.read32(STATUS) != 0 {
        core::hint::spin_loop();
    }
}

/// Every feature bit the device offers.
pub fn device_features(io: &dyn Mmio) -> u64 {
    io.write32(DEVICE_FEATURES_SEL, 0);
    let low = io.read32(DEVICE_FEATURES);
    io.write32(DEVICE_FEATURES_SEL, 1);
    let high = io.read32(DEVICE_FEATURES);
    u64::from(high) << 32 | u64::from(low)
}

/// Accept `features`.
pub(crate) fn set_driver_features(io: &dyn Mmio, features: u64) {
    io.write32(DRIVER_FEATURES_SEL, 0);
    io.write32(DRIVER_FEATURES, features as u32);
    io.write32(DRIVER_FEATURES_SEL, 1);
    io.write32(DRIVER_FEATURES, (features >> 32) as u32);
}

/// Add `bits` to the device status.
pub(crate) fn add_status(io: &dyn Mmio, bits: u32) {
    let status = io.read32(STATUS);
    io.write32(STATUS, status | bits);
}

/// Write a 64-bit address into a low and high register pair.
pub(crate) fn write64(io: &dyn Mmio, low: usize, value: u64) {
    io.write32(low, value as u32);
    io.write32(low + 4, (value >> 32) as u32);
}

/// Where the configuration field at byte `offset`, `width` bytes wide (1,
/// 2 or 4) and aligned to it, is in the register window. `None` if it is
/// not in the configuration space.
fn config_field(io: &dyn Mmio, offset: u32, width: u8) -> Option<usize> {
    let offset = offset as usize;
    let width = usize::from(width);
    let size = CONFIG_SIZE.min(io.window().saturating_sub(CONFIG));
    if !matches!(width, 1 | 2 | 4) || !offset.is_multiple_of(width) || offset + width > size {
        return None;
    }
    Some(CONFIG + offset)
}

/// The configuration field at byte `offset`, `width` bytes wide (1, 2 or
/// 4) and aligned to it. `None` if it is not in the configuration space.
/// (Version 2 devices want each field read at its own width.)
pub fn read_config(io: &dyn Mmio, offset: u32, width: u8) -> Option<u32> {
    let at = config_field(io, offset, width)?;
    Some(match width {
        1 => u32::from(io.read8(at)),
        2 => u32::from(io.read16(at)),
        _ => io.read32(at),
    })
}

/// Write `value` to the configuration field at byte `offset`, `width`
/// bytes wide (1, 2 or 4) and aligned to it; `value` must fit. `None` if
/// it is not in the configuration space, or does not fit. Configuration
/// fields hold settings, never addresses (an input device's `select`, a
/// disk's write-back cache), so a driver may write any of them: the
/// device ignores the read-only ones.
pub fn write_config(io: &dyn Mmio, offset: u32, width: u8, value: u32) -> Option<()> {
    let at = config_field(io, offset, width)?;
    match width {
        1 => io.write8(at, u8::try_from(value).ok()?),
        2 => io.write16(at, u16::try_from(value).ok()?),
        _ => io.write32(at, value),
    }
    Some(())
}
