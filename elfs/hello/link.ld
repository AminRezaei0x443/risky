ENTRY(_start)

SECTIONS
{
    . = 0x00010000;

    .text : { *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) }
    .data : { *(.data .data.*) }
    .bss : { *(.bss .bss.*) *(COMMON) }

    /DISCARD/ : { *(.comment) *(.note.*) *(.riscv.attributes) *(.eh_frame) }
}
