//! Guest memory backends with bounds and permission checks.
//!
//! [`ContigArena`] backs one guest address window with a single contiguous host
//! allocation and tracks permissions per mapped region. It is the default
//! runtime backend.
//!
//! With the `sparse` feature, `SparsePages` stores independently allocated
//! 4 KiB pages with per-page permissions and supports copy-on-write cloning.
//!
//! Both backends implement [`GuestMemory`] (permission-checked guest access)
//! and [`risky_core::LoaderMemory`] (mapping plus a permission-bypassing write
//! for loaders). A typed access (`read_u*`, `write_u*`, `fetch_u*`) that
//! faults leaves memory unchanged. Neither backend overrides the
//! [`GuestMemory::write_bytes`] default, which writes one byte at a time, so a
//! `write_bytes` call that faults part way leaves the bytes before the fault
//! written.
//!
//! Methods named `*_unchecked`, `as_mut_slice`, and the [`LoaderMemory`]
//! write ignore guest permissions; call them only from trusted host code,
//! never on behalf of a guest request.
//!
//! [`LoaderMemory`]: risky_core::LoaderMemory

#![warn(missing_docs)]

pub mod arena;
mod regions;
#[cfg(feature = "sparse")]
pub mod sparse;

pub use arena::{ArenaSnapshot, ContigArena, MAX_REGIONS};
pub use risky_core::{GuestMemory, MemFault, Perm};
#[cfg(feature = "sparse")]
pub use sparse::SparsePages;
