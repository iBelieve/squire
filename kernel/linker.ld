/*
 * Squire kernel layout.
 *
 * The kernel boots as a Linux arm64 Image (see boot.s), which boot loaders
 * place 2 MiB into RAM. It is linked for QEMU's `virt` machine, where RAM
 * starts at 0x4000_0000, so that a debugger finds its symbols there, but as
 * a position-independent executable: elsewhere it relocates itself.
 *
 * Sections are page aligned so the MMU can map code read-only and
 * executable and everything else non-executable (see mmu.rs).
 */
ENTRY(_start)

__link_address = 0x40200000;

SECTIONS
{
    . = __link_address;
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
    /* Where the kernel's data holds addresses, for boot.s to relocate. */
    .rela.dyn : ALIGN(8) {
        __rela_start = .;
        *(.rela .rela.*)
        __rela_end = .;
    }
    /* What else the linker writes for a dynamic loader; nothing reads it. */
    .dynamic : { *(.dynamic) }
    .dynsym : { *(.dynsym) }
    .dynstr : { *(.dynstr) }
    .hash : { *(.hash) }
    .gnu.hash : { *(.gnu.hash) }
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

    /* Each core's stacks (`STACKS` in cores.rs). */
    .stacks (NOLOAD) : ALIGN(4096) {
        __stacks_start = .;
        KEEP(*(.stacks))
        __stacks_end = .;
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
