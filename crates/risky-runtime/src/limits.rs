//! Per-run resource limits + cancellation.
//!
//! Checked at block boundaries (every instruction in the reference
//! interpreter; every basic block in faster engines). Default values are
//! deliberately generous; embedders tighten them for sandbox profiles.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Resource limits.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Maximum retired instructions. 0 = unlimited.
    pub instruction_limit: u64,
    /// Maximum syscall invocations. 0 = unlimited.
    pub syscall_limit: u64,
    /// Maximum total bytes written via `write`/`writev`. 0 = unlimited.
    pub output_byte_limit: u64,
    /// Wall-clock deadline relative to run start. None = unlimited.
    pub wall_deadline: Option<Duration>,
    /// Optional cancel token. When set, the run loop returns
    /// `LimitReached("cancelled")` at the next block boundary.
    pub cancel: Option<CancelToken>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            instruction_limit: 1_000_000_000,
            syscall_limit: 0,
            output_byte_limit: 0,
            wall_deadline: None,
            cancel: None,
        }
    }
}

/// Cooperative cancellation token — share via clone across threads, call
/// `.cancel()` to signal.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// Build a fresh, not-yet-cancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// Mark the token as cancelled. Visible to every clone.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Has the token been cancelled?
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Running totals tracked by the run loop; compared against [`Limits`].
#[derive(Clone, Debug)]
pub struct LimitState {
    /// Retired guest instructions.
    pub retired: u64,
    /// Syscalls dispatched.
    pub syscalls: u64,
    /// Bytes written via `write`/`writev`.
    pub output_bytes: u64,
    /// Wall-clock start for `wall_deadline` accounting.
    pub start: Instant,
}

impl LimitState {
    /// Fresh state — all counters zero, `start` set to `Instant::now()`.
    #[must_use]
    pub fn new() -> Self {
        Self { retired: 0, syscalls: 0, output_bytes: 0, start: Instant::now() }
    }

    /// Returns the name of the first exceeded limit, or `None`.
    #[inline]
    pub fn check(&self, limits: &Limits) -> Option<&'static str> {
        if limits.instruction_limit != 0 && self.retired >= limits.instruction_limit {
            return Some("instruction_limit");
        }
        if limits.syscall_limit != 0 && self.syscalls >= limits.syscall_limit {
            return Some("syscall_limit");
        }
        if limits.output_byte_limit != 0 && self.output_bytes >= limits.output_byte_limit {
            return Some("output_byte_limit");
        }
        if let Some(d) = limits.wall_deadline
            && self.start.elapsed() >= d
        {
            return Some("wall_deadline");
        }
        if let Some(c) = &limits.cancel
            && c.is_cancelled()
        {
            return Some("cancelled");
        }
        None
    }
}

impl Default for LimitState {
    fn default() -> Self {
        Self::new()
    }
}
