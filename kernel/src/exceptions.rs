//! Exception handling. The vector table lives in `vectors.s`.

use crate::arch::read_sysreg;
use core::mem::{offset_of, size_of};

/// Register state saved on exception entry. Must match `vectors.s`.
#[repr(C)]
pub struct TrapFrame {
    pub x: [u64; 31],
    pub elr: u64,
    pub spsr: u64,
    _reserved: u64,
    pub q: [u128; 32],
    pub fpcr: u64,
    pub fpsr: u64,
}

const _: () = {
    assert!(size_of::<TrapFrame>() == 800);
    assert!(offset_of!(TrapFrame, elr) == 248);
    assert!(offset_of!(TrapFrame, spsr) == 256);
    assert!(offset_of!(TrapFrame, q) == 272);
    assert!(offset_of!(TrapFrame, fpcr) == 784);
};

/// Which of the 16 vector table entries was taken.
const KINDS: [&str; 16] = [
    "sync (EL1, SP0)",
    "irq (EL1, SP0)",
    "fiq (EL1, SP0)",
    "serror (EL1, SP0)",
    "sync (EL1)",
    "irq (EL1)",
    "fiq (EL1)",
    "serror (EL1)",
    "sync (EL0, 64)",
    "irq (EL0, 64)",
    "fiq (EL0, 64)",
    "serror (EL0, 64)",
    "sync (EL0, 32)",
    "irq (EL0, 32)",
    "fiq (EL0, 32)",
    "serror (EL0, 32)",
];

#[unsafe(no_mangle)]
extern "C" fn handle_exception(kind: u64, frame: &mut TrapFrame) {
    match kind {
        // The kernel runs on SP_EL0; 5 is an IRQ taken while handling an
        // exception, which only happens if a handler unmasks IRQs.
        1 => {
            if crate::gic::handle_irq() {
                crate::wasm::interrupted(frame);
            }
        }
        5 => {
            crate::gic::handle_irq();
        }
        0 | 4 => {
            let esr = read_sysreg!(esr_el1);
            let far = read_sysreg!(far_el1);
            let ec = (esr >> 26) & 0x3f;
            if crate::cores::is_stack_guard(far as usize) && matches!(ec, 0x24 | 0x25) {
                panic!("kernel stack overflow at {:#x} (FAR {far:#x})", frame.elr);
            }
            // Native code raises WebAssembly traps with undefined
            // instructions and reads through null; Wasmtime takes those in
            // the code it loaded as traps.
            let fault_address = (ec == 0x25).then_some(far);
            if kind == 0 && matches!(ec, 0x00 | 0x25) && crate::wasm::redirect_fault(frame, fault_address) {
                return;
            }
            panic!(
                "{} at {:#x}: {} (ESR {esr:#x}, FAR {far:#x})",
                KINDS[kind as usize],
                frame.elr,
                exception_class(ec),
            );
        }
        _ => panic!(
            "unexpected exception: {} at {:#x}",
            KINDS[kind as usize], frame.elr
        ),
    }
}

fn exception_class(ec: u64) -> &'static str {
    match ec {
        0x00 => "unknown reason",
        0x07 => "FP/SIMD access trapped",
        0x0e => "illegal execution state",
        0x15 => "SVC",
        0x20 | 0x21 => "instruction abort",
        0x22 => "PC alignment fault",
        0x24 | 0x25 => "data abort",
        0x26 => "SP alignment fault",
        0x3c => "BRK",
        _ => "other",
    }
}
