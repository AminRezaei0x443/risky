# M30 — host policy engine + capability drift

**Release:** v0.6.0 (`rc-0.6`). **Status:** done.

## What shipped

`risky_capsule::policy` — the permission layer. A capsule *declares* a
`ManifestSpec`; the host *decides* a `Policy` (grant ceiling, same grammar). The
effective grant is `manifest ∩ policy`, computed by `Policy::restrict`, resting
on `subsumes` — the capability-subsumption relation (the capsule-grammar
analogue of the runtime's M13.8 scope checks).

Subsumption is **sound, not necessarily complete**: when coverage can't be
proven we don't grant. Per-kind rules:

- **File** — every requested path must be covered by a policy path
  (`path_covers`: prefix/exact/glob, conservative), and ops are intersected
  (`read/write/stat` min).
- **Mem** — read/write ranges intersected; dropped if both empty.
- **Net** — dials kept only if a policy `NetSpec` covers them (`*` host / `0`
  port wildcards); listen ports intersected.
- **Cycles** — `min` with `0 = unlimited`.
- **Time** — coarser (larger ns) wins (more restrictive).
- **Rng** — a policy `Seed` forces determinism; else the request stands.
- **Spawn** — child-hash set intersection.
- **Any kind with no policy cap → dropped** (default-deny).

`manifest_diff` reports capability drift (added/removed caps) between two capsule
versions; `ManifestDiff::widened()` flags a version that asks for more.

## Correctness

**5/5 tests:**

- `restrict_narrows_and_stays_subset` — a real case (policy: read-only `/data`,
  dial github:443, fuel ≤ 1e6; manifest wants read+**write** `/data/in.txt`,
  dial github + **evil.example**, fuel **unlimited**). Result: write stripped,
  evil dropped, fuel capped at 1e6 — and **every** effective cap is asserted
  `subsumes`-covered by *both* manifest and policy.
- `host_cannot_widen` — a manifest path the policy doesn't cover (`/etc/passwd`
  under a `/data`-only policy) is dropped entirely.
- `no_policy_cap_kind_drops_it` — a manifest `Net` under a `Net`-less policy is
  dropped.
- `drift_detects_new_permissions` — v2 adding `Net` → `widened() == true`.
- `subsumes_self_and_rejects_wider` — read-only does not subsume read+write.

0 clippy warnings.

## Insight

This is the clause the strategy calls "the permission system MCP never had":
the manifest *is* the tool's declared scope, the host intersects it down, and
the result is provably `⊆` both — the host can never accidentally widen. Because
it lives in the capsule grammar (not the runtime), the same engine gates a
signed capsule at pull time (M35) and at instantiate time (M34), and the
subsumption proofs it rests on are the ones M13.8 already model-checked with
Kani.

## Remaining in v0.6

M32 broker (handles-not-secrets) and M33 SDK (`@tool` → signed capsule) complete
the release; the effective manifest here becomes the runtime `Caps` the gateway
enforces.
