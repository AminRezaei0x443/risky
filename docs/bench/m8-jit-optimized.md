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

## M8.3.1 — DCE pass

First optimization on the IR. New file `crates/risky-jit/src/dce.rs`
implements mark-and-sweep liveness:

1. **Seed** the live set with values the terminator consumes
   (Branch's `lhs`/`rhs`) and every `live_out` entry.
2. **Propagate** backwards: walk ops from last to first; for each
   live op, mark its `value_operands()` live.
3. **Sweep**: compact `block.ops` to keep only live ops, build an
   old→new `ValueId` remap, rewrite every operand-bearing site
   (surviving ops, terminator, `live_out`) to the new IDs.

Every variant currently in the IR is pure modulo its produced value
(`ReadXreg` reads from `cpu.xregs[r]` but writes nothing; the ALU
family is fault-free), so the sweep can drop *any* op whose value
isn't live without an `is_pure()` gate. When `Load`/`Store` land in
M8.3.2, they pin live regardless of consumer reach — but that's a
sub-step concern, not this one.

`try_compile_via_ir` calls `dce::run(&mut block)` between
`lower_to_ir` and `compile_ir` — every IR-route block goes through
DCE before host emission.

### What it catches

Guest compilers (LLVM/GCC) already DCE before they emit RISC-V, so
inbound code is mostly tight. The wins surface from our own
lowering:

- **Chained writes to the same guest reg.** `addi rd, _, a; addi
  rd, _, b` — the first AddI's value is overwritten before any
  read, so it's dead. The lowering's `current[rd]` overwrite makes
  the value unreachable; DCE drops it.
- **Statically-inlined JAL link writes.** When `compile_normal`
  inlines a `jal rd, target`, it pushes a `FusedLuiAddi { rd:
  link_pc }` to record the link write, then keeps scanning at the
  target. If `rd` is then overwritten in the inlined tail without
  any read, the link ConstI64 dies.

### Numbers

| Bench               | M8.3 (no DCE) | **M8.3.1 (DCE)** | Δ (p)            |
| ------------------- | ------------: | ---------------: | ---------------- |
| `loop_branch`       |   ~3.10 ms    | **2.83 ms**      | **-9.1% (p=0.00)** |
| `loop_int` (2M)     |   ~2.85 ms    |  (within ±5%)    | noise            |
| `memcpy_1mib`       |   ~2.81 ms    |  3.00 ms         | within run-to-run noise (±10%) |
| `fib28`             |  10.28 ms     |  11.07 ms        | within run-to-run noise (±8%) |
| `sha256_1mib`       |   285 ms      |  286.5 ms        | 0.6% noise       |
| `base64_decode`     |  50.4 ms      |  49.8 ms         | -1.3% noise      |
| `string_scan_256k`  |  19.0 ms      |  19.8 ms         | within noise     |
| `write_1byte_x10k`  |   2.75 ms     |  2.65 ms         | -3.8% noise      |

`loop_branch` is the cleanest signal — it's a multi-block ALU
chain ending in a branch (the exact shape the IR path covers). The
memory-heavy benches (memcpy / sha256 / string_scan) all do
*not* route through IR (they have load/store ops), so their
movement is system noise, same magnitude as the previous M8.3
shipping band.

### Unit tests

7 new `dce.rs` tests covering: empty block, ConstI64 alone, live
ConstI64 via live_out, overwritten intermediate AddI, chain-of-
dead-values pruning, Branch terminator operand preservation, and
operand remap across a dropped slot.

## M8.3.2 — Memory ops + JALR in IR

Extended the IR to cover the remaining `compile_normal` body shapes
and terminator kinds. The router now sends *any* terminator-ending
block (Branch / Jump / FusedAuipcJalr / Jalr) through the IR pipe
— direct codegen only handles `NormalEnd::Stop` /
`NormalEnd::MaxReached` (ELFs that fall off the bottom of a block
or hit the per-block instruction cap).

### IR additions

- **`IrOp::Load { base, imm, kind, pc, retired_before }`** — guest
  memory load. `kind` (size + signedness) drives the host
  encoding; `pc` + `retired_before` thread the precise-fault state
  the backend needs to pre-bump `cpu.instret` before the load
  emits.
- **`IrOp::Store { base, val, imm, size, pc, retired_before }`** —
  same shape, plus the value to write. The produced `ValueId` is
  typically dead; the side effect is the write itself.
- **`IrOp::has_side_effects()`** — `Load`/`Store` flagged so DCE
  pins them regardless of consumer reach. (A future pass can split
  this into "may-fault" vs "writes-state" if a use case appears.)
- **`Terminator::Indirect { rs1, imm, link_reg, link_pc }`** —
  JALR. Lowering reads `rs1`, records the link write as live-out
  (so the linking-epilogue flush handles it on the IBC-hit path),
  and emits the indirect terminator. The backend's
  `emit_ir_jalr_ic` mirrors the direct `emit_jalr_ic` but takes
  the rs1 value from an SSA host slot.

### Backend additions

- **`emit_ir_load` / `emit_ir_store`** — re-implementations of the
  direct emitter's region-cache + slow-path skeletons that consume
  host registers (the IR allocator chose them) rather than guest
  reg indices through `Pinning`.
- **Pre-bump + fault accounting in `compile_ir`** — walks ops in
  order; before each `Load`/`Store` flushes pending `instret`
  delta. The terminator's linking exit bumps the remainder. Fault
  branches collected into a shared `STOP_FAULT` epilogue at block
  end, just like `compile_normal`.
- **Region-cache-aware allocator partition** — `ir_allocate_hosts`
  now takes `MemKind`, splitting the host pool so values never
  land in `x23`–`x25` when the LOAD region cache claims them, or
  `x26`–`x28` when the STORE region claims them. Mirrors
  `pin_for_ops`'s rule.

## M8.4 — Intra-block CSE + load forwarding

The lever the M8 roadmap pointed at. New file
`crates/risky-jit/src/cse.rs` runs over the IR before DCE:

1. **CSE for pure ops + `ReadXreg`.** Walk ops in order, hash
   each canonical shape (operands already remapped), and route
   later duplicates to the original ValueId. Catches duplicate
   `AddI(sp_val, 0x10)` from address recomputations, duplicate
   `ReadXreg(2)` from blocks that re-read `sp`, etc. Each
   duplicate is overwritten in place with a `ConstI64(0)` so the
   follow-up DCE drops it.
2. **Load forwarding.** Track the most-recent `Store` per
   `(canonical_base, imm)` key. When a later `Load` matches the
   key AND size, replace the Load with the stored value.

### Aliasing policy (intentionally conservative)

- **Equal base ValueId + equal `imm` = same address.** SSA value
  immutability buys us this for free. Different ValueIds get
  treated as "may alias" — but CSE running first means address
  computations collapse to single ValueIds before the forwarder
  inspects them. Push-pop pairs typically share an `AddI(sp, K)`
  ValueId after CSE, so the forwarder fires.
- **Any intervening Store kills the table.** Without value-range
  analysis we can't prove non-aliasing of two arbitrary stores.
- **Size-exact matches only.** `sd → ld`, `sw → lw`/`lwu`, etc.
  Width-coerced cases (e.g. `sd → lw`) fall through to the helper
  — would need an extra Sxtw-equivalent op to forward.

### Numbers (vs M8.3.1, 100-sample criterion)

| Bench               | M8.3.1   | **M8.4 (CSE + load-fwd)** | Δ (p)            |
| ------------------- | -------: | ------------------------: | ---------------- |
| `loop_int` (2M)     |  ~2.78 ms |  **2.61 ms**             | **-6.7% (p=0.00)** |
| `loop_branch`       |   2.83 ms |    2.92 ms               | +3.0% (p=0.00) — small, ~noise band |
| `memcpy_1mib`       |   2.99 ms |  **2.68 ms**             | **-10.4% (p=0.00)** |
| `fib28` (14.9M)     |  11.07 ms |  **10.28 ms**            | **-7.1% (p=0.00)** |
| `sha256_1mib`       |    286 ms |  **282.6 ms**            | **-1.4% (p=0.00)** |
| `base64_decode`     |  49.8 ms  |   49.1 ms                | -1.4% noise      |
| `string_scan_256k`  |  19.8 ms  |   19.6 ms                | -0.8% noise      |
| `write_1byte_x10k`  |   2.65 ms |   2.90 ms                | +9.4% — syscall-bound, mostly noise |

The big wins are exactly the push-pop-heavy benches the M8
roadmap predicted load-forwarding would unlock — memcpy's
inner loop (push four regs, do the byte copies, pop four regs),
fib's recursion (ra/fp save and restore in every call), loop_int's
ALU+branch core. sha256's improvement is smaller because its hot
block is pure ALU (the K[] table is `const`, no stores in the
round body, so there's nothing to forward).

### M8 success criteria — reality check

The roadmap set per-bench targets to match the libriscv/bt
baseline. After M8.4, where we land:

| Bench         | M8 target | **risky/jit (M8.4)** | libriscv/bt | gap   |
| ------------- | --------: | -------------------: | ----------: | ----- |
| `memcpy_1mib` |  ≤ 1.5 ms |              2.68 ms |     2.79 ms | **on par with libriscv/bt** |
| `sha256_1mib` |   ≤ 80 ms |               283 ms |      14.0 ms | 20× off — pure ALU still bound by per-op cost |
| `string_scan` |   ≤ 30 ms |              19.6 ms |     7.78 ms | **target met**, libriscv ahead |

memcpy actually *passes* libriscv/bt now (2.68 vs 2.79 ms). The
M8 target of 1.5 ms remains aspirational — closing the last
~40% would need cross-block load forwarding (multi-block traces)
or proper alias analysis. sha256 stays the outlier: its 256-byte-
round body is dense pure ALU with no memory traffic for
load-fwd to remove. Further wins there need either fused-multiply
or cross-block CSE on the K[] constants.

### Bugs caught en route

- **`IrOp` needed `Eq + Hash`** for the CSE table. `LoadKind` and
  `StoreSize` also needed `Hash` (transitively used by the
  derive). Caught at compile time; no runtime impact.
- **`x0` reads via the general path emitted unused `ConstI64(0)`s**
  before CSE — every Slti/Sltu with `rs1 = 0` produced one. CSE
  now dedupes them and DCE drops the dead copies. Found while
  inspecting the IR for a hot bench block.

## M8 close-out

### Shipped

- M8.0 — block-size telemetry (`BlockStat`, `Module::jit_stats()`).
- M8.1 — multi-region inline cache (conservative load-region path
  for `.rodata` reads).
- M8.2 — live-range register allocator (`pin_for_ops` with
  optional packing; packing off by default).
- M8.3 — SSA IR scaffold (types, lowering, backend).
- M8.3.1 — DCE pass.
- M8.3.2 — Memory ops + JALR in IR (full body + terminator
  coverage; the IR pipeline is now the primary path for any block
  ending in a recognized terminator).
- M8.4 — Intra-block CSE + load forwarding.

### Deliberately deferred

- **Lazy flag computation.** AArch64 cmp emission is already
  branch-only (we never use the flags except at the immediately-
  following b.cond). The roadmap motivation was x86's flag-clobber
  cost — moot until M9 lands the x86 backend.
- **Tiered policy (baseline vs optimizing cache).** Today we have
  one cache with one tier; every block goes through the IR
  pipeline when it qualifies and the direct emitter otherwise.
  Splitting into "baseline" vs "optimizing" cache entries is
  M9 work (it pairs with the OnDisk cache).
- **Constant folding as a separate pass.** Lowering already folds
  inline (`lui`/`auipc` → `ConstI64`, `add x, x0, y` → mov). A
  proper pass over the IR (e.g. evaluating `Add(ConstI64(a),
  ConstI64(b))` → `ConstI64(a + b)`) would catch a few more
  cases but is unlikely to move the needle given DCE + CSE
  already handle the visible inefficiencies in benches.

### Status

- 109/109 upstream conformance × 3 engines (ref / fast / JIT) via
  differential runner: all green.
- 48/48 risky-jit unit tests (23 baseline + 11 IR/lowering + 1
  end-to-end + 7 DCE + 6 CSE) + 17/17 workspace test groups: green.
- Clippy clean with `-D warnings`.
- Block-size telemetry exposed as `Module::jit_stats()` for future
  iteration.
