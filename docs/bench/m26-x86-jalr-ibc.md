# M26.1 — x86_64 inline JALR cache

Date: 2026-07-25

Host: Intel Xeon E-2176G, Linux x86_64, stable rustc 1.97.1

Baseline: `c03ab3b` (`codex/verify-cranelift-results`)

Candidate: `milestones/m26-performance`

## Result

The x86_64 baseline emitter returned through the Rust dispatcher for every
guest `JALR`. AArch64 already had an inline indirect-branch cache (IBC). M26.1
brings that mechanism to x86_64 and fixes its hash on both architectures.

On real language runtimes, median paired execution-time speedups were:

| Runtime / workload | Baseline | M26.1 | Paired speedup |
|---|---:|---:|---:|
| CPython 3.12 startup (`print(42)`) | 684.8 ms | 688.2 ms | **1.00x** (-0.4%) |
| CPython `sum(range(2_000_000))` | 1489.0 ms | 1412.7 ms | **1.08x** (+7.5%) |
| CPython sort 100k integers | 1271.8 ms | 1200.0 ms | **1.06x** (+5.7%) |
| MicroPython recursive `fib(25)` | 558.2 ms | 469.2 ms | **1.18x** (+17.9%) |
| QuickJS integer loop (2M iterations) | 1725.8 ms | 1235.0 ms | **1.41x** (+41.1%) |

Every old/new pair retired exactly the same guest instruction count and
produced the same output.

## What changed

The x86_64 `JALR` terminator now:

1. computes and records the exact guest target and link register;
2. consumes the existing linked-block budget (preserving safepoints);
3. hashes the target to a 64-row `Cpu64::ibc` table;
4. compares the cached guest-PC tag;
5. restores the native block ABI and tail-jumps to the cached native entry on
   a hit;
6. returns to the runtime on a miss or budget expiry, where the normal
   dispatcher compiles/looks up the target and refills the row.

This removes a Rust call/lookup/native-call cycle from a successful indirect
edge. It matters especially for language interpreters whose bytecode
dispatch is a computed `JALR`.

The cache hash changed from:

```text
target_pc & 63
```

to:

```text
(target_pc >> 1) & 63
```

RV64GC instructions are at least two-byte aligned, so the old hash left bit
zero permanently clear and exposed only 32 of 64 rows. A unit test enumerates
aligned PCs and proves the new hash reaches every row. Runtime refill and both
native emitters use the same definition.

One correctness bug was closed at the same boundary: an empty row previously
had tag zero and entry zero, so a legal first jump to guest address zero could
false-hit and jump to native address zero. Empty rows now use `u64::MAX` as
their invalid tag.

## Inline-cache behavior

`RISKY_JIT_IBC_STATS=1` enables compile-time instrumentation in generated
x86_64 blocks. Without the variable, blocks contain no counter increments.
The performance table above was collected **without** instrumentation.

| Workload | Hits | Misses | Hit rate | Budget exits |
|---|---:|---:|---:|---:|
| CPython startup | 1,142,044 | 551,479 | 67.4% | 32 |
| CPython sum 2M | 21,133,344 | 555,865 | **97.4%** | 3,767 |
| CPython sort 100k | 7,772,365 | 2,568,781 | 75.2% | 616 |
| MicroPython fib25 | 5,222,506 | 729,522 | 87.7% | 0 |
| QuickJS loop 2M | 34,030,267 | 4,014,991 | **89.4%** | 0 |

The biggest win, QuickJS, avoids roughly 34 million dispatcher round trips.
CPython startup is neutral because its indirect targets are diverse, its hit
rate is much lower, and filesystem/module initialization dominates the run.
This is useful selectivity: the optimization scales with repeatable indirect
control flow rather than moving every workload by a suspicious constant.

## Methodology

- Six old/new pairs per workload, each in a fresh process.
- Pinned to host CPU 2 with `taskset`.
- Order alternated: three pairs ran baseline first and three candidate first.
- The baseline executable was built in the untouched verification worktree;
  the candidate executable was built in the isolated M26 worktree.
- Identical guest binaries, argv, memory sizes, stdout checks, and release
  compiler profile.
- Table reports the median of the six **paired speedup ratios**, plus the
  median wall times for readability.
- The JIT remains cold per process; compilation during execution is included.

The shared development host was somewhat noisy. Paired speedup ranges were:
startup 0.989–1.013x, CPython sum 0.922–1.182x, sort 0.934–1.078x,
MicroPython 1.061–1.239x, and QuickJS 1.168–1.698x. The median, paired order,
and exact retired-count agreement are therefore more meaningful than any
single sample.

Raw data:

- `docs/bench/data/m26-x86-ibc-interleaved-2026-07-25.txt` — primary,
  balanced old/new comparison (60 rows);
- `docs/bench/data/m26-x86-ibc-diagnostics-2026-07-25.txt` — instrumented
  hit/miss counts;
- `docs/bench/data/m26-x86-ibc-baseline-2026-07-25.txt` and
  `m26-x86-ibc-production-2026-07-25.txt` — initial independent five-sample
  batches retained for auditability.

## Verification

- focused IBC tests:
  - hit tail-calls and executes the target in one native invocation;
  - colliding tag misses instead of jumping to the wrong block;
  - guest target address zero cannot false-hit an empty row;
  - aligned-address hash reaches all 64 rows;
- full workspace release test suite: green;
- workspace clippy with warnings denied and rustdoc with warnings denied: green;
- `risky-core` + `risky-jit` cross-check for
  `aarch64-unknown-linux-gnu`: green (including the revised AArch64 hash);
- real CPython, MicroPython, and QuickJS outputs and retired counts: equal.

## Insight for the next stage

This result sharpens the priority order. The best near-term gains are still
at **native block boundaries**, not inside Cranelift's per-block instruction
selection. Removing one expensive boundary costs a few dozen emitter LOC and
beats blanket optimizing compilation on the exact runtimes we care about.

The remaining direct-edge path still reloads/spills guest registers at every
linked block. M26.2 therefore targets a register-resident cross-block ABI:
keep a selected guest working set in callee-owned host registers across
linked edges, materializing canonical `Cpu64` state only at safepoints,
helpers, faults, and runtime exits.
