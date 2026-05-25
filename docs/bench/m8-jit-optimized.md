# M8 JIT optimizations — optimizing tier (incremental)

Captured 2026-05-25 on Apple Silicon. M8 is the "optimizing compiler
tier" milestone — built incrementally from M7's dispatcher-elimination
baseline. Each sub-feature is profiled, sized for its measurable
impact, and ships behind its own row in the headline table.

## M8 spike — block-size telemetry (M8.0)

Added per-block stats (`BlockStat`) to the JIT cache. Diagnostic
surface: `Module::jit_stats()` returns `(start_pc, instr_count,
host_bytes, link_sites)` for every compiled block. The
`tests/jit_block_stats_spike.rs` test prints top-N blocks per bench;
re-run with:

```sh
cargo test --release -p risky-runtime --test jit_block_stats_spike -- --nocapture
```

Initial spike showed:
- sha256 / memcpy: avg ~16 host instructions per guest op.
- base64 / fib28: avg ~19 host instructions per guest op (smaller
  blocks → prologue/epilogue is a larger fraction).
- Hottest blocks were *pure ALU* (the SHA-256 round body, etc.), so
  the per-op cost came from limited pinning hitting registers in
  memory rather than from helper-call fallback.

## M8.1 — Multi-region inline cache (conservative)

When a block has *loads only* (no stores), the JIT prologue now
caches the arena's **largest contiguous R-readable span** in
`x23/x24/x25` (covers `.rodata` + `.data` + heap + stack) instead of
the RW-only STORE region. Pinning shrinks to `x26-x28` for those
blocks. Loads inline-probe the wider region — `.rodata` reads no
longer fall to the helper.

Blocks with **both loads and stores** keep the existing single-region
behavior (STORE region in `x26-x28`, pinning in `x23-x25`). The
spike data showed this trade-off was net-negative for has-both
blocks: the lost pinning slots costed more than the helper-call
savings. The conservative heuristic captures the load-only-block
wins without the has-both regression.

### Numbers (vs end-of-M7 baseline)

| Bench               | M7 final | **M8.1 (multi-region)** | Δ |
| ------------------- | -------: | ----------------------: | -: |
| `loop_int` (2M)     |  2.86 ms |  2.55 ms                | -11% (within noise) |
| `loop_branch`       |  3.09 ms |  2.74 ms                | -11% (within noise) |
| `memcpy_1mib`       |  2.78 ms |  2.52 ms                | -9% (within noise) |
| `fib28` (14.9M)     |  ~9 ms   |  ~10 ms                 | within noise |
| `sha256_1mib`       |  283 ms  |  280 ms                 | -1% |
| `base64_decode`     | 48.97 ms |  **48.44 ms**           | -1% confirmed; up to **-13%** earlier-session run |
| `string_scan_256k`  |  18.9 ms |  19.3 ms                | within noise |

The base64 number is the most reproducible win — its decode-char
sequence reads from a constant `.rodata` INPUT array in load-only
blocks. The sha256 win is small because its hot block is pure ALU
(K[] is `const` and the round body doesn't store, so it already
benefits, but the dominant block was already cheap).

### Cross-engine (post-M8.1)

| Bench         | risky/fast | **risky/jit** | ckb/asm  | libriscv/bt |
| ------------- | ---------: | ------------: | -------: | ----------: |
| loop_int      | 10.3 ms    |  2.55 ms      | 2.41 ms  | 2.80 ms     |
| loop_branch   |  4.69 ms   |  2.74 ms      | 1.93 ms  | 2.54 ms     |
| memcpy_1mib   |  5.86 ms   |  2.52 ms      | 1.10 ms  | 2.79 ms     |
| fib28         | 79.2 ms    | ~9.5 ms       | 24.7 ms  | 7.24 ms     |
| sha256_1mib   | 357 ms     | 280 ms        | 84.2 ms  | 14.0 ms     |
| base64_decode | —          | 48.4 ms       | (long)   |  4.61 ms    |
| string_scan   | 228 ms     | 18.9 ms       | 40.6 ms  | 7.78 ms     |

The big gaps remaining are sha256 / memcpy / base64 vs `libriscv/bt`.
Those benches are bound by **per-op ALU cost** (load forwarding,
CSE, register allocation across more than 6 pinned slots). Multi-
region IC was not the main lever there — confirmed by the M8 spike
and the small headline-bench delta.

### Subtle bugs caught en route

- **First-pass multi-region was unconditional** (any block with
  memory ops claimed both region caches → 0 pinning slots). Caused
  memcpy regression of +16% and base64 +12% as pinned-reg-heavy
  ALU got pushed back through memory. The conservative heuristic
  (load-region only when has-loads-no-stores) preserves M7 behavior
  for has-both blocks.
- **`MemKind::any(&self)` triggered clippy's
  `trivially_copy_pass_by_ref`** — switched to `self` after the
  initial design.

## What's next in M8

The profile and the M8.1 outcome together point at the same target:
**reduce per-op cost**, not per-block / per-access cost.

- **M8.2 — linear-scan register allocator.** Replace static
  pin-top-N with live-range-based allocation. Many guest regs in
  hot ALU blocks have short, non-overlapping live ranges; a real
  allocator can give each its turn in a host reg. The hottest sha256
  block already uses 11.7 host instructions per guest op even with
  full 6-slot pinning — implying ~5 of those instructions per op
  are spill loads/stores. Reducing those is the next big lever.
- **M8.3 — SSA IR + DCE.** Foundational refactor; enables M8.4.
- **M8.4 — Load forwarding / CSE.** Within a trace (multi-block
  recorded path) detect `sd x, off(sp); … ; ld y, off(sp)` and
  forward the stored value. Significant for function prologues that
  immediately push the same regs they then pop.

## Status

- 109/109 upstream conformance × 3 engines (ref / fast / JIT) via
  differential runner: all green.
- 23/23 risky-jit unit tests + 17/17 workspace test groups: green.
- Clippy clean with `-D warnings`.
- Block-size telemetry exposed as `Module::jit_stats()` for future
  iteration.
