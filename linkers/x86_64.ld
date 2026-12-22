ENTRY(_start)
OUTPUT_FORMAT(elf64-x86-64)

KERNEL_OFFSET = 0xffffffff80000000;
PHYS_OFFSET   = 0x100000; /* 1MB */

PHDRS
{
    kernel PT_LOAD FLAGS(7); /* R W E */
}

SECTIONS
{
    . = KERNEL_OFFSET + PHYS_OFFSET;

    .text : AT(ADDR(.text) - KERNEL_OFFSET) {
        *(.header)
        *(.text.boot)
        *(.text.pvh)
        *(.text .text.*)
    } :kernel

    .rodata : AT(ADDR(.rodata) - KERNEL_OFFSET) {
        *(.rodata .rodata.*)
    } :kernel

    . = ALIGN(8);
    .note.gnu.build-id : AT(ADDR(.note.gnu.build-id) - KERNEL_OFFSET) {
        __build_id_start = .;
        KEEP(*(.note.gnu.build-id))
        __build_id_end = .;
    } :kernel

    . = ALIGN(8);
    /* SUBALIGN(8): the table is 16-byte entries; with -Z min-function-alignment=64 the input sections arrive 64-aligned and the linker
     * would pad zero entries between them (ksymtab length != export count). */
    .ksymtab : AT(ADDR(.ksymtab) - KERNEL_OFFSET) SUBALIGN(8) {
        __ksymtab_start = .;
        KEEP(*(.ksymtab))
        __ksymtab_end = .;
    } :kernel

    .data : AT(ADDR(.data) - KERNEL_OFFSET) {
        *(.data .data.*)
        . = ALIGN(8);
        KEEP(*(.limine_reqs_start))
        KEEP(*(.limine_reqs))
        KEEP(*(.limine_reqs_end))
    } :kernel

    .bss : AT(ADDR(.bss) - KERNEL_OFFSET) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    } :kernel

    /DISCARD/ : {
        *(.note.pvh)
        *(.comment*)
        *(.eh_frame*)
        *(.note*)
    }
}
