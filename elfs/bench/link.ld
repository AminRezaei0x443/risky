ENTRY(_start)

/* Each PT_LOAD segment lands in its own page so ELF loaders that
 * place sections page-aligned (e.g. ckb-vm) don't overwrite earlier
 * segments when populating later ones. The risky loader doesn't care
 * (it coalesces overlapping page ranges then populates), but cross-VM
 * portability needs this. */
SECTIONS
{
    . = 0x00010000;

    .text   : ALIGN(0x1000) { *(.text .text.*) }
    .rodata : ALIGN(0x1000) { *(.rodata .rodata.*) }
    .data   : ALIGN(0x1000) { *(.data .data.*) }
    .bss    : ALIGN(0x1000) { *(.bss .bss.*) *(COMMON) }

    /DISCARD/ : { *(.comment) *(.note.*) *(.riscv.attributes) *(.eh_frame) }
}
