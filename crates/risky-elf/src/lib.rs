//! risky-elf: ELF64 RISC-V loader.
//!
//! M0: parse ELF64 LSB, validate machine/class/endian, map `PT_LOAD`
//! segments into a `ContigArena` (from `risky-memory`), surface entry
//! point and a symbol map (for riscv-tests `tohost`/`fromhost`
//! detection).
//!
//! Enable `linux` for Linux-style argv/envp/auxv stack setup.
//! The default loader maps guest segments without a Linux process environment.

#[cfg(feature = "linux")]
mod linux;
mod load;
mod parse;

pub use load::{HWCAP_IMAC, HWCAP_IMAFDC, LoadError, LoadOptions, LoadedImage, load_into};
pub use parse::{Elf64, ElfError, ElfSymbol};
