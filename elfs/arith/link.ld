/* Minimal linker script for a risky-hosted RV64I binary.
   Layout:
     0x00010000  .text   (entry: _start)
     ...         .rodata .data .bss
   The risky runtime maps the stack at the top of the arena, so we don't
   declare a stack region here. */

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
