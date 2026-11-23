//! Execution limits and cooperative cancellation.
//!
//! Counters are cumulative over a runtime's lifetime and are checked only at
//! engine checkpoints; see the crate-level "Limits" section for checkpoint
//! frequency and overshoot.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Execution limits for a [`Runtime`](crate::Runtime).
///
/// A run returns [`RunOutcome::LimitReached`](crate::RunOutcome::LimitReached)
/// with the limit's field name when a checkpoint finds its counter at or past
/// the limit. Counters accumulate across runs until
/// [`Runtime::reset_limits`](crate::Runtime::reset_limits). Checks happen only
/// at engine checkpoints, so accelerated engines can retire more instructions
/// than `instruction_limit` before stopping, and no limit interrupts a
/// blocking syscall handler.
///
/// The default limits retired instructions to 10^9 and leaves the other
/// limits unset. Set explicit, finite limits for untrusted guests.
///
/// ```
/// use risky_runtime::{CancelToken, LimitState, Limits};
/// use std::time::Duration;
///
/// let cancel = CancelToken::new();
/// let limits = Limits {
///     instruction_limit: 1_000,
///     syscall_limit: 100,
///     wall_deadline: Some(Duration::from_secs(5)),
///     cancel: Some(cancel.clone()),
///     ..Limits::default()
/// };
///
/// let mut state = LimitState::new();
/// assert_eq!(state.check(&limits), None);
/// state.retired = 1_000; // limits are inclusive: reaching the value stops
/// assert_eq!(state.check(&limits), Some("instruction_limit"));
///
/// state.retired = 0;
/// cancel.cancel(); // e.g. from another thread
/// assert_eq!(state.check(&limits), Some("cancelled"));
/// ```
#[derive(Clone, Debug)]
pub struct Limits {
    /// Stop once this many instructions have retired. 0 = unlimited.
    /// Fused instruction pairs in the predecoded interpreter count as two.
    pub instruction_limit: u64,
    /// Stop once this many `ECALL`s have been handled in
    /// [`RunMode::Userspace`](crate::RunMode::Userspace), counting calls the
    /// capability gate denied. 0 = unlimited. The call that reaches the limit
    /// is still dispatched, so at most this many syscalls run.
    pub syscall_limit: u64,
    /// Cap on bytes the guest writes to standard output and standard error
    /// with `write` or `writev`. 0 = unlimited.
    ///
    /// Checked before each such call is dispatched: a call that would take
    /// [`LimitState::output_bytes`] past the limit is not executed, and the
    /// run ends with `RunOutcome::LimitReached("output_byte_limit")`. Writes
    /// to other descriptors, such as files in a virtual filesystem, are not
    /// counted.
    pub output_byte_limit: u64,
    /// Stop once this much wall time has elapsed since the counters were
    /// last reset: runtime construction, [`Runtime::reset_limits`](crate::Runtime::reset_limits),
    /// or a snapshot reset. It is not measured from the start of each run.
    /// `None` = unlimited.
    pub wall_deadline: Option<Duration>,
    /// Stop at the next checkpoint after [`CancelToken::cancel`] is
    /// called. The token stays cancelled; remove or replace it (through
    /// [`Runtime::limits_mut`](crate::Runtime::limits_mut)) to run again.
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

/// Cooperative cancellation flag shared by clones.
///
/// Cancelling is observed by a running guest at its next limit checkpoint,
/// not immediately, and never while a syscall handler is blocked. Clones share
/// one flag; there is no way to clear it.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A new token that is not cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// Set the flag for this token and every clone. Idempotent.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) has been called on this token or
    /// a clone.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Cumulative counters compared against [`Limits`]. Read a runtime's
/// counters with [`Runtime::limit_state`](crate::Runtime::limit_state).
#[derive(Clone, Debug)]
pub struct LimitState {
    /// Retired guest instructions.
    pub retired: u64,
    /// `ECALL`s handled in userspace mode, including denied ones.
    pub syscalls: u64,
    /// Bytes written to standard output and standard error, as reported by
    /// the handler's return values.
    pub output_bytes: u64,
    /// Start of the `wall_deadline` interval.
    pub start: Instant,
}

impl LimitState {
    /// All counters zero and `start` set to `Instant::now()`.
    #[must_use]
    pub fn new() -> Self {
        Self { retired: 0, syscalls: 0, output_bytes: 0, start: Instant::now() }
    }

    /// The first limit whose counter has reached its configured value, or
    /// `None`. Limits are checked in field order: `"instruction_limit"`,
    /// `"syscall_limit"`, `"output_byte_limit"`, `"wall_deadline"`,
    /// `"cancelled"`. A limit of 0 or `None` is skipped.
    #[inline]
    pub fn check(&self, limits: &Limits) -> Option<&'static str> {
        if limits.instruction_limit != 0 && self.retired >= limits.instruction_limit {
            return Some("instruction_limit");
        }
        if limits.syscall_limit != 0 && self.syscalls >= limits.syscall_limit {
            return Some("syscall_limit");
        }
        if limits.output_byte_limit != 0 && self.output_bytes > limits.output_byte_limit {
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
