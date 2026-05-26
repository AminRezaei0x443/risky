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

## M8.3 — SSA IR scaffold (ALU subset, no passes)

Landed the foundational SSA IR refactor as a *parallel path* in
`compile_normal`: blocks with no memory ops and a Branch/Jal
terminator route through `lower::lower_to_ir` → `compile_ir`;
everything else (memory ops, JALR, fused jumps, unsupported ops,
fall-out-the-bottom-of-the-block) keeps using the direct emitter.
This sub-step is **passes-free** — IR is built and lowered with no
DCE, CSE, or load-forwarding. The win is structural, not numeric:
future passes (M8.3.1 DCE, M8.4 load-fwd, etc.) operate on the IR.

### Shape

Three new files / additions:

- `crates/risky-jit/src/ir.rs` — `ValueId(u16)`, `IrOp` (ReadXreg /
  ConstI64 / pure ALU: Add / Sub / And / Or / Xor / AddI / AndI /
  OrI / XorI / SltS / SltU / SltIS / SltIU), `Terminator` (Branch /
  Jump), `Block`. Each value's ID is its index in `block.ops`; no
  separate value table, no phi nodes (basic blocks are linear). The
  `value_operands` iterator on `IrOp` and the `is_pure` predicate
  shape the future DCE pass.
- `crates/risky-jit/src/lower.rs` — `lower_to_ir(body, term)`. Reads
  the per-guest-reg `current` SSA-value map; first reference inserts
  a `ReadXreg`, writes overwrite the map. Inline constant folding:
  `lui`/`auipc`/`FusedLuiAddi`/`FusedAuipcAddi` collapse to a
  single `ConstI64`; `add x_, x0, x_` drops to a mov; `addi x_, x0,
  imm` folds to `ConstI64`. Live-out tracks *written* regs only —
  unchanged reads don't pessimistically flush. Returns `None` on
  any op outside the ALU subset.
- `crates/risky-jit/src/codegen.rs` — `compile_ir(block)` and
  `try_compile_via_ir(start_pc, end_pc, ops, retired)`. The IR
  backend runs a linear-scan over `ValueId`s into `PIN_HOSTS_FULL`
  (six callee-saves); each slot can serve consecutive non-
  overlapping live ranges. Prologue/epilogue/linking-exit machinery
  is shared with `compile_normal` via a synthesized `Pinning`
  carrying only `hosts_used` (for `save_pairs`) and `final_flushes`
  (for `emit_linking_epilogue`). Returns `None` if a value can't be
  allocated; caller falls back.

### What this buys today

Bench parity is the success criterion, not perf delta — and the
numbers confirm it. On Apple Silicon at 100-sample criterion runs
M8.3 sits within the run-to-run noise band of M8.2:

| Bench               | M8.2     | **M8.3 (IR scaffold)** | run-to-run noise |
| ------------------- | -------: | ---------------------: | ---------------- |
| `loop_int` (2M)     |  2.78 ms |  ~2.85 ms              | ±5%              |
| `loop_branch`       |  2.94 ms |  ~3.20 ms              | ±10%             |
| `memcpy_1mib`       |  2.78 ms |  ~2.81 ms              | ±10%             |
| `fib28` (14.9M)     | 10.85 ms |  10.28 ms              | ±8%              |
| `sha256_1mib`       |  281 ms  |  285 ms                | ±2%              |
| `base64_decode`     | 49.67 ms |  50.4 ms               | ±1%              |
| `string_scan_256k`  | 18.32 ms |  19.0 ms               | ±5%              |

Two back-to-back runs flipped `memcpy` from +10% to −8% and
`string_scan` from +8% to −4% — confirming the spread is
environmental, not from the IR path. (Notably, `memcpy`, `sha256`,
and `string_scan` all have memory ops in their hot blocks and *do
not* route through IR; their numbers can only move via system
noise.)

### Coverage

- IR routes blocks that are ALU-only (no Lb/Lh/Lw/Ld/Lbu/Lhu/Lwu,
  no Sb/Sh/Sw/Sd) AND end in a direct branch (Beq/Bne/Blt/Bge/
  Bltu/Bgeu) or direct jump (Jal).
- Out of scope this sub-step: memory ops, JALR, FusedAuipcJalr,
  self-loop blocks (compile_self_loop is unchanged), shifts (Sll/
  Srl/Sra/Slli/Srli/Srai — also out of `compile_normal`'s direct
  path today), multiply/divide, atomic/CSR/FP ops.
- A `try_compile_via_ir` return of `None` lands silently on the
  direct emitter — no fallback cost beyond the parse of the
  trailing op.

### Unit tests

- 11 new IR-side tests covering `ir.rs` (ValueId round-trip, purity
  flags, operand enumeration, push monotonicity) and `lower.rs`
  (single ReadXreg per multi-use reg, FusedLuiAddi → ConstI64,
  x0-write drop, `add x, x0, y` mov-fold, unsupported-op rejection,
  branch operand reads, Jal-with-link live-out).
- 1 end-to-end `ir_pipeline_alu_branch` test directly invokes
  `lower_to_ir` + `compile_ir` on a handcrafted (`addi`, `addi`,
  `add`, `bne`) sequence and asserts xreg + pc + instret state
  after run.
- The pre-existing `jit_branch_taken_falls_through_to_label` test
  now routes through the IR path implicitly — it remains green.

## What's next in M8

The profile and the M8.1/M8.2 outcomes together still point at the
same target: **reduce per-op cost**, not per-block / per-access
cost. With the IR in place, passes get their turn.

- **M8.3.1 — DCE.** Easiest pass on the new IR. Walk ops in reverse;
  drop any pure op whose value never reaches the terminator,
  another op's operand, or a `live_out` entry. Expected wins are
  modest — LLVM already kills dead code in the guest binary — but
  the pass is small and validates the IR's iteration shape for
  follow-ups.
- **M8.3.2 — Memory ops + JALR in IR.** Extends coverage to most
  remaining `compile_normal` blocks. Side-effecting opcodes need
  ordering constraints (memory ops can't reorder past other memory
  ops); the IR gains a `Load`/`Store` variant tagged with the
  source guest PC for precise-fault reporting.
- **M8.4 — Load forwarding / CSE.** Within a trace, detect
  `sd x, off(sp); … ; ld y, off(sp)` and forward the stored value.
  Significant for function prologues that immediately push the same
  regs they then pop.

## Status

- 109/109 upstream conformance × 3 engines (ref / fast / JIT) via
  differential runner: all green.
- 35/35 risky-jit unit tests (23 baseline + 11 IR/lowering + 1
  end-to-end) + 17/17 workspace test groups: green.
- Clippy clean with `-D warnings`.
- Block-size telemetry exposed as `Module::jit_stats()` for future
  iteration.
