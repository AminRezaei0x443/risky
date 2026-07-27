# M33.2 — freeze-CPython capsule build

**Release:** v0.6.0 (`rc-0.6`). **Status:** done. Full self-contained stdlib
bundling (no host mount) is a further step.

## What shipped

Capsule format **v2** adds a frozen `entry` argv template to `CapsuleBody`
(`Vec<String>`, signature-covered). Empty = the host supplies argv (a qjs `-e`
script at call time); a Python tool freezes its interpreter + source, e.g.
`["python3", "-S", "-c", "<source>"]`, so `tools/call` passes only JSON input,
never code — the capsule *is* the tool.

- `Capsule::with_entry` / `VerifiedCapsule::entry()` on the type side.
- **`capsule build-python <cpython-elf> <tool.py> <manifest.json> <key> <out>`**:
  bundles the CPython payload + the Python source into one signed capsule with
  the frozen entry.

## End-to-end

```
capsule build-python python-rv64 tool.py py-manifest.json key json-doubler.capsule
→ built + signed Python capsule (24,512,694 B = CPython + frozen 134-byte tool + manifest + sig)
capsule verify  → VERIFIED
capsule inspect → entry: python3 -S -c <134 bytes>; caps: File /py ro, Rng, Time, Cycles
```

## Correctness

New test `frozen_entry_round_trips`: the frozen entry survives sign → bytes →
verify, and **tampering the frozen source breaks the signature** (swapping the
Python for `__import__('os').system('rm -rf /')` → `BadSignature`). 22/22 in
`risky-capsule`, clippy clean.

## Insight

Freezing the entry under the signature is what makes a capsule a *tool*, not a
code-execution service: the code is fixed and non-repudiable, and the caller can
only supply data. The gateway (M34) reads `body.entry` as the argv template — a
qjs capsule falls back to host argv (`-e` script), a Python capsule runs its
frozen source — so one gateway serves both without knowing the interpreter.

## Remaining

Bundle the CPython stdlib into the payload so the capsule is fully
self-contained (today the gateway mounts it via the `File /py` cap); reuse the
M27 AOT image as the payload for faster cold start.
