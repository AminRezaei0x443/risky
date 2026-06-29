# M14 — .risky pre-laid-out format — report

**Goal:** spawn-many serverless workloads get ≤ 1 ms cold start via a
pre-laid-out blob that skips ELF parsing + predecoding.

## What landed (M14.1)

- `Module::to_risky() -> Vec<u8>` / `Module::from_risky(&[u8], &cfg)`: a
  version-tagged (`RISKYv01`) framed binary holding entry, symbols, page size,
  the **predecoded slot tables**, and the ELF bytes. `from_risky` rebuilds a
  Module with no `Elf64::parse` and no predecode pass.
- serde derives on `Instr` / `Slot` / `PredecodedRegion` / `Predecoded`
  (risky-core, `no_std` + `alloc`); `postcard` for the container (risky-runtime).
- Tests: roundtrip runs bit-identically to `from_elf` (`hello` → Exited(0),
  same stdout); bad-magic → `ModuleError::RiskyFormat`.
- Bench: `module/musl_hello.from_elf` vs `module/musl_hello.from_risky`.

## Measured result — the serde approach is net-negative

| Build path | Time (musl_hello) |
| --- | ---: |
| `module/musl_hello.from_elf` (parse + predecode) | `[1.196 ms 1.271 ms 1.355 ms]` |
| `module/musl_hello.from_risky` (deserialize) | `[1.923 ms 2.052 ms 2.181 ms]` |

**`from_risky` is ~1.6× *slower* than `from_elf`.** The predecoded slot table is
large (one `Slot` per 2-byte half-word, including the `MID` sentinels for the
upper half of 4-byte ops), and postcard's per-`Instr` deserialization (variant
tag + field decode + bounds checks, per element) costs more than the native
predecode loop — which decodes a 4-byte instruction in one tight `match` and
fills the sentinel directly. Serialization cannot beat a fast native decoder
element-for-element.

## The real fix (documented, not yet shipped)

To actually hit the cold-start target the slot table must load by
**near-memcpy / mmap**, not per-element deserialize — PolkaVM's approach:

- Give `Slot`/`Instr` a fixed `#[repr(C)]` layout and store the slot vectors as
  raw bytes (the format is already build/version-tagged, so a layout change is
  a clean miss — same discipline as the OnDisk JIT cache's raw machine code).
- Load = bounds-check + copy/transmute the byte block to `[Slot]`. This trades a
  larger blob (≈ `size_of::<Slot>()` × half-words) for O(1)-per-element load.
- Caveat to resolve first: an enum `Slot` can carry uninitialized padding;
  reading it as bytes is UB. Either guarantee a no-padding `#[repr(C)]` layout,
  or switch the on-disk predecode representation to a `Pod` fixed-size record.

## Honest status

- ✅ Format + loader + version tagging + roundtrip/corruption tests — correct,
  and a useful self-contained distributable (and the future home for
  pre-compiled JIT blocks, per the roadmap).
- ❌ Cold-start speedup — **not delivered** by the serde encoding; the
  zero-copy slot table above is the path to the ≤ 1 ms target.
- ⏸ `risky-compile` CLI + `cargo-risky` — thin wrappers over `to_risky`;
  deferred until the format wins on load (no point shipping a tool that
  produces a slower-to-load artifact).
- Note: `Runtime::instantiate` still re-parses the ELF to stream PT_LOAD
  segments (`load_into`), a separate per-instance cost; a pre-extracted segment
  table in `.risky` would remove it.
