# M35 — signed registry + pull-time policy gate + hardening

**Release:** v0.8.0 (`rc-0.8`). **Status:** registry core + hardening seed done.
Behavioral certification (canary-run) and a full fuzz corpus are follow-ons.

## What shipped

`risky_capsule::registry` — the supply-chain control point.

- **`push`** verifies a capsule's signature before storing it (filesystem-backed).
- **`list`** enumerates stored capsules.
- **`pull`** re-verifies against a trusted signer set **and refuses any capsule
  whose manifest exceeds local policy** — the pull-time gate, via M30
  `Policy::admits` (every required cap must be `subsumes`-covered by the policy).
  An untrusted signer or an over-privileged manifest never reaches the runtime.

**M35.3 hardening seed:** a robustness test drives `SignedCapsule::from_bytes`
with hundreds of adversarial byte patterns (with and without the magic) and
asserts it **rejects, never panics** — the parser is adversarial-input surface
from day one.

## Correctness

**4 new tests** (25/25 in `risky-capsule`):

- `push_list_pull_within_policy` — round-trip; a capsule requesting fuel ≤ 1000
  pulls cleanly under a fuel-≤5000 policy.
- `pull_refuses_untrusted_signer` — a capsule signed by key A is refused when the
  trusted set is `{B}`.
- `pull_refuses_over_privileged` — a capsule requesting `Net → evil.example` is
  refused under a `Cycles`-only policy (`OverPrivileged`).
- `from_bytes_never_panics_on_garbage` — parser robustness.

0 clippy warnings.

## Insight

The gate is the whole security value of a registry: it composes M29 (signature),
M30 (subsumption), and the trust set into one decision — *is this exact code,
from a signer I trust, asking for no more than I allow?* Because it reuses the
same `subsumes` relation the gateway enforces at call time (M34) and that M13.8
model-checked with Kani, "admitted at pull" and "enforced at run" are the same
predicate, not two drifting checks.

## Remaining

Behavioral certification (M35.2: run against canaries + adversarial inputs, diff
observed audit vs declared manifest, emit a signed behavior report) and a
coverage-guided fuzz corpus for the container/grammar parsers.
