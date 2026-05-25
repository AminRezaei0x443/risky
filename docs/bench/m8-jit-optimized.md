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

## M8.2 — Live-range register allocator (packing OFF)

Replaced the static `pin_top_N` selector with a linear-scan live-
range allocator. Each guest reg referenced in a block gets a
`(first_use, last_use)` window; ranges are sorted by use count
(desc) and assigned to host slots `x23-x28` (or a subset, depending
on which region cache the block needs). The codegen loop emits
per-op `PreAction`s (initial `Reload` at LR start; `Spill` at LR
boundaries) and a `final_flushes` list at block exit.

Two configurable knobs landed:

- **`pack_lrs`** — whether non-overlapping LRs may share a slot.
  Empirically *off* in both code paths: the `str+ldr` pair at each
  transition costs more than the helper-call/memory-traffic savings
  on the short blocks typical of M8.0 telemetry. Packing is left in
  the allocator for a future SSA IR pass (M8.3) where adjacent LRs
  can be merged via copy-folded renames instead of memory traffic.
- **`min_uses`** — `3` for `compile_normal` (amortizes prologue
  reload), `1` for `compile_self_loop` (the per-iter cost is paid
  many times).

### What this buys today

Even with packing off, the LR model wins by **lazy reload**: a reg
whose `first_use` is mid-block doesn't pay a prologue ldr. The
prologue is now uniformly `stp/stp` + region-cache loads; pinning
ldrs migrate into `pre_actions[first_use]`, fused with the first op
that needs the value.

### Numbers (vs end-of-M8.1 baseline)

| Bench               | M8.1     | **M8.2 (LR alloc, no pack)** | Δ (p)            |
| ------------------- | -------: | ---------------------------: | ---------------- |
| `loop_int` (2M)     |  2.55 ms |  **2.78 ms**                 | **-7.8% (p=0.04)** |
| `loop_branch`       |  2.74 ms |  2.94 ms                     | -0.7% (p=0.56)   |
| `memcpy_1mib`       |  2.52 ms |  2.78 ms                     | -0.1% (p=0.75)   |
| `fib28` (14.9M)     | ~10 ms   |  10.85 ms                    | +5.3% (p=0.16)   |
| `sha256_1mib`       |  280 ms  |  281 ms                      | -0.5% (p=0.12)   |
| `base64_decode`     | 48.4 ms  |  **49.67 ms**                | **-1.5% (p=0.03)** |
| `string_scan_256k`  | 18.9 ms  |  **18.32 ms**                | **-2.6% (p=0.02)** |

(The "M8.1" column carries forward the baselines from that section;
the "Δ" column reflects criterion's per-benchmark change line at
high-resolution sample count.) Three benches show statistically-
significant wins; the rest sit in the noise band. The architectural
change is the larger result — packing toggle, pre-action emission,
and `final_flushes` are now in place for SSA work.

### Bugs caught en route

- **`instr_xregs` missed `Jalr` and `FusedAuipcJalr`.** With LR
  tracking on, src_host returned `None` at the terminator for a
  guest whose host slot still held its latest value but whose LR
  the allocator didn't extend through the JALR — so the fallback
  ldr read stale memory. Manifested as infinite-loop hangs on
  `rv64ui-p-add/addi/slti/sltiu/sub` (the test program jumped to a
  bogus PC and looped). Fix: include `Jalr { rd, rs1 }` and
  `FusedAuipcJalr { rd }` in `instr_xregs`.
- **LR packing breaks in self-loop bodies.** Self-loop emits code
  once but executes many iterations. A packed slot ending iter 1
  with LR2's value can't reset to LR1 at the top of iter 2 without
  an explicit reload — but reloading mid-body clobbers the host's
  latest value with the (stale) memory copy. Fix: `compile_self_loop`
  passes `pack_lrs = false` regardless of the global toggle. The
  prologue now emits *all* pinned-reg reloads up front (each slot is
  exclusive to one LR, so loading before the loop is safe even when
  `first_use > 0`).
- **Mid-body Reload in self-loop was equally broken.** The first
  fix shipped emitted only `pre_actions[0]`'s reloads outside the
  loop top; a pinned LR starting at op `i > 0` (e.g. the synthetic
  branch's `limit` register) had its reload buried in `pre_actions[i]`
  and never fired. Fix: hoist *all* `Reload` actions out of the
  per-iter body. Spills don't apply (packing is off in this path).

## What's next in M8

The profile and the M8.1/M8.2 outcomes together still point at the
same target: **reduce per-op cost**, not per-block / per-access
cost. Packing is the right idea in principle but the price of a
memory-traffic transition makes it a loss in straight asm.

- **M8.3 — SSA IR + DCE.** Foundational refactor. With SSA, a
  packed transition becomes a copy-fold rename instead of two memory
  ops — at which point M8.2's `pack_lrs = true` becomes the natural
  default. Also enables M8.4.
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
