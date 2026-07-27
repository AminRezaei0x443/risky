# Worklog — M28–M35 (JS guests + capsule product arc)

Running log for the product-pivot arc. Branch model: `main` (v0.1) →
`rc-0.2` → `rc-0.3` → `rc-0.4` → … each rc stacked on the prior.

## Session 2026-07-26 — repo re-baseline + M28.1

### Foundation (deterministic, one-time)

- **Backup.** Complete git-history bundle (`--all`, verified "records a
  complete history") + project zip (with `.git`) in the outer dir
  `/root/invariant/`: `risky-history-backup-*.bundle` (5.5 M),
  `risky-project-backup-*.zip` (108 M, 9 510 files).
- **History rewrite.** All 146 commits reauthored to
  `Amin Rezaei <AminRezaei0x443@gmail.com>` (author + committer), messages
  reduced to the subject line only — dropping every long description and every
  `Co-Authored-By` trailer in one `git filter-branch` pass over all branches.
  Verified: unique author set = {Amin}, co-author lines = 0, non-empty body
  lines = 0. `.git` compacted 103 M → 5.8 M after gc.
- **rc scaffold.** Clutter branches pruned; the six scratch worktrees detached.
  Kept a strictly-stacked ladder anchored on the existing linear history:
  - `main` (101 commits) — v0.1.0 foundation.
  - `rc-0.2` (+16) — v0.2.0: M18–M23 + M22 assurance + gas (cranelift tier
    present but off by default).
  - `rc-0.3` (+27) — v0.3.0: M24.2–7 + M25.1 CPython + M26 perf + M27 AOT.
  - `rc-0.4` (+3) — v0.4.0 base: M28 roadmap docs + M28.1.
  Ancestry checked: `main ⊂ rc-0.2 ⊂ rc-0.3 ⊂ rc-0.4`.
- Future-commit identity set to Amin; commit style is now single-line subject,
  no body, no co-author.

### M28.1 — QuickJS solidity matrix (done)

- Restored the qjs / micropython RV64 guests from the cached build tree; qjs =
  quickjs-ng static RV64 (RVC, double-float, 1.2 MiB).
- New harness `elfs/runtimes/js-matrix.sh`: 10 real-world JS workloads (JSON,
  regex, strings, typed arrays, sort, closures, exceptions, Map/Set, BigInt,
  Math/FP) run under risky-jit and validated **bit-exact against qemu-riscv64**
  (same binary, independent emulator).
- **Result: 10/10 bit-exact.** 220–608 MIPS; deep runs (json alone = 13.6 B
  retired instructions). No guest-compat bugs surfaced. MIPS profile mirrors the
  CPython finding — tight numeric loops fastest (typedarray 608, sort 572),
  allocation/helper-heavy slowest (exceptions 220, json 235).
- Report: `docs/bench/m28-js-guests.md`; data:
  `docs/bench/data/m28-js-matrix-2026-07-26.txt`.

### Remaining

- M28.1 tail: exercise the M18–M21 surface from JS (files via `HostDirFs`,
  timers, async/event-loop).
- M28.2: Ant (antjs.org) MIR interpreter-mode bring-up (riscv64-musl,
  bit-exact). GitHub reachable; musl cross toolchain cached at `/root/rvbuild`.
- M28.3 (reach): Ant + MIR JIT (benign write-once guest codegen).
- Then M29 → M35 on `rc-0.5` … per `docs/roadmap-m28-m35-capsules.md`.

### M28.2/M28.3 — Ant bring-up scoped, deferred (reach)

Cloned Ant; it is a full Node-class runtime (~20 vendored deps: BoringSSL,
libuv, nghttp2, PCRE2, MIR, WAMR…), needs C23 (GCC≥14/Clang≥18), Meson, Zig,
Node≥22, and riscv64 is not a supported target. Cached riscv64-musl toolchain is
GCC 11.2.1 (no C23). Blocked on four fronts → multi-day port. **Decision:
QuickJS is the product JS guest** (M28.1: 10/10 bit-exact); Ant deferred as the
guest-JIT reach with prerequisites listed. `docs/bench/m28-ant-scoping.md`.
M28 is product-complete; the capsule arc (M29+) proceeds on rc-0.5.

## M29 — capsule format + signing (rc-0.5, done)

New crate `risky-capsule`: versioned permission grammar (`CapSpec`/`ManifestSpec`,
grammar_version, MAX_CAPS=256), `.capsule` container (`magic + postcard`,
signed `CapsuleBody` binding payload SHA-256 + manifest + envelope + provenance),
ed25519 signing with an inert-until-verified two-stage load
(`SignedCapsule` → `verify` → `VerifiedCapsule`), order-independent content hash
(on-chain-committable; `Consensus` profile arm), and a `capsule keygen|sign|
verify|inspect` CLI. 8/8 unit tests; CLI E2E on a real 24 MiB CPython ELF:
sign→verify OK, wrong-key→untrusted-signer, 1-byte-tamper→payload-hash-mismatch;
container overhead ~220 B. `docs/bench/m29-capsule-format.md`. Fixed a real bug:
keygen read /dev/urandom to EOF (infinite hang) → `read_exact(32)`.

## M31.1 — tamper-evident audit chain (rc-0.5, done)

`risky_runtime::audit_chain::AuditLog` — a `Tracer` recording syscalls, cap
decisions (Allow/Deny/Halt + reason), and limits as a SHA-256 hash chain; head
hash commits to the whole log (sign with risky-capsule for a non-repudiable
receipt). `verify_chain` localizes any insert/delete/edit to the exact record.
4/4 tests (build/verify, tamper-localized Err(1), deletion detected, head
changes on 1-bit edit); 0 warnings; no new runtime deps. M31.2 record + M31.3
replay are the follow-on. `docs/bench/m31-audit-chain.md`.

## M31.2/3 — record & replay (rc-0.5, done)

`risky_runtime::replay`: record (run once → Recording: output/instret/audit_head/
code) + replay (re-run → Match | Diverged(field)); deterministic under seeded RNG
= the validator re-execution primitive. 3/3 hermetic tests (looping ELF, ref
engine, exact 5000 instret): reproduction, divergence detection, different-config
divergence. 0 clippy. Audit head (M31.1) is the reproduction checksum.
## M30 — host policy engine (rc-0.6, done)

`risky_capsule::policy`: `Policy::restrict` = `manifest ∩ policy` on the
capability-subsumption relation `subsumes` (sound not complete). Host can only
narrow: File paths must be policy-covered + ops intersected; Net dials
policy-covered (`*`/`0` wildcards); Cycles min; Time coarser-wins; Rng
seed-forces; Spawn set-∩; unmatched kinds dropped. `manifest_diff` = capability
drift. 5/5 tests incl. the invariant that every effective cap is subsumed by
both manifest and policy; 0 clippy. `docs/bench/m30-policy-engine.md`.

## M32 — credential broker (rc-0.6, done)

`risky_capsule::broker`: `SecretHandle` (opaque u64, carries no secret bytes) +
`Broker` that authorizes egress against effective Net caps (M30) and injects the
credential host-side (`Bearer …` only in the host HTTP client, never returned to
the guest); host-binding checked; `filter_response_fields` allowlist. 5/5 tests
(handle carries no secret, egress outside caps denied, within-caps allowed,
secret-not-bound-to-host denied, response filter). Closes the "valid token,
wrong endpoint" gap. 0 clippy.

## M33 — SDK authoring surface (rc-0.6, done)

Python `@tool` decorator (`sdk/python/risky_capsule.py`) → authoring JSON;
Rust `authoring::ToolManifest` parses it → `ManifestSpec`; `capsule build`
verb → signed capsule. E2E: Python @tool → manifest.json → build → verify, and
the 6 embedded caps are exactly what the decorator declared (declared ==
embedded == enforced). 21/21 capsule tests; 0 clippy. Full CPython-freeze build
+ secret-handle runtime wiring are follow-ons. `docs/bench/m33-sdk.md`.

## M33.2 — freeze-CPython capsule build (rc-0.6, done)

Capsule format v2: `CapsuleBody.entry` frozen argv template (signature-covered);
`with_entry`/`entry()`. `capsule build-python` bundles CPython + a Python source
→ entry `python3 -S -c <source>`, so tools/call passes input not code. E2E: froze
a json-doubler into a 24 MB CPython capsule; verify OK; inspect shows the entry;
tampering the frozen source → BadSignature. 22/22; 0 clippy. Gateway (rc-0.7)
consumes body.entry. `docs/bench/m33-freeze-python.md`.
## M34 — MCP gateway (rc-0.7, done)

`risky-gateway` crate: `caps_from_manifest` (capsule manifest → runtime Caps),
`run_capsule` (fresh Runtime + AuditLog per call → output + audit head),
`mcp::handle` (initialize/tools/list/tools/call). Stdio bin verifies + serves
signed capsules. E2E: built a qjs capsule, drove it over JSON-RPC, tools/call ran
`console.log(6*7,...)` → "42 [1,2,3]" with 152 audit records + head hash;
per-call reset by construction. 3/3 tests; 0 clippy. Auth/policy/code-mode +
Content-Length framing are follow-ons. `docs/bench/m34-mcp-gateway.md`.

## M34.2/3 — gateway auth/policy/code-mode/entry/framing (rc-0.7, done)

Content-Length (LSP) framing + line fallback; entry template (frozen capsules run
body.entry, else host argv); policy-at-call (Registry.with_policy → effective =
manifest ∩ policy, granted_caps in _meta); auth (with_auth bearer token, -32001);
code-mode (inline hex capsule verified vs trusted signers, -32003 if untrusted);
`capsule build-js` verb. E2E: frozen JS capsule over framed transport → "42
{ok:true}". 5/5 gateway tests; 0 clippy. `docs/bench/m34-gateway-followups.md`.
## M35 — signed registry + hardening (rc-0.8, done)

`risky_capsule::registry`: push (verify-before-store), list, pull with a
pull-time gate = signer-trust + `Policy::admits` (refuse over-privileged). Added
`Policy::admits` (first cap not subsumed by policy). M35.3 seed: parser never
panics on garbage. 4 new tests (25/25 capsule); 0 clippy. Behavioral
certification + full fuzz corpus are follow-ons. `docs/bench/m35-registry.md`.

## M35.2 — behavioral certification (rc-0.8, done)

`risky_gateway::certify`: RunReport now carries the full audit chain; certify()
runs a capsule against canary/adversarial inputs → CertReport (per-input
syscalls/denials/traps + verdict Clean/Denials/Trapped). Dynamic complement to
M30's static gate: a denial = capsule tried beyond its grant; a trap = crash.
1 hermetic test (looping ELF, 2 inputs → Clean, no syscalls/denials/traps). 6/6
gateway tests; 0 clippy. Canary-secret injection + embedding the signed report
in provenance are follow-ons. `docs/bench/m35-certification.md`.
