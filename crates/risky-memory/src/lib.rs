//! risky-memory: guest memory backends.
//!
//! M0 ships [`ContigArena`]: a single byte vector with per-region
//! permission tracking. Sparse pages land in M3.

pub mod arena;

pub use arena::ContigArena;
pub use risky_core::{GuestMemory, MemFault, Perm};
