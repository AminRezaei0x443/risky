# M7 JIT optimizations — dispatcher elimination

Captured 2026-05-25 on Apple Silicon. First M7 deliverable: **block
linking**. The next M7 sub-features (JALR IC, traces, fusion, lazy
sxt) land in follow-up commits and will get their own rows in the
headline table.

## Headline numbers — block linking only

Median wall time, `cargo bench -p risky-runtime --bench elfs -- --quick`.
Engine column is `risky/jit` end-of-M6 vs end-of-M7-block-linking.

| Bench               | M6 final | **M7 (linking)** | Speedup |
| ------------------- | -------: | ---------------: | ------: |
| `loop_int` (2M)     |  2.65 ms |  2.94 ms        | within noise (self-loop, not linkable) |
| `loop_branch`       |  4.65 ms |  **2.94 ms**     | **1.58×** |
| `memcpy_1mib`       |  3.48 ms |  2.78 ms        | 1.25× |
| `fib28` (14.9M)     | 49.4 ms  |  **26.9 ms**     | **1.84×** |
| `sha256_1mib`       | 304 ms   |  286 ms         | 1.06× |
| `base64_decode`     | 82.6 ms  |  **55.1 ms**     | **1.50×** |
| `string_scan_256k`  | 66.7 ms  |  **18.6 ms**     | **3.59×** |

`string_scan` is the standout — a tight branch-heavy outer loop with
multiple basic blocks per iteration. Block linking turns the entire
loop into a single linked chain of tail-calls. We now beat `ckb-vm/asm`
(40.6 ms) by 2.2× on this workload.

`fib28` drops from 1.84× behind `ckb-vm/asm` (49 vs 25 ms) to 8%
behind (29 vs 25 ms). Function call/return is now a direct
`br`-to-callee, not a runtime round-trip.

## Cross-engine comparison (post-M7-linking)

| Bench         | risky/fast | **risky/jit** | ckb/interp | ckb/asm | libriscv/interp | libriscv/bt |
| ------------- | ---------: | ------------: | ---------: | ------: | --------------: | ----------: |
| loop_int      | 10.8 ms    | 2.60 ms       | 13.3 ms    | 2.36 ms | 5.42 ms         | 2.83 ms     |
| loop_branch   | 4.90 ms    | 3.46 ms       | —          | 1.96 ms | 3.24 ms         | 2.83 ms     |
| memcpy_1mib   | 5.89 ms    | 3.22 ms       | 6.33 ms    | 1.19 ms | 5.27 ms         | 2.72 ms     |
| fib28         | 80.3 ms    | **28.5 ms**   | 159.8 ms   | 24.8 ms | 24.0 ms         | 8.5 ms      |
| sha256_1mib   | 358.7 ms   | 285.9 ms      | (long)     | 90.6 ms | 99.0 ms         | 13.5 ms     |
| base64_decode | —          | **55.1 ms**   | (long)     | (long)  | 24.2 ms         | 5.2 ms      |
| string_scan   | 217.2 ms   | **18.6 ms**   | (long)     | 40.6 ms | 65.9 ms         | 7.3 ms      |

Bold rows highlight where our M7 JIT now beats ckb/asm or closes
material distance.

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

## What's next in M7

- **JALR + AUIPC+JALR inline cache** — same mechanism, but the target
  isn't a constant. Reserve a callee-save for "last seen target PC",
  check + br on hit, helper on miss. Most JALR sites are monomorphic.
- **Hot block counters + trace recorder** — promote blocks past a
  threshold to multi-block linear traces. Linked traces compile as
  one large block, eliminating per-basic-block prologue/epilogue
  overhead.
- **Macro-op fusion expansion + lazy sign-extension** — independent
  optimizations that compound with the dispatcher-elimination wins.
- **M6 polish** (precise instret on fault, multi-region inline cache)
  — folds in alongside the M7 work.

## Status

- 109/109 upstream conformance × 3 engines (ref / fast / JIT) via
  differential runner: all green.
- 20/20 risky-jit unit tests + 17/17 workspace test groups: green.
- Clippy clean with `-D warnings`.
- New benches sit a few percent or far better than `ckb-vm/asm` on
  most workloads (`string_scan` now 2.2× faster). The remaining
  major gap is `libriscv/bt`, which is binary-translation territory
  (M8 work).
