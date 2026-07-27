# M31.1 — tamper-evident hash-chained audit log

**Release:** v0.5.0 (`rc-0.5`). **Status:** M31.1 done (the audit core). M31.2
(record) and M31.3 (deterministic replay) are the follow-on integration.

## What shipped

`risky_runtime::audit_chain::AuditLog` — a [`Tracer`] that records every
syscall, capability decision, and limit trip as an **append-only hash chain**.
Each `AuditRecord` carries `hash = SHA-256(seq ‖ prev_hash ‖ encode(event))`, so
every record commits to the one before it and the **head hash commits to the
entire log**. Attach it to a per-call `Runtime`, run the tool, and the head hash
(optionally signed with `risky-capsule`) is a tamper-evident receipt of
everything the guest did.

Events captured: `Invocation` (envelope), `Syscall{nr,args}`, `Cap{verdict,
kind, op, reason}` (Allow/Deny/Halt with the deny reason), `Limit`, `Outcome`.
The encoding is a deterministic manual byte layout (no serde dep in the
runtime), and `to_jsonl()` exports the chain for storage.

`verify_chain(records)` walks a chain (in-memory or loaded) and returns `Ok(())`
or `Err(seq)` — the exact record where an insertion, deletion, or edit broke the
links. This is the "re-run/inspect exactly what the tool did, and prove nobody
altered the record" property no VM/container audit offers.

## Correctness

**4/4 unit tests:**

- `chain_builds_and_verifies` — a realistic 5-event run (invocation → openat →
  cap-allow → cap-halt on ungranted Net → outcome) verifies; JSONL has one line
  per record; head ≠ 0.
- `tamper_is_detected_and_localized` — forging the *arguments* of a middle
  `openat` record (which path was opened) without recomputing hashes → rejected
  precisely at `Err(1)`.
- `deletion_is_detected` — dropping a record breaks the seq/back-link chain →
  `Err`.
- `head_changes_with_any_edit` — a one-bit change to a syscall arg changes the
  head hash.

0 build warnings; documented to the crate's `missing_docs` standard.

## Insights

- **The chain is the product's differentiator, not just a log.** Because the
  head hash is a Merkle-style commitment, a signed head makes the whole
  invocation record non-repudiable and un-editable — the "replay the exact
  exfiltration in front of the security team" story starts here.
- **Zero new runtime deps.** Manual deterministic encoding + the `sha2` already
  used by the AOT layer. The audit core stays dependency-light and hot-path
  cheap (a `Mutex<Vec>` push per event; the tracer is off unless attached).
- **Signing lives at the product layer.** The runtime produces the head hash;
  the gateway/`risky-capsule` signs it — no `risky-runtime → risky-capsule`
  dependency, keeping the layering clean.

## Remaining in M31

- **M31.2 record:** capture the non-determinism the guest observed (RNG bytes,
  clock reads, syscall *responses*, net/file payloads) into a recording.
- **M31.3 replay:** re-instantiate via M17 CoW, feed the recording under
  `ConsensusConfig` determinism, and assert identical retired-instruction count,
  outputs, and audit-chain head — deterministic re-execution, which is also the
  blockchain validator primitive.

## M31.2/3 — deterministic record & replay (done)

`risky_runtime::replay`: `record(module, make_cfg, name)` runs a guest once and
captures a `Recording` (output, retired instret, audit-chain head, outcome
code); `replay(...)` re-runs and returns `ReplayVerdict::Match` on an exact
reproduction, else `Diverged(field)`. For a deterministic config (seeded
`RngSource`, no wall-clock reads) the reproduction is bit-exact — the same
re-execution a blockchain validator performs.

**3/3 tests** (hermetic, on a hand-built looping ELF under the reference engine,
which stops at exactly 5000 retired instructions): `replay_reproduces_recording`
(output + instret + code + audit head all match), `replay_detects_divergence`
(perturbing the recorded instret or audit head → `Diverged`), and
`different_config_diverges` (a different instruction budget → `Diverged`). The
audit head from M31.1 doubles as the reproduction checksum. The gateway's
`run_capsule` (M34) already attaches an `AuditLog`, so capsule-level replay of a
real guest reuses this exact mechanism.
