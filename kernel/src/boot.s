// Squire kernel entry point.
//
// The kernel is booted as a Linux arm64 `Image` (see the header below), so a
// boot loader (QEMU's built-in one, or the Raspberry Pi's firmware) loads it
// 2 MiB into RAM, places the boot image in RAM too, as an initrd, and passes
// the device tree address in x0, all with the MMU off. We start at EL2 (as on
// a Raspberry Pi, or QEMU with virtualization=on) or EL1. We drop to EL1 if
// needed (EL3, as in QEMU with secure=on, is not supported: we stop), enable
// FP/SIMD, set up the boot stack, relocate the kernel to where it was loaded,
// clear .bss, install the exception vectors and call `kernel_main(dtb)`.
//
// Until the kernel is relocated, code here may only find things relative to
// itself (`adr`, `adrp`), and it never puts an address in .text: that part
// of the kernel is the same wherever it runs.
//
// The other cores start at `secondary_start`, once the kernel is up.

// From the exception level the core started at to EL1, with FP/SIMD on. Stops
// if that was EL3. Uses x1.
.macro ENTER_EL1
    mrs     x1, CurrentEL
    lsr     x1, x1, #2
    cmp     x1, #1
    b.eq    1f
    cmp     x1, #2
    b.ne    .Lpark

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
    adr     x1, 1f
    msr     elr_el2, x1
    eret
1:
    // Enable FP/SIMD at EL1 (CPACR_EL1.FPEN = 0b11). Rust code uses NEON.
    mov     x1, #(3 << 20)
    msr     cpacr_el1, x1
    isb
    // Every core rounds alike, whatever the firmware left.
    msr     fpcr, xzr

    // If the core can (ID_AA64PFR0_EL1.DIT), have it take the same time for
    // arithmetic whatever the numbers are, which code on `Secret`s needs. It
    // stays so: exceptions keep PSTATE.DIT, and returning puts it back. Older
    // cores, such as the Cortex-A72, have no such choice.
    mrs     x1, id_aa64pfr0_el1
    ubfx    x1, x1, #48, #4
    cbz     x1, 2f
    .inst   0xd503415f              // msr dit, #1
2:
.endm

.section .text.boot, "ax"
.global _start
_start:
    // Linux arm64 Image header (Documentation/arch/arm64/booting.rst in the
    // Linux tree). Where RAM starts depends on the machine, so the kernel
    // relocates itself (below).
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

    // Only core 0 boots. The others are off until the kernel starts them
    // (`secondary_start`); should one come here, it stops.
    mrs     x1, mpidr_el1
    and     x1, x1, #0xff
    cbnz    x1, .Lpark

    ENTER_EL1

    // Two stacks: the kernel runs on SP_EL0, and exceptions are taken on
    // SP_EL1. Each has an unmapped guard page below it once the MMU is on,
    // so a kernel stack overflow faults onto a healthy stack and panics
    // cleanly instead of faulting over and over down through .bss.
    // Core 0's are the first of `STACKS` (cores.rs).
    adrp    x1, __stacks_start
    add     x1, x1, :lo12:__stacks_start
    ldr     x2, ={EXCEPTION_STACK_TOP}
    add     x2, x1, x2
    mov     sp, x2
    ldr     x2, ={STACK_TOP}
    add     x2, x1, x2
    msr     sp_el0, x2
    msr     spsel, #0

    // Relocate: the kernel is linked as a position-independent executable,
    // and .rela.dyn lists each address stored in its data (offset, type and
    // addend, 8 bytes each, for the link address). Every one is of type
    // R_AARCH64_RELATIVE; others would need symbols looked up.
    adrp    x1, __kernel_start
    ldr     x2, =__link_address
    sub     x1, x1, x2              // how far from there we are
    adrp    x2, __rela_start
    add     x2, x2, :lo12:__rela_start
    adrp    x3, __rela_end
    add     x3, x3, :lo12:__rela_end
1:  cmp     x2, x3
    b.hs    2f
    ldp     x4, x5, [x2], #16
    ldr     x6, [x2], #8
    cmp     x5, #1027               // R_AARCH64_RELATIVE
    b.ne    .Lpark
    add     x6, x6, x1
    str     x6, [x4, x1]
    b       1b
2:

    // Zero .bss (16-byte aligned by the linker script).
    adrp    x1, __bss_start
    add     x1, x1, :lo12:__bss_start
    adrp    x2, __bss_end
    add     x2, x2, :lo12:__bss_end
1:  cmp     x1, x2
    b.hs    2f
    stp     xzr, xzr, [x1], #16
    b       1b
2:
    adrp    x1, exception_vectors
    add     x1, x1, :lo12:exception_vectors
    msr     vbar_el1, x1
    isb

    mov     x0, x19
    bl      kernel_main

.Lpark:
    wfe
    b       .Lpark

// Where the firmware starts every other core (`cores::start`), as it started
// core 0: the MMU and caches off, interrupts masked, at EL2 or EL1. In x0 is
// the address of its `Start` (cores.rs), which is in memory, not only in a
// cache. It takes over core 0's translation tables and settings, and calls
// `secondary_main(core)`.
.global secondary_start
secondary_start:
    mov     x19, x0
    ENTER_EL1

    ldp     x1, x2, [x19, #{START_STACK_TOP}]       // and exception_stack_top
    mov     sp, x2
    msr     sp_el0, x1
    msr     spsel, #0

    ldp     x1, x2, [x19, #{START_MAIR}]            // and tcr
    msr     mair_el1, x1
    msr     tcr_el1, x2
    ldp     x1, x2, [x19, #{START_TTBR0}]           // and ttbr1
    msr     ttbr0_el1, x1
    msr     ttbr1_el1, x2
    ldp     x1, x0, [x19, #{START_SCTLR}]           // and core
    adrp    x2, exception_vectors
    add     x2, x2, :lo12:exception_vectors
    msr     vbar_el1, x2
    isb
    // Nothing from before the core was started may linger.
    tlbi    vmalle1
    ic      iallu
    dsb     nsh
    isb
    msr     sctlr_el1, x1
    isb

    bl      secondary_main
    b       .Lpark
