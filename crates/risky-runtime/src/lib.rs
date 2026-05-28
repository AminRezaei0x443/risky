//! risky-runtime: Module, Runtime, builder, run loop.
//!
//! M0 wires the reference interpreter ([`risky_core::step`]) to
//! [`risky_memory::ContigArena`] and [`risky_syscall::SyscallHandler`].
//! Engines, sparse pages, snapshots, and cancellation land in later
//! milestones.

#[cfg(target_arch = "aarch64")]
mod jit;
mod limits;
mod module;
mod runtime;

pub use limits::{CancelToken, LimitState, Limits};
pub use module::{Module, ModuleConfig};
pub use runtime::{
    CALL_RETURN_SENTINEL, CallError, CallResult, CallTarget, Engine, HeapLayout, RunMode,
    RunOutcome, Runtime, RuntimeConfig, Snapshot,
};
pub use risky_core::{ExitReason, Trap};
pub use risky_syscall::{LinuxLike, SyscallHandler};

/// Diagnostic surface for the JIT block cache — used by the M8
/// profiling spike to inspect per-block host-bytes/guest-ops ratios.
#[cfg(target_arch = "aarch64")]
pub use jit::BlockStat;
