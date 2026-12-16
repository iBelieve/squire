// Squire kernel entry point.
//
// QEMU's `virt` machine jumps here with the MMU off. Depending on how QEMU is
// configured, we start at EL2 (virtualization=on) or EL1. We drop to EL1 if
// needed, enable FP/SIMD, set up the boot stack, clear .bss, install the
// exception vectors and call `kernel_main(dtb)`.

.section .text.boot, "ax"
.global _start
_start:
    // Keep the device tree pointer QEMU may pass in x0.
    mov     x19, x0

    // Only core 0 boots; park any others (QEMU keeps them off via PSCI anyway).
    mrs     x1, mpidr_el1
    and     x1, x1, #0xff
    cbnz    x1, .Lpark

    mrs     x1, CurrentEL
    lsr     x1, x1, #2
    cmp     x1, #2
    b.ne    .Lin_el1

    // At EL2: make EL1 AArch64, give it the timers and FP, then drop down.
    mov     x1, #(1 << 31)          // HCR_EL2.RW
    msr     hcr_el2, x1
    mov     x1, #3                  // CNTHCTL_EL2.EL1PCTEN | EL1PCEN
    msr     cnthctl_el2, x1
    msr     cntvoff_el2, xzr
    mov     x1, #0x33ff             // CPTR_EL2: RES1 bits, FP not trapped
    msr     cptr_el2, x1
    msr     hstr_el2, xzr
    ldr     x1, =0x30d00800         // SCTLR_EL1: RES1 bits, MMU and caches off
    msr     sctlr_el1, x1
    mov     x1, #0x3c5              // SPSR: EL1h, D, A, I, F masked
    msr     spsr_el2, x1
    adr     x1, .Lin_el1
    msr     elr_el2, x1
    eret

.Lin_el1:
    // Enable FP/SIMD at EL1 (CPACR_EL1.FPEN = 0b11). Rust code uses NEON.
    mov     x1, #(3 << 20)
    msr     cpacr_el1, x1
    isb

    ldr     x1, =__stack_top
    mov     sp, x1

    // Zero .bss (16-byte aligned by the linker script).
    ldr     x1, =__bss_start
    ldr     x2, =__bss_end
1:  cmp     x1, x2
    b.hs    2f
    stp     xzr, xzr, [x1], #16
    b       1b
2:
    ldr     x1, =exception_vectors
    msr     vbar_el1, x1
    isb

    mov     x0, x19
    bl      kernel_main

.Lpark:
    wfe
    b       .Lpark
