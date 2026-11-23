//! Observer hooks for a running [`Runtime`](crate::Runtime).
//!
//! Attach a [`Tracer`] with
//! [`RuntimeConfig::with_tracer`](crate::RuntimeConfig::with_tracer) or
//! [`RuntimeBuilder::tracer`](crate::RuntimeBuilder::tracer). Without one,
//! each event site costs one `Option` check.

use std::{
    collections::HashMap,
    sync::Mutex,
};

use crate::caps::{CapCheck, CapDecision};

/// One sampled native-JIT control-flow edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JitEdgeCount {
    /// Guest PC of the source block's terminating instruction.
    pub from: u64,
    /// Guest PC entered by the edge.
    pub to: u64,
    /// Number of safepoint/miss samples observed for this edge.
    pub samples: u64,
}

/// A [`Tracer`] that counts [`Tracer::on_jit_edge_sample`] events per
/// `(from, to)` edge.
///
/// Native code reports an edge only when a linked block chain exhausts its
/// budget (once per [`risky_core::JIT_LINK_BUDGET`] linked transfers) or an
/// indirect-branch cache lookup misses, so counts are samples, not totals.
/// Attach it as the runtime's tracer and call [`Self::snapshot`] after a run.
/// It records nothing unless the baseline JIT runs.
///
/// # Panics
///
/// Methods panic if the internal mutex was poisoned by a panic in another
/// thread.
#[derive(Debug, Default)]
pub struct JitEdgeProfiler {
    edges: Mutex<HashMap<(u64, u64), u64>>,
}

impl JitEdgeProfiler {
    /// The sampled edges, by descending sample count, then by `from` and
    /// `to`.
    #[must_use]
    pub fn snapshot(&self) -> Vec<JitEdgeCount> {
        let edges = self.edges.lock().expect("edge-profiler mutex poisoned");
        let mut out: Vec<_> = edges
            .iter()
            .map(|(&(from, to), &samples)| JitEdgeCount {
                from,
                to,
                samples,
            })
            .collect();
        out.sort_unstable_by(|a, b| {
            b.samples
                .cmp(&a.samples)
                .then_with(|| a.from.cmp(&b.from))
                .then_with(|| a.to.cmp(&b.to))
        });
        out
    }

    /// Total samples over all edges.
    #[must_use]
    pub fn total_samples(&self) -> u64 {
        self.edges
            .lock()
            .expect("edge-profiler mutex poisoned")
            .values()
            .sum()
    }
}

/// Receiver for runtime events.
///
/// Every method has a no-op default, so implement only the events you need.
/// Methods take `&self` and are called synchronously on the thread running
/// the guest, inside the run loop; keep them cheap and use interior
/// mutability to record. A slow or blocking hook delays the guest and is not
/// interrupted by limits. The `Send + Sync` bound lets one `Arc<dyn Tracer>`
/// serve runtimes on several threads.
///
/// ```
/// use risky_runtime::{CapCheck, CapDecision, Tracer};
/// use std::sync::atomic::{AtomicU64, Ordering};
///
/// #[derive(Default)]
/// struct DenialCounter(AtomicU64);
///
/// impl Tracer for DenialCounter {
///     fn on_cap_check(&self, _op: &CapCheck, decision: &CapDecision) {
///         if !matches!(decision, CapDecision::Allow) {
///             self.0.fetch_add(1, Ordering::Relaxed);
///         }
///     }
/// }
/// ```
pub trait Tracer: Send + Sync {
    /// The baseline JIT compiled the block at `pc` and installed it in the
    /// module's cache. `ops` is the number of guest instructions the block
    /// retires per execution (per iteration for self-loop blocks). Fires at
    /// most once per block and cache: not for cache hits, blocks loaded
    /// from the on-disk cache, failed compiles, or the losing side of a
    /// compile race. Requires `jit` on x86-64 or AArch64.
    fn on_block_compile(&self, pc: u64, ops: usize) {
        let _ = (pc, ops);
    }

    /// The JIT run loop is about to enter native code at `pc`. `hit` is
    /// `true` when this runtime had already resolved `pc`, and `false` on
    /// its first lookup in the module's shared cache (which may compile the
    /// block). Not called for transfers between linked native blocks, nor for
    /// PCs whose compile failed. Requires `jit` on x86-64 or AArch64.
    fn on_jit_dispatch(&self, pc: u64, hit: bool) {
        let _ = (pc, hit);
    }

    /// A sampled native control-flow edge from the guest PC `from` to
    /// `to`, reported when a linked block chain exhausts its budget or an
    /// indirect-branch cache lookup misses. Unlike [`Self::on_jit_dispatch`],
    /// this can report edges inside a chain of linked blocks. Requires `jit`
    /// on x86-64 or AArch64.
    fn on_jit_edge_sample(&self, from: u64, to: u64) {
        let _ = (from, to);
    }

    /// The guest executed `ECALL` in [`RunMode::Userspace`](crate::RunMode::Userspace).
    /// `nr` is `a7` and `args` are `a0..a5`. Called under every engine,
    /// before the capability check, so it also fires for calls that are then
    /// denied. Not called in test-runner mode. A tracer cannot change or
    /// veto the call.
    fn on_syscall(&self, nr: u64, args: &[u64; 6]) {
        let _ = (nr, args);
    }

    /// The run is about to return
    /// [`RunOutcome::LimitReached`](crate::RunOutcome::LimitReached)
    /// with the same `which` string.
    fn on_limit(&self, which: &str) {
        let _ = which;
    }

    /// The final capability decision for an operation, before the
    /// operation runs (or is skipped). Called once per
    /// [`Runtime::host_alloc`](crate::Runtime::host_alloc) and once per
    /// userspace syscall, including syscalls that need no capability (those
    /// report `Allow`). The decision already includes the `openat` path
    /// check and any escalation to `Halt` by
    /// [`halt_on_cap_deny`](crate::RuntimeConfig::halt_on_cap_deny).
    fn on_cap_check(&self, op: &CapCheck, decision: &CapDecision) {
        let _ = (op, decision);
    }
}

impl Tracer for JitEdgeProfiler {
    fn on_jit_edge_sample(&self, from: u64, to: u64) {
        *self
            .edges
            .lock()
            .expect("edge-profiler mutex poisoned")
            .entry((from, to))
            .or_default() += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::{JitEdgeProfiler, Tracer};

    #[test]
    fn edge_profiler_counts_and_sorts_samples() {
        let profiler = JitEdgeProfiler::default();
        profiler.on_jit_edge_sample(0x10, 0x20);
        profiler.on_jit_edge_sample(0x30, 0x40);
        profiler.on_jit_edge_sample(0x10, 0x20);
        let snapshot = profiler.snapshot();
        assert_eq!(profiler.total_samples(), 3);
        assert_eq!(snapshot[0].from, 0x10);
        assert_eq!(snapshot[0].to, 0x20);
        assert_eq!(snapshot[0].samples, 2);
    }
}
