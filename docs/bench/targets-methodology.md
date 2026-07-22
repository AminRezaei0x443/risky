# Performance targets, revisited (2026-07-21)

The roadmap accumulated absolute performance targets milestone by
milestone ("warm cold-start ≤ 1.5 ms", "CoW fault < 10 µs/page", …).
This doc audits each one — where it came from, whether it still makes
sense — and proposes the methodology v0.2 targets should use.

## Audit of the existing targets

### 1. Warm cold-start `musl_hello` ≤ 1.5 ms (M11)

**Origin:** implementation-derived — "half of the ~2.7 ms we measured,
dominated by parse + JIT compile." Not derived from any consumer's
latency budget.

**Status:** met (1.29 ms OnDisk reload; 552 µs in-process reuse).

**Problems:**
- It conflates three separately-optimizable stages: Module build
  (parse + predecode, 313 µs), instance setup (13 µs ContigArena /
  ~5 µs CoW), and JIT code acquisition (compile vs cache-load).
- It's a single-binary median on a single host. Absolute ms don't
  transfer across hosts, and `musl_hello` says nothing about a
  code-heavy module — cache-load cost scales with block count.
- The embedding use case (plugin per agent action) mostly *amortizes*
  Module build; the per-invocation number that matters is
  spawn + warm dispatch, which is already micro-seconds.

**Keep as:** a decomposed budget (per-stage numbers tracked
separately), normalized per KiB of guest text for the compile/load
stages, with p50/p99 rather than a bare median.

### 2. `.risky` cold start < 1 ms p99 (M14)

**Status:** honestly missed for the "skip parse/predecode" mechanism —
M14.3 measured all three encodings and parse+predecode is already
cheap; the real cost is JIT compilation.

The p99 *formulation* is right (serverless tails matter); the target
just needs re-scoping to the two paths that exist:
- **Spawn from a warmed Module/template** — already far under 1 ms
  (µs-scale; this is the M17 CoW path). Trivially "met," so make the
  target stricter: **p99 ≤ 100 µs** for spawn + first guest
  instruction from a warm template.
- **First-ever run of a shipped binary** — needs pre-compiled JIT
  blocks in `.risky` (blocked on cross-process helper relocation).
  Keep < 1 ms p99 as that feature's acceptance bar, measured on a
  hello-sized module, with the per-KiB scaling curve reported.

### 3. CoW write-fault < 10 µs/page (M17)

**Status:** met at ~1.5 µs — but the bound is so loose it can't
regress meaningfully (a raw 4 KiB memcpy is ~0.1 µs; 10 µs allows
100× overhead).

**Better:** a *relative* bound — CoW fault ≤ ~10× an unshared write
to the same page (today: 1.5 µs vs 24 ns ≈ 63×… note the unshared
write path is not a memcpy, so compare against `memcpy(4 KiB)`
instead: ~1.5 µs ≈ 10–15× a 4 KiB copy, dominated by the BTreeMap
walk + Arc bookkeeping) — plus an *aggregate* target that maps to the
user-visible cost: **full divergence of a 1 MiB image ≤ 1 ms**
(256 × 1.5 µs ≈ 384 µs today), and the memory-side claim measured as
actual RSS, not just page accounting: **1000 spawns of a 1 MiB image
≤ 100 MiB RSS** (roadmap target; currently verified via
`shared_pages()` accounting only — add an RSS probe).

### 4. Linux x86_64 within 20–30 % of macOS AArch64 (M11)

Cross-host absolute ratios compare CPUs, not our code — the number is
mostly noise. The roadmap's own parenthetical ("the *ratio* between
engines should stay consistent") is the real invariant. **Replace
with:** per-host engine ratios (jit/fast, jit/ckb-asm) tracked in CI
on each platform; alert on ratio drift, ignore cross-host walls.

### 5. Implicit target: competitive standing

Until now "faster than X" was never written down. The fresh compare
run supports making it explicit, and same-host relative targets are
host-independent:

- **Gate:** risky/jit ≥ ckb-vm/asm on every compare fixture (same
  host, same run). Currently 1.2–3.0× ahead.
- **Tracked, non-gating:** ratio to libriscv-bt (currently 1.6–4.6×
  behind on compute fixtures). This is the regalloc/fusion roadmap's
  progress meter — with the caveat that libriscv-bt buys its speed
  with whole-program GCC translation at first sight of a new binary
  (minutes for QuickJS, measured), a trade risky deliberately
  doesn't make.

## Methodology for v0.2 targets

1. **Regression gates over absolute walls.** Criterion baselines:
   `cargo bench -- --save-baseline main` on merge to main;
   PR runs compare `--baseline main` and fail on >10 % regression
   (>20 % for the noisy long benches). Absolute-ms targets become
   one-time acceptance bars; the *standing* contract is "never
   regress."
2. **p50/p99 for latency-shaped claims** (cold start, spawn, CoW
   fault). Criterion already collects the distribution — report the
   tail, not just the median, anywhere "serverless" is claimed.
3. **Use-case budgets at the top.** The safeMCP shape: a plugin call
   should add ≤ ~1 ms overhead end-to-end at the 99th percentile.
   Decompose: spawn (≤ 100 µs) + call dispatch (≤ 10 µs) + capability
   gate (≤ 1 µs/syscall) + teardown. Each stage gets its own bench;
   the budget derives the targets instead of the implementation
   deriving them.
4. **Same-host relative anchors** for competitor standing (gate on
   ckb-asm, track libriscv-bt) — transferable across hardware.
5. **Per-size normalization** for anything that scales with the
   binary (compile µs/KiB, cache-load µs/block, translation cost) so
   one number covers hello-sized and QuickJS-sized modules.

The compare/`elfs`/`cow` benches already produce every number these
targets need; the missing pieces are (a) the RSS probe for the
1000-instance claim, (b) wiring `--save-baseline`/`--baseline` into
CI once remote runners are available.
