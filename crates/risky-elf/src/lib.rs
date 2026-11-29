//! Parser and loader for little-endian RISC-V ELF64 executables.
//!
//! [`Elf64::parse`] checks the ELF header (class, byte order, machine, and
//! type). The [`Elf64`] methods then read the program headers, section
//! headers, and symbol tables on demand, checking each table's bounds against
//! the input. [`load_into`] maps the `PT_LOAD` segments and the TLS block
//! into any [`LoaderMemory`] backend, copies their file contents, and returns
//! the entry point and initial register values as a [`LoadedImage`].
//!
//! Only statically linked images are supported: `ET_DYN` images are loaded
//! at their link-time addresses, and relocations and `PT_INTERP` are
//! ignored.
//!
//! # Features
//!
//! - `linux`: lets [`LoadOptions::setup_linux_stack`] map a stack and write
//!   the Linux initial process stack (argc, argv, envp, auxiliary vector).
//!   Without it, requesting a stack fails with [`LoadError::LinuxDisabled`].
//!
//! [`LoaderMemory`]: risky_core::LoaderMemory

#![warn(missing_docs)]

#[cfg(feature = "linux")]
mod linux;
mod load;
mod parse;

pub use load::{HWCAP_IMAC, HWCAP_IMAFDC, LoadError, LoadOptions, LoadedImage, load_into};
pub use parse::{Elf64, ElfError, ElfSymbol};
