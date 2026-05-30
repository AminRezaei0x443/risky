//! Cooperative slicing + a runtime-agnostic async wrapper.
//!
//! **Experimental** — gated behind the `experimental-async` feature.
//! Not enabled by default and **not yet stable**:
//!   * The limit accounting is per-call (a `LimitState` is constructed
//!     per inner `run` invocation), so `instruction_limit` and
//!     `wall_deadline` reset between slices. Use `CancelToken` for
//!     cumulative bounds across an async run.
//!   * The exact shape of `Slice`, `run_slice`, `run_async`, and
//!     `call_async` may change before this stabilizes.
//!
//! Enable with `features = ["experimental-async"]` and brace for
//! breaking changes until the gap above is closed.
//!
//! [`Runtime::run_slice`] runs for at most `budget` retired
//! instructions and then returns control to the caller, so an async
//! host can multiplex many guests on one thread without blocking it
//! for an entire program. [`Runtime::run_async`] wraps the loop in an
//! `async fn` that yields between slices via a tiny [`YieldNow`]
//! future — no tokio dependency. An embedder that runs in a single-
//! threaded executor (or `futures::join!`) can drive many runtimes
//! concurrently.
//!
//! # Limit semantics under slicing
//!
//! `run_slice` temporarily replaces
//! [`Limits::instruction_limit`](crate::Limits::instruction_limit)
//! with the `min(saved, slice_budget)` for the duration of one slice.
//! A trip on the slice cap becomes [`Slice::BudgetExhausted`]; a trip
//! on the user's tighter limit becomes [`Slice::Done`].
//!
//! Cumulative tracking across slices is **not** preserved for
//! `instruction_limit` or `wall_deadline` — each slice's
//! [`LimitState`](crate::LimitState) starts fresh. For cumulative
//! bounds across an async run, use a shared
//! [`CancelToken`](crate::CancelToken) (whose state lives outside
//! `LimitState`) or check the bound yourself between
//! [`run_slice`](Runtime::run_slice) calls. Making the built-in
//! limits cumulative-correct is tracked as a M12 follow-up.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

#[cfg(target_arch = "aarch64")]
use crate::runtime::JitBackend;
use crate::runtime::{CallError, CallResult, CallTarget, RunOutcome, Runtime};
use crate::Module;
use risky_core::LoaderMemory;
use risky_syscall::SyscallHandler;

/// Result of one [`Runtime::run_slice`] invocation.
#[derive(Debug, Clone)]
pub enum Slice {
    /// The slice spent its budget without the guest terminating. Call
    /// `run_slice` again to resume; CPU + memory state carry over.
    BudgetExhausted,
    /// The guest finished (exited, trapped, hit a user-configured
    /// limit, or signalled the test harness). No more progress is
    /// possible without a fresh `Runtime`.
    Done(RunOutcome),
}

#[cfg(target_arch = "aarch64")]
impl<H: SyscallHandler, M: JitBackend> Runtime<H, M> {
    /// Cooperative slicing: run for up to `budget` retired
    /// instructions, then return. State persists for the next call.
    ///
    /// `budget == 0` returns `BudgetExhausted` without touching the
    /// guest.
    pub fn run_slice(&mut self, budget: u64) -> Slice {
        run_slice_inner(self, budget, |rt| rt.run_engine())
    }

    /// Async wrapper around [`run_slice`](Self::run_slice): drives the
    /// guest to completion, yielding between slices so a single
    /// async-executor thread can multiplex many runtimes. Uses a
    /// runtime-agnostic yield primitive (no tokio dependency).
    pub async fn run_async(&mut self, slice_budget: u64) -> RunOutcome {
        loop {
            match self.run_slice(slice_budget) {
                Slice::Done(o) => return o,
                Slice::BudgetExhausted => YieldNow::new().await,
            }
        }
    }

    /// Async counterpart to [`call`](Self::call). Sets up the guest
    /// call frame, then drives execution through `run_async` so the
    /// host can multiplex other guests between slices.
    pub async fn call_async(
        &mut self,
        module: &Module,
        target: CallTarget<'_>,
        args: &[u64],
        slice_budget: u64,
    ) -> Result<CallResult, CallError> {
        self.call_prepare(module, target, args)?;
        let outcome = self.run_async(slice_budget).await;
        Ok(self.call_finish(outcome))
    }
}

#[cfg(not(target_arch = "aarch64"))]
impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// Cooperative slicing: run for up to `budget` retired
    /// instructions, then return. State persists for the next call.
    pub fn run_slice(&mut self, budget: u64) -> Slice {
        run_slice_inner(self, budget, |rt| rt.run_engine())
    }

    /// Async wrapper around [`run_slice`](Self::run_slice). Uses a
    /// runtime-agnostic yield primitive.
    pub async fn run_async(&mut self, slice_budget: u64) -> RunOutcome {
        loop {
            match self.run_slice(slice_budget) {
                Slice::Done(o) => return o,
                Slice::BudgetExhausted => YieldNow::new().await,
            }
        }
    }

    /// Async counterpart to [`call`](Self::call).
    pub async fn call_async(
        &mut self,
        module: &Module,
        target: CallTarget<'_>,
        args: &[u64],
        slice_budget: u64,
    ) -> Result<CallResult, CallError> {
        self.call_prepare(module, target, args)?;
        let outcome = self.run_async(slice_budget).await;
        Ok(self.call_finish(outcome))
    }
}

fn run_slice_inner<H, M, F>(rt: &mut Runtime<H, M>, budget: u64, run: F) -> Slice
where
    H: SyscallHandler,
    M: LoaderMemory,
    F: FnOnce(&mut Runtime<H, M>) -> RunOutcome,
{
    if budget == 0 {
        return Slice::BudgetExhausted;
    }
    let saved = rt.cfg.limits.instruction_limit;
    // Tighter of: user's per-call limit, this slice's budget. `0`
    // means "unlimited" in `Limits`.
    let effective = if saved == 0 { budget } else { saved.min(budget) };
    rt.cfg.limits.instruction_limit = effective;
    let outcome = run(rt);
    rt.cfg.limits.instruction_limit = saved;

    match outcome {
        RunOutcome::LimitReached("instruction_limit") => {
            // If the user's configured limit was the tighter one, the
            // trip is the user's limit firing — surface it as Done so
            // the async loop stops resuming.
            if saved != 0 && saved <= budget {
                Slice::Done(RunOutcome::LimitReached("instruction_limit"))
            } else {
                Slice::BudgetExhausted
            }
        }
        other => Slice::Done(other),
    }
}

/// Runtime-agnostic single-shot yield: returns `Pending` the first
/// time it is polled (waking the task so it's re-polled immediately)
/// and `Ready(())` on the second poll. Identical in shape to
/// `tokio::task::yield_now`, but with no dependency.
#[derive(Default)]
struct YieldNow {
    yielded: bool,
}

impl YieldNow {
    fn new() -> Self {
        Self { yielded: false }
    }
}

impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}
