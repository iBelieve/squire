//! GICv2 interrupt controller, as on QEMU's `virt` machine with
//! `gic-version=2` and on the Raspberry Pi 4 (a GIC-400). The device tree
//! says where it is.

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicUsize, Ordering};
use squire_kernel::machine::Gic;

/// The distributor's registers, and the CPU interface's: set by [`init`],
/// before any interrupt can arrive.
static GICD_BASE: AtomicUsize = AtomicUsize::new(0);
static GICC_BASE: AtomicUsize = AtomicUsize::new(0);

// Distributor registers.
const GICD_CTLR: usize = 0x000;
const GICD_TYPER: usize = 0x004;
const GICD_ISENABLER: usize = 0x100;
const GICD_ICENABLER: usize = 0x180;
const GICD_IPRIORITYR: usize = 0x400;
const GICD_ITARGETSR: usize = 0x800;

/// The first shared peripheral interrupt (devices); lower numbers are
/// per-core.
const FIRST_SPI: u32 = 32;

// CPU interface registers.
const GICC_CTLR: usize = 0x000;
const GICC_PMR: usize = 0x004;
const GICC_BPR: usize = 0x008;
const GICC_IAR: usize = 0x00c;
const GICC_EOIR: usize = 0x010;

const SPURIOUS: u32 = 1020;
const DEFAULT_PRIORITY: u8 = 0xa0;

fn gicd(offset: usize) -> *mut u32 {
    (GICD_BASE.load(Ordering::Relaxed) + offset) as *mut u32
}

fn gicc(offset: usize) -> *mut u32 {
    (GICC_BASE.load(Ordering::Relaxed) + offset) as *mut u32
}

pub fn init(gic: &Gic) {
    GICD_BASE.store(gic.distributor.start, Ordering::Relaxed);
    GICC_BASE.store(gic.cpu_interface.start, Ordering::Relaxed);
    // SAFETY: these are the GIC's MMIO registers, and nothing else touches
    // the GIC while it is being set up (IRQs are masked).
    unsafe {
        write_volatile(gicd(GICD_CTLR), 0);
        let lines = ((read_volatile(gicd(GICD_TYPER)) & 0x1f) + 1) * 32;
        for i in 0..lines / 32 {
            write_volatile(gicd(GICD_ICENABLER + i as usize * 4), u32::MAX);
        }
        write_volatile(gicd(GICD_CTLR), 1);

        write_volatile(gicc(GICC_PMR), 0xff);
        write_volatile(gicc(GICC_BPR), 0);
        write_volatile(gicc(GICC_CTLR), 1);
    }
}

/// Unmask interrupt `intid` at the distributor, sending it to this core.
pub fn enable(intid: u32) {
    // SAFETY: these are the GIC distributor's registers; IPRIORITYR and
    // ITARGETSR are byte-accessible. Each write is one register, so an
    // interrupt handler that masks a line meanwhile cannot tear it.
    unsafe {
        let priority = gicd(GICD_IPRIORITYR + intid as usize).cast::<u8>();
        write_volatile(priority, DEFAULT_PRIORITY);
        if intid >= FIRST_SPI {
            // Shared interrupts go nowhere until given a core: core 0.
            let target = gicd(GICD_ITARGETSR + intid as usize).cast::<u8>();
            write_volatile(target, 1);
        }
        write_volatile(
            gicd(GICD_ISENABLER + (intid / 32) as usize * 4),
            1 << (intid % 32),
        );
    }
}

/// Mask interrupt `intid` at the distributor. Safe from an interrupt
/// handler.
pub fn disable(intid: u32) {
    // SAFETY: ICENABLER is the distributor's write-1-to-clear enable
    // register: one write masks only this line.
    unsafe {
        write_volatile(
            gicd(GICD_ICENABLER + (intid / 32) as usize * 4),
            1 << (intid % 32),
        );
    }
}

/// Called from the IRQ vector: acknowledge, dispatch and complete one
/// interrupt.
pub fn handle_irq() {
    // SAFETY: reading IAR acknowledges the interrupt; we always complete it.
    let iar = unsafe { read_volatile(gicc(GICC_IAR)) };
    let intid = iar & 0x3ff;
    if intid >= SPURIOUS {
        return;
    }
    match intid {
        crate::timer::IRQ => crate::timer::handle_irq(),
        _ if crate::devices::handle_irq(intid) => {}
        _ => panic!("unexpected interrupt {intid}"),
    }
    // SAFETY: completes the interrupt acknowledged above.
    unsafe { write_volatile(gicc(GICC_EOIR), iar) };
}
