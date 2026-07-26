# M33 — capsule SDK (Python `@tool`) + `capsule build`

**Release:** v0.6.0 (`rc-0.6`). **Status:** authoring core done. The full
`capsule build` that freezes a CPython/JS image + AOT (reuses M27) is the
heavier follow-on; this delivers the authoring surface end-to-end.

## What shipped

- **Python SDK** (`sdk/python/risky_capsule.py`): a `@tool(network=…, secrets=…,
  files=…, fuel=…)` decorator that records a declarative manifest and
  `emit_manifest(fn, path)` that writes the authoring JSON. The handler is
  ordinary Python meant to run inside **real CPython** under risky — not a WASI
  subset.
- **Rust authoring bridge** (`risky_capsule::authoring`): parses the friendly,
  internally-tagged `ToolManifest` JSON into a validated, canonicalized
  `ManifestSpec` — so authors never touch postcard or serde enum encodings.
- **`capsule build`** CLI verb: payload + tool-manifest.json + key → **signed
  `.capsule`** carrying exactly the declared caps.

## End-to-end (the adoption wedge)

```
@tool(network=["api.github.com:443"], files={"read":["/input"],"write":["/output"]}, fuel=5_000_000)
def search_repositories(args): ...
        │  emit_manifest → manifest.json
        ▼
capsule build qjs manifest.json key gh-search.capsule
        │
        ▼
capsule verify → VERIFIED, and the 6 embedded caps are EXACTLY what the
decorator declared:
  File read /input · File write /output · Net dial api.github.com:443
  · Time 1ms · Rng HostEntropy · Cycles 5_000_000
```

## Correctness

**3/3 authoring tests** (plus the SDK's own self-check): friendly JSON parses to
the expected caps; **declared caps == embedded manifest** (the round-trip the
SDK relies on); malformed JSON rejected. Full `risky-capsule` suite now 21/21,
clippy clean.

## Insight

The guarantee that matters is **declared == embedded == enforced**: what a tool
author writes in the decorator is exactly what the capsule commits to under
signature (M29) and exactly what the host will intersect against policy (M30)
and enforce at the syscall boundary. `secrets` stay a host-side broker concern
(M32) — never embedded as values. Running against real CPython/JS is the
differentiator versus a ported-subset engine.

## Remaining

Freeze-the-interpreter `capsule build` (bundle CPython stdlib + M27 AOT into the
payload) and wire `secrets` handles into the runtime broker at call time (M34).
