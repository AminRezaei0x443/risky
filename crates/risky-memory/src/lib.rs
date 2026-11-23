//! Guest memory backends with bounds and permission checks.
//!
//! [`ContigArena`] stores guest bytes in one contiguous allocation and tracks
//! permissions by region. It is the default runtime backend.
//!
//! With the `sparse` feature, `SparsePages` stores independently allocated 4 KiB
//! pages and supports copy-on-write cloning. Both backends implement
//! [`GuestMemory`] and the loader mapping contract.

pub mod arena;
#[cfg(feature = "sparse")]
pub mod sparse;

pub use arena::{ArenaSnapshot, ContigArena};
pub use risky_core::{GuestMemory, MemFault, Perm};
#[cfg(feature = "sparse")]
pub use sparse::SparsePages;
