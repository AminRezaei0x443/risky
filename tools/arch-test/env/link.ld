/* Risky riscv-arch-test layout: everything inside one RAM window at the
 * riscv-tests base (0x80000000), which is also Sail's default RAM base.
 *
 * The reference platform (Sail, a bare-metal hart) has no page permissions,
 * and Zifencei/Fencei.S stores an instruction into its own code before
 * FENCE.I. Risky enforces ELF segment flags, so the whole image is one
 * PT_LOAD with R|W|X (FLAGS(7)) to model that flat memory. */
OUTPUT_ARCH( "riscv" )
ENTRY(rvtest_entry_point)

PHDRS
{
  ram PT_LOAD FLAGS(7);
}

SECTIONS
{
  . = 0x80000000;
  .text.init : { *(.text.init) } :ram
  . = ALIGN(0x1000);
  .tohost : { *(.tohost) } :ram
  . = ALIGN(0x1000);
  .text : { *(.text) } :ram
  . = ALIGN(0x1000);
  .data : { *(.data) } :ram
  .data.string : { *(.data.string) } :ram
  .bss : { *(.bss) } :ram
  _end = .;
}
