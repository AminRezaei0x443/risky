# Roadmap M22 → M24 — assurance, gas metering, and an optimizing JIT tier

Captured 2026-07-22, after v0.1.0-rc1 and the M18–M21 syscall/threading
plan. These three milestones answer three questions that came up
together: **how much can we formally verify**, **can this give
consensus-grade gas in every engine**, and **would a Cranelift tier
help**. Each is grounded in a probe already committed to the tree
(`tests/gas_probe.rs`, `tests/cap_properties.rs`,
`lab/cranelift-draft/`, `docs/bench/cranelift-draft.md`).

---

## M22 — Assurance & formal verification

**Goal:** raise confidence in the sandbox's correctness from "well
tested" to "the load-bearing invariants are machine-checked," using the
right tool per layer rather than one heavyweight method everywhere.

### What is actually verifiable, and with what

Formal methods are not one thing. The honest mapping of risky's parts
to techniques, strongest-fit first:

| Layer | Property to establish | Best tool | Why |
| --- | --- | --- | --- |
| ISA semantics (decode + interp) | risky's interpreter matches the RISC-V spec | **Sail differential** + model-based test generation | An executable formal RISC-V spec exists (Sail, the official model). Co-simulate risky's reference interp against Sail-generated traces — far higher coverage than riscv-tests. This is the single highest-value item. |
| Capability logic (`covers`, `validate`, path/range subsumption) | soundness: a granted scope truly contains every required scope | **Kani** (bounded model checking) or **Creusot** (deductive) | Pure, small, `no_std`-ish functions over finite/decidable domains. Kani can prove `covers` sound *exhaustively* over bounded inputs — the property `tests/cap_properties.rs` currently samples. |
| Memory backend (bounds/perm checks) | no in-bounds-typed access escapes the arena/page; perm bits enforced | **Kani** on `check_access` + the CoW `make_mut` path | Small, self-contained, pointer-arithmetic-heavy — exactly BMC's sweet spot. Proves the M17.4 CoW-store-safety invariant instead of unit-testing it. |
| Concurrency (M19 scheduler, futex wait/wake) | no lost wakeups, no deadlock misclassification, deterministic interleaving | **loom** (exhaustive interleaving) + **TLA+** for the design | The green-thread scheduler is a concurrency protocol even though it runs on one host thread. TLA+ models the *design* (futex queue invariants, wakeup ordering) before code; loom checks the *implementation* against all interleavings. |
| JIT codegen | emitted code preserves interpreter semantics | **translation validation** (differential), not full proof | Proving a machine-code emitter correct is enormous. The tractable win is per-compile *translation validation*: symbolically check each compiled block against its IR (or just keep the differential harness as the safety net). Full JIT proof stays out of scope. |
| Parsers (ELF, `.risky`) | no panic/UB on adversarial input | **cargo-fuzz** (coverage-guided) + Kani for the bounded decoders | Already partially fuzzed (M3); formalize as a standing fuzz target with a corpus, plus Kani on the fixed-size header decoders. |

### On TLA+ specifically (the question asked)

TLA+ is the right tool for **exactly one** part of risky: the **M19
threading/scheduler design** (and, later, the M21 async-I/O readiness
protocol). It models *designs* — state machines and their temporal
invariants — not Rust code. Use it to prove, before writing the
scheduler: "every `futex_wake` eventually unblocks a waiter or is a
no-op," "no runnable thread starves within a quantum," "all-blocked ⇒
deadlock is detected, never a silent hang." It is the **wrong** tool
for the ISA (use Sail — a real formal spec already exists) or the
capability logic (use Kani — the properties are decidable and live in
the code). Reaching for TLA+ on the interpreter would be modeling a
spec that Sail already provides, at much higher effort.

### Deliverables

- **M22.1 — Kani proof harnesses** for the capability layer:
  `covers` soundness, `FileOps::covers`, `Manifest::validate` ⇒
  runtime-gate agreement, `range_covers`. Promotes
  `tests/cap_properties.rs` (sampled) to bounded-exhaustive proofs.
  Also `check_access` bounds/perm soundness.
- **M22.2 — Sail co-simulation** of the reference interpreter: run the
  official RISC-V Sail model as an oracle over a large generated
  instruction corpus; diff architectural state. Extends the M11.7
  independent-conformance idea to a formal spec.
- **M22.3 — TLA+ spec of the M19 scheduler** (blocks on M19): futex
  queue + quantum invariants, model-checked with TLC. Design artifact
  that gates the M19 implementation.
- **M22.4 — loom tests** for the scheduler + any shared-state paths
  (Module JIT cache insertion races already exist — loom-check them).
- **M22.5 — standing fuzz targets** (cargo-fuzz) for ELF/`.risky`
  parse and the decoder, with a checked-in seed corpus and a CI job.
- **M22.6 — a `docs/assurance.md`** stating, per invariant, what is
  proved / model-checked / fuzzed / tested, and what is assumed. The
  honest map is itself a deliverable.

### Non-goals
Full functional correctness of the JIT emitters; a machine-checked
proof of the whole runtime. Both are years of effort for a v0.x
sandbox; translation validation + differential testing buy most of the
assurance at a fraction of the cost.

### Success criteria
Kani discharges the capability-soundness properties on CI; Sail
co-sim runs a ≥1 M-instruction generated corpus with zero divergence;
the scheduler TLA+ spec model-checks clean before M19 lands; fuzz
targets run in CI with no findings on the corpus.

---

## M23 — Gas metering: consensus-grade cost accounting in every mode

**Goal:** make risky usable as a **metered execution engine** (the
blockchain / smart-contract case), where every engine charges an
*identical, deterministic* price for a computation and enforcement is
exact — not "at or after" a limit.

### Where we are today (measured — `tests/gas_probe.rs`)

The probe pins the current guarantees as tests:

- **Counting is exact and engine-independent.** A program retires the
  identical `instret` on ref/fast/jit (and matches libriscv within
  startup bookkeeping). *Instruction counting* is already
  consensus-safe.
- **Enforcement is lazy, with engine-dependent overshoot.** The run
  stops *at or after* the limit: ref is instruction-exact (aborts at
  exactly the limit), fast overshoots by < 256 (one batch), the JIT
  overshoots per-dispatch — bounded by `JIT_LINK_BUDGET` (4096) ×
  max-block-size, and **the exact abort point depends on JIT cache
  warmth** (cold vs warm runs can differ).

So today: **counting = consensus-safe; enforcement = not** (the abort
point is engine- and cache-state-dependent). Two problems to fix for a
gas use case, plus one the model doesn't yet have.

### The three gaps and their fixes

**1. Uniform *weighted* cost, not raw instruction count.** A gas scheme
prices operations differently — a `div` or a memory access costs more
than an `add`. Add a `CostModel` (a table: op-class → gas units) and a
`gas_used` counter alongside `instret`. The reference interpreter is
the pricing oracle; fast + JIT must charge identically. Blocks the JIT
compiles get their gas cost computed *at compile time* from the same
table (sum over the block's ops) and charged as a lump when the block
runs — so JIT gas == interp gas by construction, independent of codegen.

**2. Fuel-exact enforcement (deterministic abort point).** Replace
"check a limit between blocks" with **fuel**: each block, before it
runs, checks `gas_remaining >= block_cost`; if not, it does *not*
execute and the run stops **exactly** at the block boundary — the same
boundary in every engine, independent of cache warmth or link budget.
This is the wasm/EVM model. It costs one subtract + compare per block
(cheap — the JIT already has the per-dispatch check site). Sub-block
exactness (stopping mid-block) is only needed if a single block can
exceed a whole budget; cap block size in metered mode so it can't, and
the block boundary *is* the exact point.

**3. Determinism of *semantics*, not just cost.** For consensus, two
hosts must agree bit-for-bit. risky is already deterministic-by-default
except: FP transcendentals follow libm (documented in SECURITY.md), and
host time/rng are opt-in. A `metered`/`consensus` mode must **hard-deny
`Cap::Time` (host clock) and force `RngSource::Deterministic`**, and
either soft-float FP or pin a bit-exact FP path (RISC-V FP is
IEEE-754-exact for arithmetic — the M11.7 canonical-NaN work already
got the hard part; transcendentals via libm are the remaining risk,
addressed by shipping a pinned soft-float lib for metered mode).

### Deliverables
- **M23.1 — `CostModel` + `gas_used`** wired through all three engines;
  a property test asserting identical gas across engines for the
  showdown workloads (extends the gas probe).
- **M23.2 — fuel-exact enforcement** with the per-block pre-charge; a
  test asserting the abort `gas_used` is *identical* across ref/fast/
  jit and across cold/warm JIT (turning today's
  `jit_abort_point_depends_on_cache_warmth` from a documented caveat
  into a fixed equality).
- **M23.3 — `ConsensusMode`** config: forces deterministic rng, denies
  host time, selects the bit-exact FP path, caps block size, and
  refuses to construct if any nondeterministic cap is granted.
- **M23.4 — `docs/gas.md`**: the cost table, the determinism
  guarantees, and an explicit statement of what is / isn't
  consensus-safe per mode. (Versioned — a cost-table change is a
  semantics change, same discipline as the JIT cache key.)

### Answering the question directly
*"If a blockchain uses this, can they get proper gas prices in all
modes?"* — **Not today, but the gap is small and mechanical.** Counting
is already engine-identical; the missing pieces are (a) weighted cost
instead of raw count, (b) fuel-exact per-block enforcement so the abort
point is engine- and cache-independent, and (c) a consensus mode that
pins the nondeterminism sources. All three are additive, none require
touching the codegen, and the gas probe already measures the starting
point. The reference interpreter stays the pricing oracle — its
per-instruction exactness is why the design works.

---

## M24 — Optimizing JIT tier (Cranelift), informed by the lab

**Goal:** close the x86_64 IR coverage/perf gap and add an optimizing
tier for hot code — **without** regressing cold-start or bloating the
trusted computing base — guided by the measured lab numbers.

### What the lab established (`docs/bench/cranelift-draft.md`)
A working CLIF backend for risky's existing `ir::Block`:
- **Correct** (1600/1600 vs oracle, incl. div/rem edges).
- **Broader coverage** — compiles div/rem/mulh/full shifts the shipped
  stack-slot backend bails on.
- **~4× faster exec, ~8.6× smaller code, but ~140× slower compile**
  than the baseline emitter. Crossover ≈ 46 block executions.

### The design the numbers imply: tier-2, not replacement
Keep the baseline single-pass emitter as **tier-1** (µs compile, the
cold-start default). Add Cranelift as an **opt-in optimizing tier-2**,
promoted for hot blocks via a compile-counter threshold, hot-swapped
through the existing block-link machinery. This mirrors
V8/Wasmtime-Winch (baseline + optimizing) and risky's own engine
tiering. The IR is already the correct seam — the lab fed the same
`ir::Block` to both backends unchanged.

### Deliverables
- **M24.1 — `cranelift` cargo feature** on risky-jit (off by default;
  the TCB cost is opt-in). Promote the lab translator to a real
  backend behind it, reusing `ir::Block` + `lower`.
- **M24.2 — tier-up policy**: per-block execution counter (the M12.2
  tracer already sees compiles/dispatches); threshold → queue a
  tier-2 recompile; atomic hot-swap of the block-cache entry.
- **M24.3 — the coverage win first**: even without tier-up, route the
  IR shapes the stack-slot backend rejects (div/rem/mulh) through
  Cranelift when the feature is on, so fewer blocks fall back to the
  interpreter.
- **M24.4 — differential + translation-validation** (ties to M22): every
  tier-2 block checked against tier-1 / the interpreter before install,
  in debug + a CI leg.
- **M24.5 — a decision doc**: adopt-as-tier-2 vs. keep-baseline-only,
  with the TCB/attack-surface trade (large third-party dep vs. small
  auditable emitters) stated explicitly for the security review to
  sign off. Cranelift is in-process (no external `cc`, unlike
  libriscv) — a point in its favor, but it is still tens of kLoC in
  the trusted base.

### Non-goals
Replacing the hand-written emitters wholesale; using Cranelift for
cold-start; an aarch64 tier-2 in the same milestone (x86_64 first,
where the coverage gap is).

### Success criteria
With the feature on: div/rem/mulh blocks compile instead of falling
back; a long-running workload (QuickJS fib/sort) shows a measurable
speedup from tier-up with no cold-start regression when the feature is
off; the differential/translation-validation leg is green; the
decision doc has a security sign-off line.

---

## Sequencing

M22 assurance is partly independent and can run alongside M18–M21
(the Kani/property work needs no new features; the Sail co-sim is pure
upside; the TLA+ scheduler spec *gates* M19). M23 gas is small and
self-contained — do it whenever a metered use case is real. M24
Cranelift is the largest and most optional — its lab evidence is
banked, so it can wait for a workload that the baseline tier
demonstrably leaves on the table (the showdown's allocation-heavy qjs
numbers are the current candidate). None of the three block the v0.1
release.

---

## The north star beyond these

**`docs/roadmap-m25-moonshot.md`** sets the long-shot target the
M18–M24 work aims at: running **real CPython** and a **production JS
engine** (V8/JSC/SpiderMonkey), not the embedded-class MicroPython /
QuickJS we ship today. Its lower rungs are the most demanding
acceptance test for the M18–M21 syscall/thread/IO arc; its top rung
(risky's JIT hosting a JS engine's *own* JIT — guest self-modifying
code) is genuinely novel for this class of sandbox.
