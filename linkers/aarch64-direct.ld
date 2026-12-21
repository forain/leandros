ENTRY(_start)
OUTPUT_FORMAT("elf64-littleaarch64", "elf64-littleaarch64", "elf64-littleaarch64")

KERNEL_VIRT = 0xffff800000000000;
KERNEL_PHYS = 0x40080000;

SECTIONS {
    . = KERNEL_VIRT + KERNEL_PHYS;

    .text : AT(KERNEL_PHYS) {
        __text_start = .;
        /* The entry stub must be the first thing in the image.
         *
         * QEMU's -kernel loads this as an ELF and branches to e_entry, so the
         * position of _start inside .text never mattered there. The Raspberry
         * Pi firmware does not parse ELF: it copies the flat binary produced by
         * objcopy to `kernel_address` and branches to its first byte. With
         * .text.boot left to fall out of the generic *(.text*) glob below,
         * _start landed 0xbf8 bytes in and the firmware jumped into
         * __exception_vectors instead — a silent hang with no output at all,
         * since nothing had configured VBAR_EL1 or the stack yet.
         *
         * KEEP so --gc-sections cannot drop it: nothing references _start. */
        KEEP(*(.text.boot))
        KEEP(*(.boot))
        . = ALIGN(2048);
        *(.text*)
        . = ALIGN(4096);
        __text_end = .;
    }

    .rodata : AT(ADDR(.rodata) - KERNEL_VIRT) {
        __rodata_start = .;
        *(.rodata*)
        /* No PHDRS here: a standalone SHT_NOTE section gets its own PT_LOAD
         * in lld, so the build-id note lives inside .rodata. The symbols
         * still delimit it. */
        . = ALIGN(8);
        __build_id_start = .;
        KEEP(*(.note.gnu.build-id))
        __build_id_end = .;
    }

    /* SUBALIGN(8): the table is 16-byte entries; with -Z min-function-alignment=64 the input sections arrive 64-aligned and the linker
     * would pad zero entries between them (ksymtab length != export count). Contiguous with .rodata, no program header of its own. */
    . = ALIGN(8);
    .ksymtab : AT(ADDR(.ksymtab) - KERNEL_VIRT) SUBALIGN(8) {
        __ksymtab_start = .;
        KEEP(*(.ksymtab))
        __ksymtab_end = .;
    }
    . = ALIGN(4096);
    __rodata_end = .;


    .data : AT(ADDR(.data) - KERNEL_VIRT) {
        __data_start = .;
        *(.data*)
        . = ALIGN(8);
        KEEP(*(.limine_requests_start))
        KEEP(*(.limine_requests))
        KEEP(*(.limine_requests_end))
        . = ALIGN(4096);
        __data_end = .;
    }

    .bss : AT(ADDR(.bss) - KERNEL_VIRT) {
        . = ALIGN(8);
        __bss_start = .;
        *(.bss*)
        . = ALIGN(8);
        __bss_end = .;
        . = ALIGN(4096);
    }

    __end = .;
    __kernel_end = .;

    /DISCARD/ : {
        *(.comment*)
        *(.eh_frame*)
        *(.gcc_except_table*)
        *(.note*)
        *(.rel.eh_frame*)
    }
}
