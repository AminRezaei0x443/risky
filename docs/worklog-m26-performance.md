# M26 performance worklog

Branch: `milestones/m26-performance`

Worktree: `/root/invariant/risky-m26-performance`

Base: verified Cranelift results at `c03ab3b`

## M26.1 — x86_64 inline JALR cache (complete)

- Captured fresh real-runtime baseline data before changing the hot path.
- Found an architecture-parity gap: AArch64 probed `Cpu64::ibc` inline, while
  x86_64 returned through Rust for every guest indirect jump.
- Implemented the x86_64 probe with the existing linked-block budget.
- Changed the direct-map hash on runtime/x86_64/AArch64 from raw low PC bits
  to `(pc >> 1) & 63`, using all rows for two-byte-aligned RV64GC code.
- Made empty rows unambiguous for legal guest target address zero.
- Added zero-production-cost, opt-in generated-code hit/miss/budget counters.
- Added hit, collision, target-zero, and full-row-utilization tests.
- Installed the AArch64 Rust target and cross-checked the revised emitter.
  New rustc 1.97 required explicit unsafe blocks around pre-existing AArch64
  cache-maintenance assembly and pointer-first function-item casts; fixed
  those narrow cross-build blockers.
- Ran six balanced, interleaved old/new pairs on CPython, MicroPython, and
  QuickJS. Median paired gains: neutral startup, +7.5% CPython sum, +5.7%
  CPython sort, +17.9% MicroPython fib, +41.1% QuickJS loop.
- Full report: `docs/bench/m26-x86-jalr-ibc.md`.

### Bottlenecks and resolution

- Initial sequential matrices showed host-frequency/outlier noise. Kept the
  raw data, then reran old and new executables interleaved from independent
  worktrees with alternating order.
- Instrumentation could have biased the result. Diagnostic counters were
  compiled only in separate runs; reported timings use blocks with no counter
  increments.
- The old hash's lost alignment bit was obvious analytically, but performance
  attribution between hashing and inline dispatch could not be isolated
  without adding a benchmark-only runtime mode to production configuration.
  The report therefore claims the measured gain for the combined M26.1
  change, and separately proves full hash-row utilization.
- `cargo fmt --check` under rustfmt 1.97 reports a large pre-existing
  workspace-wide formatting delta. It was not auto-applied because mixing
  thousands of unrelated style changes into M26.1 would destroy reviewability.
  `git diff --check`, clippy `-D warnings`, rustdoc `-D warnings`, the full
  release suite, and the AArch64 cross-check are clean.

## M26.2 — cross-block register-resident ABI (complete, experimental)

- Added a dual-entry x86 ABI for direct-emitter blocks: canonical SysV entry
  plus a linked entry that keeps six hot guest registers in callee-saved host
  registers across compatible native edges.
- Added helper-boundary spill/reload, exact runtime-exit restoration, mixed-ABI
  direct-link validation, and OnDisk persistence of the linked-entry offset.
- Found and fixed an ABI aliasing bug in the first design: one inline JALR
  table cannot contain both canonical and resident entry pointers. `Cpu64`
  now has independent canonical/resident tables.
- Passed JALR unit tests, differential execution, JIT e2e, OnDisk reload,
  real-runtime, and upstream ISA tests.
- Ran a five-sample CPython threshold sweep plus five-sample MicroPython and
  QuickJS matrices. No active threshold won: best CPython was -0.9%,
  MicroPython -8.0%, QuickJS -1.9%.
- Kept the implementation behind `RISKY_RESIDENT_MIN_INSTRS`; production
  default is disabled. The honest result is that per-block residency chooses
  the wrong boundary—helper and mixed-edge costs exceed saved register loads.
  A future region compiler can reuse the ABI without those transitions.
- Full report: `docs/bench/m26-register-resident-abi.md`.

## M26.3 — near-zero-cost edge profiler (complete)

- Added `Cpu64` sampled-edge fields and x86 generated-code publication only
  at the existing 4,096-linked-edge safepoint.
- Added `Tracer::on_jit_edge_sample` and a reusable `JitEdgeProfiler` with
  sorted snapshots. Normal linked edges gain no counter, atomic, branch, or
  callback.
- Rejected an early design that sampled every IBC miss: a short CPython run
  produced 553k callbacks. Hot indirect edges are now sampled only after
  stable IBC hits carry a chain to its normal budget safepoint.
- Added generated-code and aggregation tests.
- Five paired real-runtime measurements: CPython collected 18,847 samples
  across 102 edges at +0.13% median overhead. MicroPython/QuickJS produced
  zero/one sample because their hot loops are single native self-loops;
  observed +2–3% deltas there are noise, not sampling work.
- Six-pair detached-profiler control found no production regression.
- Full report: `docs/bench/m26-edge-profiler.md`.

## M26.4 — multi-exit Cranelift regions (complete, experimental)

- Replaced one-path traces with merged cyclic subgraphs: both branch arms and
  observed indirect targets stay in one Cranelift SSA function.
- Promotion is driven by M26.3 samples. A 256-row fixed sampler replaced an
  early `HashMap` design that measurably hurt allocation-heavy runtimes.
- Safety: reject cycles bypassing the budgeted head; compute the maximum path
  through the merged graph for exact-fuel admission; precise side exits retain
  existing memory/trap semantics.
- CPython `sum(range(2M))`: paired median **1.371x** (5 pairs), one 46-block
  region; roughly 26 ms record+compile time.
- Startup, recursive fib, sort, string hash, MicroPython, and QuickJS did not
  produce a repeatable win. Small/unstable candidates are rejected or
  deoptimized.
- Correctness: multi-arm oracle test, exact 200,003-fuel Runtime test,
  differential engines, JIT e2e, upstream ISA suite, full release workspace,
  strict clippy/rustdoc, and AArch64 cross-check all pass.
- The AArch64 check initially found the host missing
  `gcc-aarch64-linux-gnu`, required by `sha2-asm`; installed it and reran the
  unchanged gate successfully.
- Full report: `docs/bench/m26-multi-exit-regions.md`.

## M26.5 — background + persistent Cranelift regions

- Split immutable region preparation from Cranelift compilation and W^X
  installation. Background workers return relocation-free bytes; executable
  memory remains owned/finalized by the Runtime thread.
- Added a precise baseline-to-region handoff after background completion. A
  native chain may return at any block, so Runtime single-steps to the compiled
  head once rather than waiting for a coincidental safepoint.
- Added optional Linux compiler-thread affinity. The first unpinned matrix was
  1.2% slower from contention; CPU2 execution + CPU3 compilation produced a
  **1.012x** paired cold improvement.
- Added a 66,821-byte persistent format: ABI/graph SHA-256 key, instruction
  cost, length, native-payload SHA-256, 16 MiB limit, atomic write/rename.
  Corruption is a tested cache miss; the directory remains trusted executable
  state, not authenticated input.
- Eight CPython sum pairs: synchronous 957.7 ms, background 946.8 ms,
  persistent warm 929.5 ms. Warm reuse is **1.028x**, with compilation zero
  and runtime-thread region setup around 1 ms.
- Full report: `docs/bench/m26-background-persistent-regions.md`.

## M26.6 — memory-check hoisting + VM-cage experiment

- Added a conservative region memory pass. Bases never written in the region
  are checked once at entry; single-block positive-stride pointer loops are
  versioned by proving start/end/stride shape and both fast-window endpoints.
- Hoisted code retains the exact checked fallback: a failed entry guard
  returns `STOP_UNSUPPORTED` at the head with zero retirement. Checked and
  hoisted persistent blobs use distinct SHA-256 keys and a bumped ABI.
- Added oracle tests for invariant memory, bounded-pointer sums, malformed
  trip distances, out-of-window final addresses, and unchanged precise
  fallback. Feature tests are run with hoisting forced on.
- Eight paired, CPU-pinned real-workload samples:
  - C hash: 407.7 -> 272.7 ms, **1.494x**; two static checks removed from
    regions covering 93.75% of retired work.
  - CPython sum: 951.9 -> 955.9 ms, **0.998x**; zero eligible accesses among
    86 memory instructions because all bases are rewritten in the 46-block
    cycle.
  - matmul: 392.9 -> 388.8 ms, 1.015x; eligible regions cover only 0.83% of
    retirement, so this is not claimed beyond the Amdahl/noise boundary.
- Built a Linux mmap-cage lab: 64 MiB RW payload between 64 KiB PROT_NONE
  guards. A child touching the guard dies with SIGSEGV; valid hash/matmul
  paths match unchecked AOT speed. Software bounds checks cost 14.9% on the
  hash loop.
- Rejected the cage as production code for now: RV64 pointers can skip a
  finite guard, while precise signal recovery needs host-PC fault metadata,
  SSA state reconstruction, global signal chaining, permissions, and CoW.
  That would increase the trusted JIT substantially.
- Sign-off: 201 Cranelift/hoist feature tests + 305 default workspace tests,
  zero failures; strict default/feature clippy and rustdoc, standalone lab
  clippy, and AArch64 workspace cross-check are clean.
- Full report: `docs/bench/m26-memory-checks.md`.

## M26 arc closeout

- Completed all six stages in the original order on the isolated
  `milestones/m26-performance` branch and
  `/root/invariant/risky-m26-performance` worktree.
- Kept negative results instead of tuning them out: blanket resident
  registers lost on all three real language runtimes, and CPython has no
  sound memory-hoist candidate under the deliberately narrow M26.6 proof.
- The strongest real-runtime throughput result is the profile-driven,
  multi-exit Cranelift region: **1.371x** on CPython
  `sum(range(2M))`. The strongest real-compute result added by this arc is
  bounded memory-loop versioning: **1.494x** on the C hash pipeline.
- The broadest low-complexity win remains the x86 JALR inline cache:
  **1.08x CPython**, **1.18x MicroPython**, and **1.41x QuickJS** on the
  measured workloads.
- The final architecture and LOC assessment is in
  `docs/bench/m26-performance-synthesis.md`: retain the tiny full-coverage
  baseline emitter, feed Cranelift only wide profile-proven regions/AOT
  units, and remove losing duplicate per-block experiments after review.
- Final verification includes 201 feature tests, 305 default workspace tests,
  strict default/feature clippy and rustdoc, standalone lab tests/clippy, and
  the AArch64 workspace cross-check, all green.
