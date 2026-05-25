# Roadmap M7 → M10 — speed-first trajectory

Captured 2026-05-25 after M6 polish (precise faults + inline load/store
fast path). Selected from three forks; the chosen orientation is
**chase libriscv/bt** on long-running workloads, where we currently
trail by 5-10× per `docs/bench/cross-engine-comparison.md`.

## Where we are (end of M6)

- AArch64 baseline JIT with: self-loop in-place codegen, negative
  cache, helper-based loads/stores with precise faults, hot-register
  pinning, per-Module shared block cache, inline load/store fast path
  with hoisted region info.
- ~2-3× behind ckb-vm/asm on most benches (their mature hand-tuned
  aarch64 dispatch loop, refined for years).
- ~5-10× behind libriscv/bt on long benches (their proper binary
  translation via libtcc — RISC-V → C → host code).
- AArch64-only. ContigArena-only. x86_64 deferred from M5/M6.
  SparsePages-backed runtimes silently fall back to the fast interp.

## Strategic shape: catch libriscv/bt

The libriscv/bt gap exists because their engine generates and caches
near-native code (C compiled via libtcc); ours is single-pass
templated baseline + a Rust-level dispatcher between blocks. To close
that gap we need two things, in order:

1. **Eliminate dispatcher cost** between blocks — block linking,
   indirect-branch inline caches, multi-block traces.
2. **Optimize what each block emits** — SSA, register allocation
   across instructions, dead-code / load-forwarding passes.

Speed-first sequences these aggressively: **M7** wipes out dispatcher
cost (per the DESIGN-v1 M7 scope); **M8** builds the optimizing
compiler tier; **M9-M10** catch up the production breadth (multi-arch,
ISA coverage) that the other forks would have done earlier.

## Carry-forward: loose ends from M5/M6

These get distributed across M7-M10 rather than a separate "M6.5":

| Loose end                            | Lands in | Why                                       |
| ------------------------------------ | -------- | ----------------------------------------- |
| Precise instret on JIT fault         | M7       | Touches block-linking instret bookkeeping |
| Multiple inline fast regions         | M7       | Polish on the existing fast-path table    |
| OnDisk code cache (M5 deferred)      | M9       | Pairs with the multi-arch CI work         |
| x86_64 baseline JIT (M6 deferred)    | M9       | Same as above                             |
| JIT ISA coverage gaps (FP/A/CSR/...) | M10      | Stays interp-fallback until then          |
| JIT for SparsePages backend          | M10      | ContigArena-only is fine until coverage   |

---

## M7 — Tracing engine + dispatcher elimination

**Goal:** every cross-block control transfer that has a known target
becomes a direct `br` (not a dispatch round-trip to Rust). Indirect
branches hit an inline cache before falling through to the helper.
Hot multi-block sequences compile as one linear trace.

**Deliverables:**

- **Block linking.** When a block's terminator targets a constant PC,
  emit a direct `br` to that target's entry point (after flushing
  pinned regs + restoring callee-saves, tail-call style). Targets
  compiled later require patching the linking site under per-thread
  W^X toggle on Apple Silicon — accept that complexity.
- **Hot block counters.** Per-block execution count, bumped by
  JIT-emitted `ldr + add + str` against a `Cpu64.block_counts` table.
  Threshold (e.g. 1000) promotes a block to "trace head candidate".
- **Trace recorder.** When a hot block exits down its taken-branch
  direction, follow it across blocks; emit the resulting linear
  sequence as one block with guards on side-exits. Length cap to
  avoid pathological traces. Close traces on back-edges (loops).
- **JALR + fused AUIPC+JALR inline cache.** Reserve a callee-save for
  "last seen target PC"; on entry to the indirect branch, compare
  against current target; direct `br` on hit; helper on miss. Optional
  polymorphic IC (2-3 entries) if monomorphic miss rate is high.
- **Macro-op fusion expansion.** Patterns: compare-zero-and-branch
  (`beqz/bnez` already fused; extend to `bgez/bltz`); load-modify-store
  idioms; register move into call-argument position.
- **Lazy sign-extension.** Skip `sxt*` when the next consumer also
  treats the value as signed (common in chained ALU ops).

**M6 polish folded in:**

- **Precise instret on fault.** Bump instret per retired op (or in
  small batches with a fault-rollback delta) so a JIT-fault block
  reports the correct instret-at-fault, not block-end instret.
- **Multiple inline fast regions.** Promote the cached `(base, size,
  host_ptr)` triple to a small table of 2-4 entries (largest RW span +
  largest R-only span at minimum). Inline check walks the table.

**Success criteria:**

- `fib28` JIT: 49 ms → ≤ 30 ms (block linking + JALR IC eliminates
  per-call/return dispatch).
- `loop_branch` JIT: 4.7 ms → ≤ 2.5 ms (linking across the multi-block
  inner loop body).
- 109/109 conformance × 3 engines still green.
- New tests: trace stability under polymorphic JALR targets;
  cancellation interrupts active traces cleanly; W^X patching unit
  test (write block A, link to placeholder, compile B, patch link,
  verify).

**Risks:**

- W^X patching ordering on Apple Silicon is per-thread; getting
  patches right under concurrent traffic (snapshot/reset across
  Runtimes that share a Module) needs care.
- Side-exits from traces must reconstruct full architectural state
  (all xregs flushed, pc + instret correct). Bugs here surface as
  differential-runner failures only on traces, hard to reproduce.

---

## M8 — Optimizing compiler tier

**Goal:** within a trace, emit code competitive with `cc -O1`. Real
SSA, real register allocation, real elimination passes.

**Deliverables:**

- **IR layer.** Lightweight SSA over a recorded trace. Each guest
  instruction lowers to one or more SSA nodes (`add`, `load`, `cmp`,
  `br`). Nodes have value-numbered identifiers; def-use chains
  tracked. Pluggable lowering pass produces host code from IR.
- **Optimization passes (within a trace):**
  - **DCE.** SSA values with no consumer (e.g., `mov rd, rs` that
    the trace tail overwrites before reading) are dropped.
  - **Load forwarding / CSE.** A `ld x, off(sp)` immediately preceded
    by `sd x, off(sp)` (push-then-pop) elides the load. Identical
    constant-address loads merge.
  - **Constant folding + propagation.** Constants from `lui`/`li`
    chains fold at IR construction; downstream consumers see folded
    immediates and may rewrite to ADD-imm forms.
  - **Lazy flag computation.** Only `cmp` instructions whose result
    feeds a branch produce flag-setting host ops; chained ALU drops
    the flag-set overhead.
- **Register allocator.** Linear-scan over the trace, mapping SSA
  values to host regs. Spill slots in a per-trace scratch area
  (extension of the existing `Cpu64.xregs` flush layout). Live-out
  values flushed at trace exit.
- **Tiered policy.** Block-counter threshold → baseline JIT (existing)
  → trace recorder (M7) → optimizing tier (M8). Each tier produces a
  separate cache entry; dispatch picks the highest-tier cached
  version. Lower tiers stay available for cold paths + bailout.

**Success criteria:**

- `memcpy_1mib` JIT: ≤ 1.5 ms (within 30% of ckb-vm/asm; large
  headroom from load-elim across `ld, sd, addi, addi, addi, bnez`).
- `sha256_1mib` JIT: ≤ 80 ms (match ckb-vm/asm; libriscv/bt at 15 ms
  still ahead because their backend has years of polish).
- `string_scan` JIT: ≤ 30 ms (DCE + load-forward kill redundant ops
  in the hot byte-scan loop).
- IR + optimizer passes unit-tested; differential runner green.

**Risks:**

- Optimizing compilers are complexity sinks. Time-box each pass; ship
  M8 even if only DCE + load-forwarding land. Regalloc can defer.
- Register allocator under heavy spill pressure can perform *worse*
  than the baseline JIT (which pins hot regs). Need a fallback path
  that falls back to baseline if regalloc spill count exceeds a
  threshold.
- Trace-exit code generation must reconstruct full architectural
  state. Bugs here = differential failures, often subtle.

---

## M9 — x86_64 backend + OnDisk cache

**Goal:** ship multi-arch. CI runs everything on both AArch64 and
x86_64. OnDisk cache amortizes JIT compile cost across cold starts.

**Deliverables:**

- **x86_64 baseline JIT.** Mirror of our AArch64 backend in
  `risky-jit/src/x86_64.rs`. Same scratch/pinned register strategy
  (adapted to x86_64's tighter integer reg set); same prologue/
  epilogue shape; same integer subset coverage; same load/store fast
  path. The M7/M8 IR layer is arch-agnostic — only the backend is new.
- **x86_64 W^X.** Linux: `mprotect` flip (already wired for the
  AArch64 Linux path; just verify x86_64 codegen runs cleanly through
  it). Windows out of scope for M9.
- **x86_64 traces + optimizing tier.** The recorder and optimizer
  (from M7/M8) work on IR; the backend is the only arch-specific
  piece. Validate trace correctness on x86_64 via differential runner.
- **OnDisk code cache.** Persist `Module → Vec<CompiledBlock>` to
  disk keyed by module-bytes hash. On next `Module::from_elf`, check
  cache; if hit, load compiled blocks back via mmap. Format: framed
  binary, version-tagged. Invalidate on JIT version bump.
- **Multi-arch CI.** GitHub Actions matrix — macOS aarch64, Linux
  aarch64, Linux x86_64. All three run full conformance + a sanity
  bench pass.

**Success criteria:**

- 109/109 conformance × 3 engines (ref/fast/JIT) × 2 arches = all
  green. Differential runner extended for x86_64.
- Cold-start `musl_hello`: ≤ 1.5 ms once cache is warm (down from
  2.7 ms today).
- Linux x86_64 numbers within 20-30% of macOS aarch64 on long benches
  (the absolute speed varies with CPU; ratio between engines should
  stay consistent).
- OnDisk cache format documented; forward-compat policy spelled out
  (hash both module bytes + JIT version string; invalidate on
  mismatch).

**Risks:**

- Trace optimizer interactions with two arches: regalloc heuristics
  that work on AArch64 might mis-fit x86_64's tighter integer reg
  set (15 GPRs vs 31). Per-arch tuning expected.
- OnDisk cache invalidation is famously hard. Be conservative — hash
  both inputs, never accept partial matches.

---

## M10 — ISA coverage completion

**Goal:** zero interp fallback for RV64GC supported subset. Every op
JITs. Conformance suite runs end-to-end through JIT.

**Deliverables:**

- **FP in JIT (RV64F/D).** Loads/stores, arithmetic, comparisons,
  conversions. NaN-boxing for single-precision. Lower to AArch64
  ASIMD scalar FP / x86_64 SSE2 host instructions.
- **Atomics in JIT (RV64A).** LR/SC via LDXR/STXR (AArch64) / cmpxchg
  loop (x86_64). AMO ops via host atomic instructions. Reservation
  tracking integrated with the existing `Cpu64.reservation` field.
- **CSR ops in JIT.** Read-only CSRs (cycle, time, instret, mhartid,
  fcsr/frm/fflags) inline. Writable CSRs that we model dispatched
  through a helper (rare in userspace).
- **JALR + fused AUIPC+JALR in JIT.** Indirect-branch IC from M7
  covers JALR; AUIPC+JALR fusion compiles to a direct call when the
  target is known at compile time (else falls through to the IC).
- **SparsePages JIT support.** Rework the load/store fast path to
  handle SparsePages' page table. Cache the active page-mapping
  snapshot in callee-saves with invalidation hooks; helper fallback
  on miss.
- **MRET / SRET in JIT.** For the test-runner mode that uses M-mode
  trap vectoring.

**Success criteria:**

- 109/109 conformance × 3 engines × 2 arches via JIT only — zero
  interp-fallback path triggered during the run (instrument the JIT
  to count fallbacks; assert zero).
- A new mixed-workload bench: integer + FP + atomic + indirect call,
  showing JIT competitive across the spectrum.
- ISA coverage doc updated: every supported op explicitly listed as
  "JIT supported" with the lowering strategy, or "explicitly out of
  scope" with rationale.

**Risks:**

- FP semantics are fiddly: rounding modes, NaN propagation, exception
  flags. Differential testing is the safety net; expect surprises.
- Atomic correctness under fault is subtle. LR/SC has invariants
  (reservation invalidated by intervening stores, faults, syscalls,
  another LR) that must hold across host-side preemption.
- SparsePages inline page-table-walk is a non-trivial engineering
  item that may slip from M10 if FP/A take longer than expected.

---

## What's deliberately deferred past M10

These are real work, just not on the speed-first critical path:

- **Production embedding API** (async/multi-thread Runtime, ergonomic
  `call`/`spawn`, observability hooks beyond what M3 gave us).
- **Capability-based sandbox refinement** beyond M3's foundation.
- **Real workloads showcase** (running CPython, Lua, musl test suite
  on our runtime end-to-end). Useful for marketing/validation; doesn't
  unblock the speed work.
- **PolkaVM-style restricted ELF target** for ultra-fast startup.
- **Linux syscall ABI completeness** beyond what M3's `LinuxLike`
  covers.

## Status tracker

Each milestone gets its own bench-results doc under `docs/bench/`
following the M5/M6 pattern (`mN-jit-optimized.md`), with before/after
tables, the optimizations that landed, the bugs caught en route, and
the DESIGN-v1 perf-table delta.
