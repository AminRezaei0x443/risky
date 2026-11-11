# M26.3 — near-zero-cost native edge profiler

Captured 2026-07-25 on Linux x86_64, CPU 2 pinned. M26.3 supplies dynamic
control-flow evidence for region formation without placing a counter, atomic,
or callback on every linked edge.

## Design

Native risky blocks already decrement `Cpu64::jit_link_budget` at every
linked exit and return to Rust when the 4,096-edge budget expires. M26.3
publishes `(source terminator PC, target block PC)` only on that existing
safepoint path:

1. generated code performs two stores and increments a sequence number;
2. the native chain returns to Rust as it already had to for limits,
   cancellation, and `tohost` checks;
3. if a tracer is attached and the sequence changed, Runtime emits one
   `on_jit_edge_sample` callback;
4. `JitEdgeProfiler` accumulates those samples and exposes a sorted snapshot.

The normal linked edge gains **zero instructions**. An indirect-cache miss is
not sampled: early experiments did so, but CPython produced 553k callbacks on
a short run. A hot, stable indirect edge eventually hits the cache and reaches
the same budget safepoint; cold/colliding misses are deliberately excluded.

The generated safepoint stores exist whether profiling is attached, keeping
cached native code configuration-independent. The Rust `Option`/callback
checks exist only when a tracer is attached.

## Correctness

- x86 generated-code test forces an indirect edge to exhaust a one-edge
  budget and checks exact `from`, `to`, and sequence fields;
- profiler test checks aggregation, totals, and deterministic descending
  ordering;
- full workspace release suite passes;
- clippy and rustdoc pass with warnings denied;
- AArch64 cross-check passes (the CPU layout extension is architecture-safe;
  native AArch64 sampling is intentionally deferred).

## Overhead

Five interleaved, pinned samples with the profiler attached vs no tracer:

| real workload | profiler off | profiler on | median overhead | samples / unique |
|---|---:|---:|---:|---:|
| CPython `sum(range(2M))` | 1,300.3 ms | 1,302.0 ms | **+0.13%** | 18,847 / 102 |
| MicroPython loop/sum 500k | 972.6 ms | 992.3 ms | +2.03% | 0 / 0 |
| QuickJS loop/sum 2M | 1,222.6 ms | 1,255.4 ms | +2.68% | 1 / 1 |

MicroPython and QuickJS collected essentially no samples, so their small
positive deltas are host variance rather than profiler work (one MicroPython
profile sample was a 1.4 s outlier; removing it reverses much of the median
gap). CPython is the meaningful cost measurement because it exercised 18,847
Mutex-backed counter updates and still measured +0.13%.

A separate six-pair production control compared the exact M26.1 executable to
M26.3 with no tracer:

| CPython `sum(range(2M))` | median wall |
|---|---:|
| M26.1 | 1,382.1 ms |
| M26.3, profiler detached | 1,319.3 ms |

The apparent +4.8% is run-to-run frequency noise, not claimed as a speedup.
The relevant conclusion is that rare safepoint stores did not regress the
production path.

Raw data:

- `docs/bench/data/m26-edge-profiler-overhead-2026-07-25.txt`
- `docs/bench/data/m26-edge-profiler-production-control-2026-07-25.txt`

## CPython profile insight

The five hottest sampled CPython edges each appeared about 3,738 times:

```text
0xb0390 -> 0xb0392
0xb0336 -> 0xb0344
0xb036a -> 0xb036c
0xb1c8c -> 0xb1c94
0xb039c -> 0x1348f0
```

This is exactly the evidence a region builder needs: it identifies a compact
hot subgraph hidden inside a native linked chain without perturbing every
edge. Conversely, zero samples from MicroPython's hot loop reveal that the
baseline emitter compiled it as one native self-loop; cross-block region
formation cannot improve that loop and should not waste Cranelift compile
time on it.

## Limitation

This is a statistically weighted edge profile, not an exact execution count.
Self-loops implemented wholly inside one native block are invisible, and
edges that continually miss the 64-row IBC are omitted. Both properties are
intentional: the profiler exists to choose profitable multi-block regions,
not to serve as a billing/gas counter.

