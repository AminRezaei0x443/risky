//! risky-runtime: Module, Runtime, builder, run loop.
//!
//! M0 wires the reference interpreter ([`risky_core::step`]) to
//! [`risky_memory::ContigArena`] and [`risky_syscall::SyscallHandler`].
//! Engines, sparse pages, snapshots, and cancellation land in later
//! milestones.

mod module;
mod runtime;

pub use module::{Module, ModuleConfig};
pub use runtime::{RunMode, RunOutcome, Runtime, RuntimeConfig};
pub use risky_core::{ExitReason, Trap};
pub use risky_syscall::{LinuxLike, SyscallHandler};
