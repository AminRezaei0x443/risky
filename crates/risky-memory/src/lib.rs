//! risky-memory: guest memory backends.
//!
//! Two backends, both implementing `risky_core::GuestMemory`:
//!
//! * [`ContigArena`] — single byte vector with per-region permission
//!   tracking + last-matched region cache. Fastest for small programs
//!   that fit in one contiguous arena; default for the runtime.
//! * [`SparsePages`] — 4 KiB pages indexed by guest page number, lazily
//!   allocated. Supports `mmap` at arbitrary high guest addresses. Per
//!   DESIGN-v1, Runtime integration is M4 work; M3 ships SparsePages
//!   as a tested-in-isolation backend.

pub mod arena;
#[cfg(feature = "sparse")]
pub mod sparse;

pub use arena::{ArenaSnapshot, ContigArena};
pub use risky_core::{GuestMemory, MemFault, Perm};
#[cfg(feature = "sparse")]
pub use sparse::SparsePages;
