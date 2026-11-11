# M35.2 — behavioral certification

**Release:** v0.8.0 (`rc-0.8`). **Status:** core done. Canary-secret injection
and embedding the signed report into capsule provenance are follow-ons.

## What shipped

`risky_gateway::certify` — run a capsule against canary/adversarial inputs and
check its **observed** behavior against its **declared** manifest. `RunReport`
now carries the full audit chain (M31.1); `certify(name, payload, manifest,
inputs, mem)` executes each input and produces a `CertReport`:

- per-input `CertRun`: outcome code, instret, audit head, the distinct syscalls
  the guest issued, capability `denials` observed, and whether it `trapped`;
- an overall `CertVerdict`: **Clean** (no denials, no traps), **Denials** (the
  guest tried something outside its grant), or **Trapped** (crashed on an input).

## Correctness

`certify_reports_clean_behavior` (hermetic): a pure compute loop certified
against a canary and an adversarial input stops on its fuel budget with **no
syscalls, no denials, no trap → Clean**, and `declared_caps` is reported. 6/6
gateway tests; 0 clippy.

## Insight

Because caps are *enforced* (default-deny), a `denial` in the audit means the
capsule **tried** something outside its granted set — evidence of over-
declaration or an attack, not a policy that let it through. So certification is
the dynamic complement to M30's static pull-gate: M30 refuses a capsule that
*declares* too much; certification catches one that *behaves* beyond (or crashes
on) its inputs, and — since it reuses the same audit chain the gateway emits per
call (M31) — the report is the same tamper-evident evidence a reviewer replays.

## Remaining

Inject canary secrets/files (M31 record + M32 broker) so certification exercises
the credential path, and embed the signed `CertReport` back into the capsule's
provenance (M29) as a distributable behavior attestation.
