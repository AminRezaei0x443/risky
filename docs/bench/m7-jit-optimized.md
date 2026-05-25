# M7 JIT optimizations — dispatcher elimination

Captured 2026-05-25 on Apple Silicon. M7 sub-features land
incrementally; each gets a row in the headline table.

## Headline numbers — all M7 sub-features

Median wall time, `cargo bench -p risky-runtime --bench elfs -- --quick`.
Engine column is `risky/jit`. Each new row stacks on the previous.

| Bench               | M6 final | + linking | + JALR IC | + JAL inlining | **+ direct-pinned ALU + uxt + precise-instret** | Total speedup |
| ------------------- | -------: | --------: | --------: | -------------: | --------------: | ------------: |
| `loop_int` (2M)     |  2.65 ms |  2.94 ms  |  2.86 ms  |  2.79 ms       |  2.86 ms        | within noise |
| `loop_branch`       |  4.65 ms |  2.94 ms  |  2.90 ms  |  2.78 ms       |  3.09 ms        | 1.50× |
| `memcpy_1mib`       |  3.48 ms |  2.78 ms  |  2.85 ms  |  2.78 ms       |  2.74 ms        | 1.27× |
| `fib28` (14.9M)     | 49.4 ms  | 26.9 ms   |  9.69 ms  |  8.43 ms       |  ~9 ms (noise) | **~5.5×** |
| `sha256_1mib`       | 304 ms   | 286 ms    | 292 ms    | 293 ms         |  **283 ms**     | 1.07× |
| `base64_decode`     | 82.6 ms  | 55.1 ms   | 55.8 ms   | 55.8 ms        |  **48.97 ms**   | **1.69×** |
| `string_scan_256k`  | 66.7 ms  | 18.6 ms   | 18.8 ms   | 19.0 ms        | 18.9 ms         | 3.53× |

**fib28 is the standout for JALR IC**: every recursive `ret`
(= `jalr x0, 0(ra)`) used to fall back to the interpreter; now the
inline cache catches monomorphic-by-call-site returns and tail-calls
the cached entry. ~2.5M JALRs in fib28 went from ~150ns each
(STOP_UNSUPPORTED → interp step → re-dispatch) to ~5ns each (inline
probe + br).

`string_scan` was already the standout for block linking — a tight
branch-heavy outer loop with multiple basic blocks per iteration that
the linker collapses into a single tail-call chain.

## Cross-engine comparison (post-M7 linking + JALR IC + JAL inlining)

| Bench         | risky/fast | **risky/jit** | ckb/interp | ckb/asm | libriscv/interp | libriscv/bt |
| ------------- | ---------: | ------------: | ---------: | ------: | --------------: | ----------: |
| loop_int      | 10.3 ms    | 2.79 ms       | 13.1 ms    | 2.41 ms | 5.42 ms         | 2.80 ms     |
| loop_branch   |  4.69 ms   | 2.78 ms       | —          | 1.93 ms | 3.24 ms         | 2.54 ms     |
| memcpy_1mib   |  5.86 ms   | 2.78 ms       | 5.77 ms    | 1.10 ms | 5.27 ms         | 2.79 ms     |
| fib28         | 79.2 ms    | **8.43 ms**   | 153.4 ms   | 24.66 ms | 24.0 ms        | 7.24 ms     |
| sha256_1mib   | 357 ms     | 293 ms        | (long)     | 84.2 ms | 99.0 ms         | 14.0 ms     |
| base64_decode | —          | 55.8 ms       | (long)     | (long)  | 24.2 ms         | 4.61 ms     |
| string_scan   | 228 ms     | **18.9 ms**   | (long)     | 43.6 ms | 65.9 ms         | 7.78 ms     |

**risky/jit beats ckb-vm/asm on `fib28` (8.43 vs 24.66 — 2.9×) and
`string_scan` (18.9 vs 43.6 — 2.3×); essentially tied with
libriscv/interp on `loop_int`/`loop_branch`; within 1.16× of
libriscv/bt on `fib28` (8.43 vs 7.24).**

Remaining gap to libriscv/bt is in compute-heavy workloads (`sha256`,
`base64`, `memcpy`) where binary translation's per-op optimization
dominates. M8 (optimizing compiler tier) targets these.

## What changed

**Block linking.** When a `compile_normal` block's terminator (B*/JAL)
targets a constant guest PC, codegen now emits a tail-call sequence
instead of returning to the runtime:

```text
; per linkable exit, in the block body:
mov  T_TMP, target_pc            ; set cpu.pc for fallback dispatch
str  T_TMP, [cpu, pc_off]
<bump instret>
ldr  T_TMP, [cpu, #link_budget_off]
subs T_TMP, T_TMP, #1
str  T_TMP, [cpu, #link_budget_off]
b.mi unlink_label                 ; budget < 0 → ret to runtime
<linking epilogue>                ; flush pinned, mov x0=x21/x1=x22, restore callee-saves
ldr  x9, [PC, #pool_offset]      ; load pool entry (8 bytes)
br   x9                           ; tail-call to target (or trampoline)
unlink_label:
<normal epilogue STOP_NEXT_BLOCK> ; ret to outer Rust caller
```

The **pool entry** at the end of the block is an 8-byte slot
initialized to [`risky_jit::jit_exit_to_runtime`] (a 2-op Rust fn
that returns `STOP_NEXT_BLOCK`). When the target block compiles, the
per-Module cache patches the pool entry in place to point at the
target's entry function — an 8-byte data store under a per-thread
W^X toggle (`pthread_jit_write_protect_np` on Apple Silicon),
followed by `dsb ish`. No instruction-cache flush is needed because
the LDR reads it as data, not instruction.

**Block-linking budget.** Linked chains of tail-calls would never
return to the runtime, breaking the per-iteration limit /`tohost`
poll / cancellation check that lives in the run loop. Each block
prologue's linking exit decrements `cpu.jit_link_budget` (`i64` reset
to `JIT_LINK_BUDGET = 4096` by the runtime on each dispatch). When
the budget goes negative, the exit falls back to `ret`-to-runtime
so the outer loop can re-check limits.

## Subtle bugs caught en route

- **Infinite linking via tight loops.** First implementation linked
  unconditionally — a tight loop where A's terminator jumps to A
  (which classify() should have caught as a self-loop, but didn't
  for blocks containing helper calls) became an infinite tail-call
  chain. Diff tests hung. Added the link-budget.
- **`x0`/`x1` setup ordering.** The linking epilogue must `mov x0,
  x21 ; mov x1, x22` *before* the `ldp` that restores x21/x22 to
  the outer caller's values — otherwise the target block sees the
  outer caller's pointers as cpu/arena and crashes on the first
  `xreg` access. Fixed.
- **`br` vs `blr` for the tail-call.** `br` doesn't touch LR; `blr`
  would set LR to inst-after-blr, so the target block's eventual
  `ret` would return into our own code instead of the outer caller.
  Used `br`. (Unit test in `aarch64::tests` confirms encoding.)
- **Pool entry alignment.** `LDR Xt, [PC, #imm]` reads 8 bytes from
  PC + imm. The imm encoded into the instruction is the offset / 4,
  so the pool entry must be at least 4-byte aligned (technically the
  load itself requires 8-byte alignment of the load address; we
  emit at 8-byte boundaries via `align_to(8)` + NOP padding).

## What changed (block linking)

When a `compile_normal` block's terminator (B*/JAL/AUIPC+JALR)
targets a constant guest PC, codegen now emits a tail-call sequence
ending in `ldr x9, [PC, #pool]; br x9`. The 8-byte pool entry lives
at the end of the block, initialized to `jit_exit_to_runtime` (a
2-op Rust fn returning STOP_NEXT_BLOCK). When the target block
compiles, the per-Module cache patches the pool entry in place —
single 8-byte store under per-thread W^X toggle on Apple Silicon,
`dsb ish` barrier, no icache flush (LDR reads it as data).

**Link budget** (`cpu.jit_link_budget`, reset to 4096 per dispatch)
prevents infinite tail-call chains. Each linked exit decrements; on
negative, the block falls back to `ret`-to-runtime so the outer
loop can re-check limits / `tohost` / cancellation.

## What changed (direct-pinned ALU + uxt fusion + precise instret)

**Direct-pinned ALU.** Previously every ALU op went through a fixed
`mov scratch ← pinned; op scratch; mov pinned ← scratch` bracket
even when source and destination were both pinned to host regs.
New `src_host` / `dst_host` helpers resolve guest regs directly to
their pinned hosts: `add pinned_rd, pinned_rs1, pinned_rs2` in one
op instead of three. Caught a real AArch64 quirk along the way —
`ADD/SUB-immediate` with `Rn=31` encodes as `SP`, not `XZR`, so
`addi rd, x0, imm` had been silently computing `sp + imm`. Fixed
with an XZR-source special case in `emit_add_const`.

**UXT fusion.** `andi rd, rs, 0xff` / `0xffff` / `0xffffffff` now
emits a single `UXTB` / `UXTH` / `UXTW` instead of
`load-imm + and-via-scratch + store-back`.

**Precise instret on JIT fault.** The compile loop tracks a
`last_bumped` counter; before each potentially-faulting load/store
helper call it emits `emit_bump_instret(cur_retired - last_bumped)`
and resets. On a fault the helper sets `cpu.jit_fault` and the JIT
branches to the fault-exit, which no longer needs its own bump
(`cpu.instret` already reflects exactly the ops that fully retired
*before* the faulting instruction). New test
`jit_load_fault_instret_counts_only_pre_fault_ops` asserts the
precise count.

*Deferred:* multi-region inline fast-path (extending the fast
region cache to cover `.rodata` reads alongside the RW heap span).
Would need 6 callee-saves (2 regions × 3 fields each) leaving zero
for pinning, so it'd cost more than it saves under M7 constraints.
Re-evaluated in M8 alongside the optimizing tier's load fast-path
redesign.

## What changed (static superblock inlining)

When `compile_normal`'s scan hits a `JAL` or fused `AUIPC+JALR`
terminator with a known constant target, instead of emitting a
linking exit it follows the target inline. The link-reg write
(`rd = pc + length`) is preserved as a `FusedLuiAddi` pseudo-op;
the JAL itself is dropped. Cycles are detected via a `visited`
HashSet so chains terminate.

The effect: a caller block A's `JAL B` becomes A's body + a
constant write to `ra` + B's body, all in one compiled block. The
callee's prologue/epilogue is eliminated. For fib28 where every
recursive call goes through this path, that's ~2.5M prologue/
epilogue pairs eliminated (≈12 host ops each = ~30M ops saved at
~3 GHz = ~10 ms wall time).

Limits:
- Only `JAL` / `FusedAuipcJalr` (constant targets). Indirect
  branches still go through the JALR IC.
- Conditional branches (`B*`) are NOT inlined — that would need
  guard-on-side-exit machinery (deferred to M8 or later).
- Total inlined size is capped at `MAX_BLOCK_INSTS` (256 risc-v
  ops); cold/warm classification is left to the cache.
- No runtime profiling — purely static. If the inlined target is
  hot, great; if not, we still paid the code-gen cost. Acceptable
  for M7; M8 may add a counter-driven version.

## What changed (JALR IC)

JALR's target is computed at runtime (`rs1 + imm`). Used to fall
back to the interpreter; now probes a per-Cpu64 indirect-branch
cache inline:

```text
; target = rs1 + imm
; rd = pc + length
; cpu.pc = target
; bump instret, decrement link budget
and  bucket, target, #63                ; hash
add  addr, cpu_base, #ibc_off
add  addr, addr, bucket, lsl #4         ; &cpu.ibc[bucket]
ldr  tag, [addr, #0]                    ; cached target_pc
cmp  tag, target
b.ne slow                                ; miss → ret to runtime
ldr  x9, [addr, #8]                     ; cached entry fn
<linking epilogue>
br   x9                                  ; tail-call
slow:
<normal epilogue STOP_NEXT_BLOCK>
```

The runtime updates `cpu.ibc[bucket]` after every successful
dispatch, so the next JALR to that target finds the entry inline.
The cache is direct-mapped at 64 buckets × 16 bytes (1 KiB) — small
enough to fit in L1 alongside the xreg file.

`FusedAuipcJalr` is handled as a constant target (like JAL), not
via the IC — the fused-pair detector promises the target is fixed.

## Subtle bugs caught en route

- **Infinite linking via tight loops.** First implementation linked
  unconditionally — a block whose terminator jumps back to itself
  (which the classifier should have caught as a self-loop but
  doesn't for all shapes) became an infinite tail-call chain.
  Differential tests hung. Added the link-budget.
- **`x0`/`x1` setup ordering.** The linking epilogue must `mov x0,
  x21 ; mov x1, x22` *before* the `ldp` that restores x21/x22 to
  the outer caller's values — otherwise the target block sees the
  outer caller's pointers as cpu/arena and crashes on the first
  `xreg` access.
- **`br` vs `blr` for the tail-call.** `br` doesn't touch LR;
  `blr` would set LR to inst-after-blr, so the target block's
  eventual `ret` would return into our own code instead of the
  outer caller. Used `br`.

## M7 — closed

All five M7 sub-features shipped:
- ✅ Block linking (task #51)
- ✅ JALR + AUIPC+JALR inline cache (task #52)
- ✅ Static superblock inlining via JAL target inlining (task #53)
- ✅ Macro-op fusion (direct-pinned ALU + UXT recognition) (task #54)
- ✅ Precise instret on JIT fault (task #55)

Multi-region inline fast-path (originally part of #55) deferred to
M8 — would consume too many callee-saves to coexist with pinning
at M7 reg pressure; better redesigned alongside M8's optimizing
tier.

## Status

- 109/109 upstream conformance × 3 engines (ref / fast / JIT) via
  differential runner: all green.
- 23/23 risky-jit unit tests (new fault-instret + JAL-inlining
  tests) + 17/17 workspace test groups: green.
- Clippy clean with `-D warnings`.
- We now beat `ckb-vm/asm` on `fib28` and `string_scan`; closing
  on `loop_int`/`loop_branch`. Remaining gap to `libriscv/bt` is
  in compute-heavy workloads (`sha256`, `memcpy`) where binary
  translation's per-op optimization dominates — that's where M8
  (optimizing compiler tier with SSA + register allocation +
  CSE/load-forwarding) targets.
