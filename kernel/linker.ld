/*
 * Squire kernel layout for QEMU's aarch64 `virt` machine.
 *
 * RAM starts at 0x4000_0000. The kernel boots as a Linux arm64 Image (see
 * boot.s), which boot loaders place 2 MiB into RAM, so it is linked there.
 *
 * Sections are page aligned so the MMU can map code read-only and
 * executable and everything else non-executable (see mmu.rs).
 */
ENTRY(_start)

STACK_SIZE = 512K;

SECTIONS
{
    . = 0x40200000;
    __kernel_start = .;

    .text : {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }
    . = ALIGN(4096);
    __text_end = .;

    .rodata : ALIGN(4096) {
        __rodata_start = .;
        *(.rodata .rodata.*)
    }
    . = ALIGN(4096);
    __rodata_end = .;

    .data : ALIGN(4096) {
        __data_start = .;
        *(.data .data.*)
    }

    .bss (NOLOAD) : ALIGN(16) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    /*
     * Boot stack for the first core, with an unmapped guard page below it
     * so an overflow faults instead of corrupting .bss.
     */
    .stack (NOLOAD) : ALIGN(4096) {
        __stack_guard = .;
        . += 4096;
        __stack_bottom = .;
        . += STACK_SIZE;
        __stack_top = .;
    }

    . = ALIGN(4096);
    __kernel_end = .;
    /* For the Image header: how much memory the loaded kernel occupies. */
    __image_size = __kernel_end - __kernel_start;

    /DISCARD/ : {
        *(.comment)
        *(.note .note.*)
        *(.eh_frame .eh_frame_hdr)
    }
}
