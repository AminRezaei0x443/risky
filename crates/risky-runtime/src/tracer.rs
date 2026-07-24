//! Pluggable observability hooks for a running [`crate::Runtime`].
//!
//! A `Tracer` receives notifications about interesting execution
//! events: JIT block compiles, JIT dispatch hits/misses, syscall
//! dispatch, and resource-limit trips. It is **off by default** —
//! attach one per-Runtime via
//! [`RuntimeConfig::with_tracer`](crate::RuntimeConfig::with_tracer).
//!
//! All methods take `&self` and have no-op defaults, so an embedder
//! implements only the events it cares about and uses interior
//! mutability (atomics, a `Mutex`, a channel) to record them. The
//! `Send + Sync` bound lets the same tracer be shared across the
//! threads that run instances of a `Module`.
//!
//! Hooks fire on the hot path, so keep implementations cheap; when no
//! tracer is attached the cost is a single `Option` check per event
//! site.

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

/// Low-overhead JIT edge profiler.
///
/// Generated code samples only at an already-required linked-chain
/// safepoint (once per [`risky_core::JIT_LINK_BUDGET`] linked blocks) and on
/// an indirect-cache miss that already returns to Rust. Consequently no
/// counter, atomic, or callback is added to the normal linked-edge path.
/// Attach this as a normal [`Tracer`] and call [`Self::snapshot`] after a run.
#[derive(Debug, Default)]
pub struct JitEdgeProfiler {
    edges: Mutex<HashMap<(u64, u64), u64>>,
}

impl JitEdgeProfiler {
    /// Snapshot sampled edges in descending sample-count order.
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

    /// Total number of sampled edges, including repeats.
    #[must_use]
    pub fn total_samples(&self) -> u64 {
        self.edges
            .lock()
            .expect("edge-profiler mutex poisoned")
            .values()
            .sum()
    }
}

/// Observability callback sink. Implementations should be cheap on
/// the hot path; when no tracer is attached the cost is a single
/// `Option` check per event site.
///
/// Implementors get a no-op default for every method, so a tracer
/// only overrides the events it cares about. Returned tracers are
/// `Arc`'d and shared across runtimes via
/// [`RuntimeBuilder::tracer`](crate::RuntimeBuilder::tracer).
pub trait Tracer: Send + Sync {
    /// A basic block was freshly compiled to native code and installed
    /// in the shared JIT cache. `ops` is the guest instruction count
    /// the block retires per invocation (per-iteration for self-loop
    /// blocks). Fires once per `(Module, start_pc)` that actually
    /// compiles; cache hits do not refire it. aarch64 + JIT engine
    /// only.
    fn on_block_compile(&self, pc: u64, ops: usize) {
        let _ = (pc, ops);
    }

    /// A JIT dispatch resolved the block at `pc`. `hit` is true when the
    /// per-Runtime local mirror already held the entry (the common hot
    /// case), false when it fell through to the shared cache (cold for
    /// this Runtime, possibly a fresh compile). aarch64 + JIT engine
    /// only.
    fn on_jit_dispatch(&self, pc: u64, hit: bool) {
        let _ = (pc, hit);
    }

    /// A sampled native control-flow edge. Unlike [`Self::on_jit_dispatch`],
    /// this identifies the edge that exhausted the linked-chain budget (or
    /// missed the indirect cache), including edges normally hidden inside a
    /// native tail-call chain.
    fn on_jit_edge_sample(&self, from: u64, to: u64) {
        let _ = (from, to);
    }

    /// The guest executed `ECALL`; `nr` is the syscall number in `a7`,
    /// and `args` are the six argument registers `a0..a5` (M12.10). Fires
    /// before the handler runs, under every engine. Surfacing the args lets
    /// the capability layer (M13) audit or deny by argument — e.g. which path
    /// an `openat` targets — not just by opcode.
    fn on_syscall(&self, nr: u64, args: &[u64; 6]) {
        let _ = (nr, args);
    }

    /// A resource limit was hit and the run is about to return
    /// [`RunOutcome::LimitReached`](crate::RunOutcome::LimitReached).
    /// `which` names the limit (`"instruction_limit"`, `"syscall_limit"`,
    /// `"output_byte_limit"`, `"wall_deadline"`, `"cancelled"`).
    fn on_limit(&self, which: &str) {
        let _ = which;
    }

    /// The capability [`Mediator`](crate::Mediator) was consulted for
    /// an operation (M13.2). Fires for `Allow`, `Deny`, and `Halt`
    /// decisions, before the gated operation runs. Use this to build
    /// an audit log of every capability a plugin touches.
    ///
    /// Fire sites: [`Runtime::host_alloc`](crate::Runtime::host_alloc)
    /// (M13.2) and every boundary-crossing syscall (M13.5/M13.7 —
    /// file/net/clock/rng/spawn), including the M13.7 `openat`
    /// path-scope check. When
    /// [`halt_on_cap_deny`](crate::RuntimeConfig::halt_on_cap_deny)
    /// escalates a denial, the hook sees the final `Halt` decision.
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
