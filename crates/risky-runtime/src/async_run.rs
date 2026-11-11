//! Cooperative slicing + a runtime-agnostic async wrapper.
//!
//! **Experimental** — gated behind the `experimental-async` feature.
//! Not enabled by default; the public surface (`Slice`, `run_slice`,
//! `run_async`, `call_async`) is not yet stable and may change before
//! it graduates. Enable with `features = ["experimental-async"]` and
//! brace for breaking changes.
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
//! `run_slice` temporarily caps `Limits::instruction_limit` at
//! `min(user_limit, cumulative_retired + slice_budget)` for the
//! duration of one slice. A trip on the slice cap becomes
//! [`Slice::BudgetExhausted`]; a trip on the user's overall cap
//! becomes [`Slice::Done`]. The cumulative counters live on
//! [`Runtime`] (see [`Runtime::limit_state`]), so every limit the
//! user configures applies across slices, not per-slice.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::Module;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
use crate::runtime::JitBackend;
use crate::runtime::{CallError, CallResult, CallTarget, RunOutcome, Runtime};
use risky_core::LoaderMemory;
use risky_core::host::SyscallHandler;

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

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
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

#[cfg(not(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64"))))]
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
    // `instruction_limit` caps cumulative retired across the Runtime's
    // lifetime (M12.7). Bound this slice's cumulative cap to the
    // smaller of the user's overall cap and "current retired + slice
    // budget."  `0` means "unlimited" in `Limits`.
    let cumulative_now = rt.limit_state().retired;
    let slice_cap = cumulative_now.saturating_add(budget);
    let effective = if saved == 0 {
        slice_cap
    } else {
        saved.min(slice_cap)
    };
    rt.cfg.limits.instruction_limit = effective;
    let outcome = run(rt);
    rt.cfg.limits.instruction_limit = saved;

    match outcome {
        RunOutcome::LimitReached("instruction_limit") => {
            // The trip was the user's overall cap iff the cumulative
            // retired reached `saved`. Otherwise it was the slice's
            // local cap firing — async loop resumes.
            let cumulative_after = rt.limit_state().retired;
            if saved != 0 && cumulative_after >= saved {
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
