/*
 * Squire kernel layout for QEMU's aarch64 `virt` machine.
 *
 * RAM starts at 0x4000_0000. When QEMU boots an ELF with `-kernel`, it puts
 * the device tree blob (1 MiB) at the start of RAM, but only if it fits below
 * the kernel; otherwise it silently skips it. So the kernel is linked 2 MiB
 * into RAM, which also keeps it 2 MiB aligned for block mappings later.
 */
ENTRY(_start)

SECTIONS
{
    . = 0x40200000;
    __kernel_start = .;

    .text : {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }

    .rodata : ALIGN(16) {
        *(.rodata .rodata.*)
    }

    .data : ALIGN(16) {
        *(.data .data.*)
    }

    .bss (NOLOAD) : ALIGN(16) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    /* Boot stack for the first core. */
    .stack (NOLOAD) : ALIGN(4096) {
        __stack_bottom = .;
        . += 64K;
        __stack_top = .;
    }

    . = ALIGN(4096);
    __kernel_end = .;

    /DISCARD/ : {
        *(.comment)
        *(.note .note.*)
        *(.eh_frame .eh_frame_hdr)
    }
}
