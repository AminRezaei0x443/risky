//! Experimental cooperative slicing (`experimental-async` feature).
//!
//! The public contract is documented on [`Runtime::run_slice`],
//! [`Runtime::run_async`], [`Runtime::call_async`], and [`Slice`].

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::Module;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
use crate::runtime::JitBackend;
use crate::runtime::{CallError, CallResult, CallTarget, RunOutcome, Runtime};
use risky_core::LoaderMemory;
use risky_core::host::SyscallHandler;

/// Result of [`Runtime::run_slice`]. Experimental; requires the
/// `experimental-async` feature.
#[derive(Debug, Clone)]
pub enum Slice {
    /// The slice's instruction budget was used up (or the budget was 0).
    /// CPU and memory state are kept; call `run_slice` again to continue.
    BudgetExhausted,
    /// The run returned any other outcome, including a limit from the
    /// runtime's own [`Limits`](crate::Limits). As with the non-sliced run
    /// methods, the runtime can be run again after, for example,
    /// [`Runtime::reset_limits`].
    Done(RunOutcome),
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler, M: JitBackend> Runtime<H, M> {
    /// Run for about `budget` more retired instructions with the configured
    /// engine, then return. Experimental; requires the
    /// `experimental-async` feature.
    ///
    /// For the duration of the call, `instruction_limit` is lowered to
    /// `min(configured limit, retired so far + budget)` (a configured 0 counts
    /// as unlimited) and restored afterwards. Reaching that slice cap returns
    /// [`Slice::BudgetExhausted`]; reaching the configured limit, or any other
    /// outcome, returns [`Slice::Done`]. All other limits, and the cumulative
    /// counters, apply across slices.
    ///
    /// The budget is enforced at engine checkpoints, so a slice can retire
    /// more than `budget` instructions under the predecoded interpreter or
    /// the JIT, and a blocking syscall blocks the calling thread. `budget ==
    /// 0` returns `BudgetExhausted` without running the guest.
    pub fn run_slice(&mut self, budget: u64) -> Slice {
        run_slice_inner(self, budget, |rt| rt.run_engine())
    }

    /// Run to an outcome in slices of `slice_budget` instructions,
    /// yielding to the executor between slices. Experimental; requires the
    /// `experimental-async` feature.
    ///
    /// Each slice runs synchronously inside `poll` (see
    /// [`run_slice`](Self::run_slice)); the future yields by waking itself
    /// and returning `Pending` once, so it works with any executor. This
    /// interleaves guests on one thread but does not make blocking host
    /// calls asynchronous.
    ///
    /// A `slice_budget` of 0 is treated as 1, so the future always makes
    /// progress and completes when the run does.
    pub async fn run_async(&mut self, slice_budget: u64) -> RunOutcome {
        loop {
            match self.run_slice(slice_budget.max(1)) {
                Slice::Done(o) => return o,
                Slice::BudgetExhausted => YieldNow::new().await,
            }
        }
    }

    /// [`call`](Self::call) driven by [`run_async`](Self::run_async).
    /// Experimental; requires the `experimental-async` feature.
    ///
    /// Sets up the call frame as `call` does, then runs in slices of
    /// `slice_budget` instructions (0 is treated as 1).
    ///
    /// # Errors
    ///
    /// [`CallError::UnknownSymbol`] as for `call`.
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
    /// Run for about `budget` more retired instructions with the configured
    /// engine, then return. Experimental; requires the
    /// `experimental-async` feature.
    ///
    /// For the duration of the call, `instruction_limit` is lowered to
    /// `min(configured limit, retired so far + budget)` (a configured 0 counts
    /// as unlimited) and restored afterwards. Reaching that slice cap returns
    /// [`Slice::BudgetExhausted`]; reaching the configured limit, or any other
    /// outcome, returns [`Slice::Done`]. All other limits, and the cumulative
    /// counters, apply across slices.
    ///
    /// The budget is enforced at engine checkpoints, so a slice can retire
    /// more than `budget` instructions under the predecoded interpreter or
    /// the JIT, and a blocking syscall blocks the calling thread. `budget ==
    /// 0` returns `BudgetExhausted` without running the guest.
    pub fn run_slice(&mut self, budget: u64) -> Slice {
        run_slice_inner(self, budget, |rt| rt.run_engine())
    }

    /// Run to an outcome in slices of `slice_budget` instructions,
    /// yielding to the executor between slices. Experimental; requires the
    /// `experimental-async` feature.
    ///
    /// Each slice runs synchronously inside `poll` (see
    /// [`run_slice`](Self::run_slice)); the future yields by waking itself
    /// and returning `Pending` once, so it works with any executor. This
    /// interleaves guests on one thread but does not make blocking host
    /// calls asynchronous.
    ///
    /// A `slice_budget` of 0 is treated as 1, so the future always makes
    /// progress and completes when the run does.
    pub async fn run_async(&mut self, slice_budget: u64) -> RunOutcome {
        loop {
            match self.run_slice(slice_budget.max(1)) {
                Slice::Done(o) => return o,
                Slice::BudgetExhausted => YieldNow::new().await,
            }
        }
    }

    /// [`call`](Self::call) driven by [`run_async`](Self::run_async).
    /// Experimental; requires the `experimental-async` feature.
    ///
    /// Sets up the call frame as `call` does, then runs in slices of
    /// `slice_budget` instructions (0 is treated as 1).
    ///
    /// # Errors
    ///
    /// [`CallError::UnknownSymbol`] as for `call`.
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
    // lifetime. Bound this slice's cumulative cap to the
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
