//! Risky-elf: ELF64 RISC-V loader.
//!
//! Parses little-endian ELF64, validates the target, and loads `PT_LOAD`
//! segments through the guest memory interface. Exposes entry points and
//! symbols for runtime setup and guest inspection.
//!
//! Enable `linux` for Linux-style argv/envp/auxv stack setup.
//! The default loader maps guest segments without a Linux process environment.

#[cfg(feature = "linux")]
mod linux;
mod load;
mod parse;

pub use load::{HWCAP_IMAC, HWCAP_IMAFDC, LoadError, LoadOptions, LoadedImage, load_into};
pub use parse::{Elf64, ElfError, ElfSymbol};
