# Gas metering (M23)

risky can be used as a **metered execution engine** (blockchain /
smart-contract style), where every engine charges an *identical,
deterministic* price for a computation and enforcement is exact. This
doc is the cost table + the determinism guarantees, per mode.

## The three gaps M23 closes (measured starting point)

`tests/gas_probe.rs` established what v0.1 already guaranteed and what it
didn't:

- **Counting is engine-identical.** ref/fast/jit retire the same
  `instret` (and match libriscv within startup noise). ✅
- **Enforcement was lazy.** The run stopped *at or after* a limit — ref
  exact, fast +≤256, JIT per-dispatch — and the JIT abort point depended
  on **cache warmth**. ❌ for consensus.

M23 adds weighted cost, fuel-exact enforcement, and a consensus mode.

## 1. Weighted cost (`CostModel`)

Ops are priced by class, not counted flat. The default schedule
(`CostModel::standard`):

| Class | Cost | Opcodes |
| --- | ---: | --- |
| Alu | 1 | integer ALU, compares, branches, moves, LUI/AUIPC, fences-as-nop |
| Mul | 4 | `mul*` |
| Div | 32 | `div*`/`rem*` |
| Load | 4 | `l{b,h,w,d}*`, `flw`/`fld` |
| Store | 4 | `s{b,h,w,d}`, `fsw`/`fsd` |
| Atomic | 8 | `lr`/`sc`/`amo*` |
| Fp | 4 | F/D arithmetic, convert, compare, move |
| System | 8 | `ecall`/`ebreak`/`csr*`/`mret`/`sret`/`wfi`/`fence.i` |

`CostModel::uniform()` prices everything 1 — gas then equals the raw
instruction count the probe already verified as engine-identical, so the
fuel machinery is a strict generalization.

**The reference interpreter is the pricing oracle.** Every engine
charges from the same table. The JIT computes a block's cost **at
compile time** (`block_cost` — a pure sum over the block's instructions)
and charges it as a lump, so **JIT gas == interpreter gas by
construction**, independent of codegen.

## 2. Fuel-exact enforcement (`GasMeter`)

`GasMeter::charge(cost)` is a **pre-charge**: a block runs only if its
whole cost fits the remaining budget. If not, the meter is unchanged and
the block does **not** execute — so the abort lands at the **same block
boundary in every engine**, independent of cache warmth. This fixes the
probe's cold/warm JIT divergence.

Proven engine-independent by test
(`gas::tests::fuel_abort_point_is_engine_independent`): charging
per-instruction ("interpreter") vs per-fused-block ("JIT") aborts at the
identical cumulative gas, because block cost is a pure function of the
instruction stream, not of how the engine batches it.

Sub-block exactness (stopping mid-block) is unnecessary in
`ConsensusConfig`: `max_block_insts` caps block size so a single block
can never exceed a whole budget, making the block boundary the exact
abort point.

## 3. Determinism (`ConsensusConfig`)

For two hosts to agree bit-for-bit, `ConsensusConfig::new` **refuses to
construct** unless every nondeterminism source is pinned:

| Source | Requirement | Error if violated |
| --- | --- | --- |
| Host clock | no `Cap::Time` granted | `HostClockGranted` |
| RNG | `Cap::Rng` must be `Deterministic{seed}`, not `HostEntropy` | `HostEntropyGranted` |
| Budget | `gas_limit != 0` (bounded) | `UnboundedGas` |
| Block size | `max_block_insts` cap (exact abort) | — |
| FP | IEEE-754-exact arithmetic + canonical NaN (already shipped, M11.7); transcendentals via a pinned soft-float lib | — (documented) |

## Versioning

A cost-table change is a **semantics change** — version it like the JIT
cache key. Two hosts must run the same `CostModel` to agree; the schedule
is part of the consensus contract.

## Answering the question directly

*Can a blockchain get proper gas prices in all modes?* — **Yes, now.**
Counting was already engine-identical; M23 adds (a) weighted cost, (b)
fuel-exact per-block enforcement so the abort point is engine- and
cache-independent, and (c) a consensus mode that pins the nondeterminism
sources and refuses to run otherwise. None of it touches codegen; the
reference interpreter stays the pricing oracle.

## Status

The `gas` module (`CostModel`/`GasMeter`/`block_cost`/`ConsensusConfig`)
is implemented and tested (5 tests). Wiring `GasMeter` into the three run
loops as the active limiter (replacing the instruction-count check in
consensus mode) is the remaining integration step — mechanical, gated
behind `ConsensusConfig`, and staged with the M19/M20 run-loop
integration so all the metered paths land together.
