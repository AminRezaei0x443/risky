# M29 — capsule format, manifest serialization, signing & provenance

**Release:** v0.5.0 (`rc-0.5`). **Status:** M29 core done (grammar + container +
ed25519 signing + CLI). Provenance/SBOM population, AOT-payload wiring, and
runtime `Cap` conversion follow in M30/M33.

## What shipped

New crate **`risky-capsule`** — the unit of trust for the tool-runtime product.

**M29.1 — versioned permission grammar.** A stable, serde-serialized schema
(`CapSpec`, `PathSpec`, `FileOpsSpec`, `NetSpec`, `RngSpec`, `ManifestSpec`)
mirroring the runtime `Cap`/`Caps` but decoupled from runtime internals, so the
on-disk format can stay stable while the runtime evolves. Carries an explicit
`grammar_version` and a `MAX_CAPS = 256` bound (adversarial-input guard); both
enforced by `ManifestSpec::validate`.

**M29.2 — the `.capsule` container.** `magic("RISKYCAP") + postcard(SignedCapsule)`.
The signed portion (`CapsuleBody`) carries: format version, `execution_profile`
(`Mcp | Consensus`), name, payload kind (`Elf | Aot`), **payload SHA-256**,
canonicalized manifest, resource envelope (fuel/mem/wall), and provenance
(source hash, builder, reproducible flag, SBOM). The payload hash lives inside
the signed body, so one signature binds both metadata and payload.

**M29.3 — signing + trust boundary + CLI.** ed25519 (`ed25519-dalek`) over the
canonical `postcard` encoding of the body. Loading is two-stage, mirroring the
M27 AOT discipline:

```
bytes ──from_bytes──▶ SignedCapsule (inert)
                          │ verify(trusted): grammar ✓ payload-hash ✓ signer ✓ signature ✓
                          ▼
                     VerifiedCapsule  ── the only type that exposes .payload()
```

Manifests are **canonicalized** (caps sorted by encoding) before signing, so the
same logical manifest always yields the same bytes and the same
`content_hash()` on any host — that hash is the capsule's content commitment
(and an on-chain code commitment for the `Consensus` profile).

CLI `capsule`: `keygen | sign | verify | inspect`.

## Correctness

**8/8 unit tests:** sign→verify round-trip; tampered payload; tampered body;
untrusted signer; bad magic; grammar-version enforced; oversize manifest;
**order-independent content hash** (same caps in different order → identical
hash).

**CLI end-to-end** on a real 24 MiB CPython ELF:

| step | result |
|---|---|
| `keygen` | 32-byte ed25519 key + public key |
| `sign` (24 MiB ELF, fuel 50 M) | capsule = **24 512 516 B** (payload + ~220 B header/sig/manifest) |
| `verify` correct key | **VERIFIED** — content hash `1da4d362…`, 1 cap |
| `verify` wrong key | **error: untrusted signer** (exit 1) |
| flip 1 byte, `verify` | **error: payload hash mismatch** (exit 1) |
| `inspect` | prints body without verifying, as intended |

Signing overhead is ~220 bytes regardless of payload size — the container is the
payload plus a small signed header, not a re-encoding.

## Insights

- **Format decoupled from runtime types on purpose.** Defining the grammar in
  `risky-capsule` (not `#[derive(Serialize)]` on the runtime's `Cap`) means a
  security-critical wire schema with its own version, independent of internal
  refactors — the right call for something signatures commit to.
- **`postcard` gives canonical bytes for free.** It's already a workspace dep,
  is deterministic (no map-ordering nondeterminism), and `no_std`-friendly, so
  the signed encoding is reproducible without pulling a JSON/CBOR canonicalizer.
- **serde has no array impl > 32**, so the 64-byte signature is a `Vec<u8>`
  (checked back to `[u8; 64]` on verify). A small, self-documenting concession.
- **Blockchain-open by construction:** the content hash is deterministic and the
  `Consensus` profile is a first-class enum arm — nothing here forecloses an
  on-chain capsule.

## Remaining in the arc

- Populate provenance/SBOM from `capsule build` (M33) and wire `PayloadKind::Aot`
  to the M27 artifact.
- `SignedCapsule` → runtime `Caps`/`Manifest` conversion, used at instantiate
  (M30 policy intersection, M34 gateway).
- Fuzz the container parser + manifest deserializer to convergence (M35).
