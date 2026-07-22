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

## 2. Kani — bounded proofs (machine-checked)

Kani 0.67 (CBMC-backed) discharges the decidable capability + signal
logic **exhaustively over bounded inputs** — the proved form of what
`tests/cap_properties.rs` samples. Proof harnesses live in `#[cfg(kani)]`
modules in `caps.rs` / `signals.rs`; run with `cargo kani -p
risky-runtime`.

| Harness | Property proved | Result |
| --- | --- | --- |
| `fileops_covers_sound` | `FileOps::covers(g,r)` ⟹ g includes every op r needs | **verified** |
| `range_covers_sound` | if a granted Mem range covers a required one, every required address is granted (∀ addresses) | **verified** |
| `cycles_unlimited_convention` | the `0`/`u64::MAX` unlimited convention is exact | **verified** |
| `sigset_with_implies_has` | adding a signal makes it a member (∀ sig 1..64) | **verified** |
| `sigset_with_preserves_others` | `with` never disturbs a different signal's membership | **verified** |
| `sigset_remove_clears` | `remove` clears exactly the target bit | **verified** |

> `cargo kani -p risky-runtime`: **0 of 60 checks failed; 6 harnesses
> verified, 0 failures.**

These are *proofs*, not samples: `range_covers_sound` quantifies over
**all** `u64` addresses (CBMC reasons symbolically), and the `SigSet`
proofs cover every signal 1..64. The string-heavy `PathPattern::covers`
stays property-tested (glob matching over unbounded strings is outside
Kani's tractable range); its numeric/bitset foundations are proved here.

Cost: the `#[cfg(kani)]` modules are compiled out of the normal build
(the `--cfg kani` flag is registered in the workspace lints, so no
warning), and add zero to the shipped binary.

---

## 3. Property tests — sampled invariants

`tests/assurance_properties.rs` + `tests/cap_properties.rs` hammer the
same invariants Kani proves, over large random samples (~200k+ cap
cases, ~21k scheduler/signal/net cases). They are the fast regression
net; Kani discharges the bounded-exhaustive versions.

## 4. Fuzz — parser/decoder robustness (coverage-guided libFuzzer)

Real cargo-fuzz / libFuzzer targets in `fuzz/` (in addition to the
seeded `tests/fuzz_lite.rs` property-fuzz). Each was run on this host;
**zero crashes, panics, or timeouts**:

| Target | What it fuzzes | Runs | Result |
| --- | --- | ---: | --- |
| `elf_parse` | `Elf64::parse` on adversarial bytes | 38.1 M | no crash |
| `decode` | `decode` (32-bit word) + RVC `decompress` (16-bit) | 43.9 M | no crash |
| `module_from_elf` | full `Module::from_elf` parse+predecode pipeline | 15.5 M | no crash |

~**97 M executions**, 0 findings, at 0.3–0.7 M exec/s. The corpora are
kept out of git (`fuzz/corpus`, `fuzz/artifacts`); re-run with
`cargo +nightly fuzz run <target> -- -max_total_time=N`.

This is the adversarial-guest surface from the threat model
(`docs/SECURITY.md`): a crafted ELF or instruction stream must never
panic the host — only return a typed error. The fuzzers exercise
exactly that, coverage-guided, far past what the seeded corpus reaches.

---

## Verdict

Safety-critical invariants are now backed by the strongest tool that
fits each: the scheduler protocol is **model-checked** (TLA+), the
capability + memory logic is **proved** (Kani, bounded), everything is
**property-tested** at scale, and the parsers are **fuzzed**. The one
liveness caveat is stated precisely rather than hand-waved: no-starvation
is a round-robin guarantee, proven under that model. `docs/assurance.md`
carries the per-invariant status.
