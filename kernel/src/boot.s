// Squire kernel entry point.
//
// The kernel is booted as a Linux arm64 `Image` (see the header below), so a
// boot loader, QEMU's built-in one included, loads it 2 MiB into RAM, places
// the boot image next to it as an initrd and passes the device tree address
// in x0, all with the MMU off. Depending on how QEMU is configured, we start
// at EL2 (virtualization=on) or EL1. We drop to EL1 if needed (EL3, as with
// secure=on, is not supported: we say so and stop), enable FP/SIMD, set up
// the boot stack, clear .bss, install the exception vectors and call
// `kernel_main(dtb)`.

.section .text.boot, "ax"
.global _start
_start:
    // Linux arm64 Image header (Documentation/arch/arm64/booting.rst in the
    // Linux tree). The kernel is linked to run at RAM start + 2 MiB, which is
    // where QEMU's `virt` machine puts it, so it is not relocatable.
    b       .Lentry                 // code0: jump over the header
    .long   0                       // code1
    .quad   0x200000                // text_offset: load 2 MiB into RAM
    .quad   __image_size            // image_size, including .bss and the stack
    .quad   0b0010                  // flags: little endian, 4 KiB pages, base near the start of RAM
    .quad   0, 0, 0                 // reserved
    .ascii  "ARM\x64"               // magic
    .long   0                       // reserved (no PE/COFF header)

.Lentry:
    // Keep the device tree pointer the boot loader passes in x0.
    mov     x19, x0

    // Only core 0 boots; park any others (QEMU keeps them off via PSCI anyway).
    mrs     x1, mpidr_el1
    and     x1, x1, #0xff
    cbnz    x1, .Lpark

    mrs     x1, CurrentEL
    lsr     x1, x1, #2
    cmp     x1, #1
    b.eq    .Lin_el1
    cmp     x1, #2
    b.ne    .Lunsupported_el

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

    // Two stacks: the kernel runs on SP_EL0, and exceptions are taken on
    // SP_EL1. Each has an unmapped guard page below it once the MMU is on,
    // so a kernel stack overflow faults onto a healthy stack and panics
    // cleanly instead of faulting over and over down through .bss.
    ldr     x1, =__exception_stack_top
    mov     sp, x1
    ldr     x1, =__stack_top
    msr     sp_el0, x1
    msr     spsel, #0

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

// Booted at EL3 (QEMU with secure=on). Dropping from EL3 would also mean
// setting up the GIC's security groups and providing PSCI ourselves, so
// instead print a message straight to the PL011 and stop.
.Lunsupported_el:
    ldr     x1, =0x09000000         // PL011 data register
    adr     x2, .Lunsupported_msg
1:  ldrb    w3, [x2], #1
    cbz     w3, .Lpark
2:  ldr     w4, [x1, #0x18]         // flag register
    tbnz    w4, #5, 2b              // wait while the transmit FIFO is full
    str     w3, [x1]
    b       1b

.Lunsupported_msg:
    .asciz  "\r\nsquire: booted at EL3, which is not supported; boot at EL2 or EL1 (QEMU secure=off)\r\n"
    .balign 4
