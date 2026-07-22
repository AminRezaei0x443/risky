# Assurance map

Per load-bearing invariant: what is **proved**, **model-checked**,
**fuzzed**, **property-tested**, or **assumed** — and what remains open.
This is the honest companion to `docs/SECURITY.md`; it is deliberately
explicit about the gap between "tested" and "proved" so no one
over-trusts the sandbox.

Levels, strongest first:
- **Proved** — machine-checked exhaustively (Kani). *(6 harnesses
  discharged — `FileOps::covers`, `range_covers`, cycles convention,
  `SigSet` ops; see `docs/bench/m22-assurance-audit.md`.)*
- **Model-checked** — design verified over all interleavings (TLA+).
  *(M19 futex/scheduler: safety proved unconditionally, liveness under
  round-robin — `tools/tla/`, `docs/bench/m22-assurance-audit.md`.)*
- **Property-tested** — invariant checked over a large random sample
  (the sampled form of a future proof). **In place today.**
- **Fuzzed** — no panic/UB over random/adversarial inputs.
- **Tested** — specific cases (unit/integration/differential).
- **Assumed** — relied on, not verified (documented trust boundary).

## Capability & sandbox logic

| Invariant | Level today | Where | Proof target |
| --- | --- | --- | --- |
| `PathPattern::covers` is sound (a claimed cover matches every path the requirement matches) | Property-tested (200k samples) | `tests/cap_properties.rs` | Kani (M22.1) |
| `FileOps::covers` is sound | **Proved (Kani)** + property-tested | `caps.rs` `kani_proofs`, `tests/cap_properties.rs` | ✓ |
| `Manifest::validate` ⇒ runtime gate allows a witness path | Property-tested (50k) | `tests/cap_properties.rs` | Kani |
| `Caps::allows_dial` matches iff `Any` or the exact target is granted | Property-tested (4k) | `tests/assurance_properties.rs` | Kani |
| HostDirFs confinement: no guest path escapes the mount root | Tested (escape-attempt suite) | `vfs_v2` tests | Kani/openat2 hardening (M18 follow-up) |
| default-deny: ungranted boundary syscalls denied | Tested | `tests/cap_gating.rs` | — |

## Scheduler & signals (M19/M20)

| Invariant | Level today | Where | Proof target |
| --- | --- | --- | --- |
| Scheduling is deterministic; futex mutual-exclusion + deadlock-freedom | **Model-checked (TLA+)** + property-tested | `tools/tla/FutexMutex.tla`, `tests/assurance_properties.rs` | ✓ |
| Global instruction budget never exceeded; exact at exhaustion; per-thread sum = global | Property-tested (3k) | `tests/assurance_properties.rs` | TLA+ |
| Futex: no lost wakeup (atomic check-and-block) | **Model-checked (TLA+)** | `tools/tla/FutexMutex.tla` | ✓ |
| All-blocked ⇒ `Deadlock`, never a hang | Tested | `sched` tests | TLA+ |
| Signal delivery never yields a *blocked* signal | Property-tested (5k); `SigSet` ops **proved (Kani)** | `tests/assurance_properties.rs`, `signals.rs` `kani_proofs` | ✓ |
| `sigreturn` restores exactly the pre-delivery mask | Property-tested (2k) | `tests/assurance_properties.rs` | Kani |
| SIGKILL/SIGSTOP uncatchable/unblockable | Tested | `signals` tests | — |

## Memory & parsing robustness

| Invariant | Level today | Where | Proof target |
| --- | --- | --- | --- |
| Decoder never panics on any 32-bit word | **Fuzzed (libFuzzer, 44M runs)** + seeded | `fuzz/decode`, `tests/fuzz_lite.rs` | — |
| RVC decompressor never panics | Fuzzed | `tests/fuzz_lite.rs` | Kani |
| ELF parser rejects garbage, never panics | **Fuzzed (libFuzzer, 38M runs)** + seeded | `fuzz/elf_parse`, `tests/fuzz_lite.rs` | ✓ |
| Arena access never panics; bounds/perm enforced | Fuzzed + Tested | `tests/fuzz_lite.rs`, `risky-memory` | Kani on `check_access` |
| Interpreter never panics on random text | Fuzzed | `tests/fuzz_lite.rs` | — |
| CoW store path never advertises W for a shared page | Tested | `risky-memory` `sparse` tests | Kani |

## ISA correctness

| Invariant | Level today | Where | Proof target |
| --- | --- | --- | --- |
| Engines agree (ref = fast = jit) on outcome + final state | Tested (differential, full corpus × 3 engines) | `tests/differential.rs`, `upstream_riscv_tests.rs` | Sail co-sim (M22.2) |
| RV64GC conformance | Tested (18/18 upstream groups × 3 engines) | `tests/upstream_riscv_tests.rs` | Sail co-sim |
| JIT preserves interpreter semantics | Tested (differential) | as above | Translation validation (M24.4) |
| FP is IEEE-754 exact incl. canonical NaN | Tested (conformance uf/ud) | as above | Sail |

## Assumed (documented trust boundaries — `docs/SECURITY.md`)

- The OnDisk JIT cache directory is host-trusted (keyed + version-checked
  but **not signed**).
- The embedder supplies sane `RuntimeConfig`/caps and a trustworthy
  `Dialer`/`SyscallHandler`; a passthrough handler or `permissive_legacy`
  is outside the model.
- No side-channel / Spectre resistance in-process.
- FP transcendentals follow libm (may differ across libm versions) — not
  consensus-grade unless the M23 `ConsensusMode` FP path is used.
- HostDirFs confinement is resolve-then-open (not `openat2`-atomic); the
  host directory is embedder-controlled, so the TOCTOU window is not a
  guest capability.

## How to raise a level

The property tests are written to be *directly* liftable to Kani: each
`for seed in … { assert!(inv) }` becomes `#[kani::proof] fn() {
let x = kani::any(); assume(bounds); assert!(inv) }`. Sail co-sim and the
TLA+ scheduler spec are new artifacts (external tooling), tracked in
`docs/roadmap-m22-m24.md` M22. Nothing here claims "proved" until a tool
discharges it — the table says exactly where each invariant stands.
