//! risky-elf: ELF64 RISC-V loader.
//!
//! M0: parse ELF64 LSB, validate machine/class/endian, map `PT_LOAD`
//! segments into a `ContigArena` (from `risky-memory`), surface entry
//! point and a symbol map (for riscv-tests `tohost`/`fromhost`
//! detection).
//!
//! Linux-style argv/envp/auxv stack setup lands in M1 with full musl
//! compatibility; M0 ships a minimal placeholder.

mod parse;
mod load;

pub use load::{HWCAP_IMAC, HWCAP_IMAFDC, LoadError, LoadOptions, LoadedImage, load_into};
pub use parse::{Elf64, ElfError, ElfSymbol};
