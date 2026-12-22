ENTRY(_start)
OUTPUT_FORMAT("elf64-littleaarch64", "elf64-littleaarch64", "elf64-littleaarch64")

PHDRS
{
    kernel PT_LOAD FLAGS(7); /* R W E */
}

KERNEL_OFFSET = 0xffffffff80000000;
PHYS_OFFSET   = 0x40080000;

SECTIONS
{
    . = KERNEL_OFFSET + PHYS_OFFSET;

    .text : AT(ADDR(.text) - KERNEL_OFFSET) {
        __text_start = .;
        KEEP(*(.text.boot))
        *(.text .text.*)
        __text_end = .;
    } :kernel

    . = ALIGN(4K);

    .rodata : AT(ADDR(.rodata) - KERNEL_OFFSET) {
        __rodata_start = .;
        *(.rodata .rodata.*)
        __rodata_end = .;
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

    . = ALIGN(4K);

    /* ── Limine Revision 6 Requests ───────────────────────────────────────── */
    .limine_reqs : AT(ADDR(.limine_reqs) - KERNEL_OFFSET) {
        . = ALIGN(8);
        KEEP(*(.limine_reqs_start))
        KEEP(*(.limine_reqs))
        KEEP(*(.limine_reqs_end))
    } :kernel

    . = ALIGN(4K);

    .data : AT(ADDR(.data) - KERNEL_OFFSET) {
        __data_start = .;
        *(.data .data.*)
        *(.got .got.*)
        __data_end = .;
    } :kernel

    .bss : AT(ADDR(.bss) - KERNEL_OFFSET) {
        . = ALIGN(8);
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(8);
        __bss_end = .;
    } :kernel

    /DISCARD/ : {
        *(.comment*)
        *(.eh_frame*)
    }
}
