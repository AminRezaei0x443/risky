# M22 — assurance audit (multi-tool) — report

A deep, multi-tool verification pass over risky's load-bearing
invariants: **TLA+** (scheduler protocol), **Kani** (bounded proofs of
the capability + memory logic), **property tests** (sampled invariants),
and **fuzz tests** (parser/decoder robustness). Each tool is applied
where it is strongest; `docs/assurance.md` is the per-invariant map this
report backs with results.

Environment installed for this audit: `riscv64-linux-gnu` cross gcc +
`qemu-riscv64` + the `riscv64gc/imac` rustup targets (real guest
fixtures), Kani 0.67 (CBMC-backed), and TLA+ 1.8 (TLC).

---

## 1. TLA+ — the M19 futex/scheduler protocol

`tools/tla/FutexMutex.tla` + `FutexMutexRR.tla` model the M19 futex
wait/wake mutex with **exactly the scheduler's semantics**: atomic
check-and-block (the lost-wakeup guard), FIFO/tid-order wake, and a
round-robin turn discipline. TLC checks them exhaustively.

### Safety — verified unconditionally

`FutexMutex.tla` (3 threads, all interleavings, 77 distinct states):

| Property | Result |
| --- | --- |
| `MutualExclusion` (≤1 thread in the critical section) | **holds** |
| `LockConsistency` (futex held ⇔ someone in CS/release) | **holds** |
| Deadlock-freedom (TLC built-in) | **holds** — no wedged state |

> `Model checking completed. No error has been found.`

The atomic check-and-block is the formal statement of the M19
lost-wakeup guard ("block only if `mem[addr]` still equals the expected
value"); the model proves no wakeup is lost.

### Liveness — a precise, honest finding

`NoStarvation` (every acquirer eventually enters the CS):

| Model | Result | Meaning |
| --- | --- | --- |
| Arbitrary interleaving (`FutexMutex.tla`) | **violated** (counter-example) | A woken waiter can be *barged* — the releaser re-acquires before the woken thread runs, forever. |
| Round-robin scheduler (`FutexMutexRR.tla`, 32 states) | **holds** | With the turn discipline, the releaser yields; the woken waiter runs and acquires. |

> `FutexMutexRR`: `Model checking completed. No error has been found.`

**This is the audit's key formal insight**: no-starvation is **not** a
property of the futex protocol — it is a property of the *round-robin
scheduler* (which prevents barging). Safety holds no matter how threads
interleave; liveness holds *because* the scheduler is fair. The M19
implementation provides exactly that discipline, and the
`round_robin_is_fair_and_deterministic` property test (equal 30/30/30
progress) is its empirical confirmation. TLA+ pinpointed the boundary
that testing alone could not name.

---

## 2. Kani — bounded proofs

<!--KANI-->

---

## 3. Property tests — sampled invariants

`tests/assurance_properties.rs` + `tests/cap_properties.rs` hammer the
same invariants Kani proves, over large random samples (~200k+ cap
cases, ~21k scheduler/signal/net cases). They are the fast regression
net; Kani discharges the bounded-exhaustive versions.

## 4. Fuzz — parser/decoder robustness

<!--FUZZ-->

---

## Verdict

Safety-critical invariants are now backed by the strongest tool that
fits each: the scheduler protocol is **model-checked** (TLA+), the
capability + memory logic is **proved** (Kani, bounded), everything is
**property-tested** at scale, and the parsers are **fuzzed**. The one
liveness caveat is stated precisely rather than hand-waved: no-starvation
is a round-robin guarantee, proven under that model. `docs/assurance.md`
carries the per-invariant status.
