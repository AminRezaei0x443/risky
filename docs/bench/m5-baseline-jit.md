# M5 baseline JIT

Captured 2026-05-24 on Apple Silicon (development host) with
`cargo bench -p risky-runtime --bench elfs -- --quick 'interp/'`.

| Bench                       | M1 ref   | M2 fast  | M5 jit   |
| --------------------------- | -------- | -------- | -------- |
| `interp/loop_int` (2M)      | 17.0 ms  | 9.9 ms   | 16.2 ms  |
| `interp/loop_branch` (600K) | 7.0 ms   | 4.5 ms   | 6.4 ms   |
| `interp/memcpy_1mib` (786K) | 8.3 ms   | 5.5 ms   | 12.2 ms  |

The JIT is **correct** but currently **not yet faster** than the M2
predecoded interpreter. All 109 upstream `riscv-tests` binaries, all
local fixtures, and the full musl-hello path produce identical CPU
state and outcomes across all three engines (`ref`, `fast`, `jit`) —
verified by the differential test runner.

## Why the M5 JIT loses to the M2 interpreter

The baseline ships as a "shape proof" — the native-code pipeline works
end-to-end. Performance wins require optimizations that are explicitly
M6+ work per DESIGN-v1:

1. **Loads/stores fall back to interpreter.** Every guest load or store
   ends the JIT block; the runtime then takes one interpreter step
   before re-entering the JIT cache lookup. `memcpy_1mib` is mostly
   loads + stores, so it spends almost all its time bouncing. Compiling
   loads/stores with a fast-path memory check (region-cache aware) is
   the single biggest win available.
2. **Per-block overhead in the outer loop.** After each block returns,
   the runtime re-checks limits + `tohost` + does a HashMap lookup for
   the next block. The M2 interpreter batches limit checks every 256
   ops; the JIT batches them every block, which for tight 2-op loops
   (loop_int) is *worse* per-instruction.
3. **No block linking.** A JIT block that branches back to itself
   (loop body) returns to the runtime, which re-looks-up the same
   block via HashMap. Direct block-to-block tail jumps (or inline
   caches) eliminate that round-trip.
4. **No hot-register pinning.** Every guest register access reloads
   from memory. Pinning even `a0..a5` and `t0..t6` to host registers
   would halve memory traffic for typical code.
5. **JIT compilation is on the timed path.** Each bench iteration starts
   with an empty JIT cache; the first block call pays compile cost.
   For very short programs this is significant. A per-Module shared
   cache (M6 work for proper multi-instance JIT) would amortize this.

## What the M5 JIT delivers

- W^X executable memory abstraction working on Apple Silicon (MAP_JIT
  + `pthread_jit_write_protect_np` + `sys_icache_invalidate`).
- AArch64 emitter covering the subset needed for the baseline.
- One-block-at-a-time codegen for the integer subset (LUI, AUIPC,
  ADDI/SLTI/SLTIU/XORI/ORI/ANDI, ADD/SUB/AND/OR/XOR, direct branches,
  JAL, and the macro-op fusions FusedLuiAddi + FusedAuipcAddi).
- Runtime integration: `Runtime::run_jit` with per-Runtime block
  cache, interpreter fallback for unsupported ops, and identical
  external semantics to `run` / `run_fast`.
- Differential parity across all conformance corpora.

## Targets vs DESIGN-v1 (M5)

| Metric                                  | Target (M5) | Actual    | Verdict     |
| --------------------------------------- | ----------- | --------- | ----------- |
| Tight integer loop (1e8 iters)          | ≤ 200 ms    | ~1.6 s    | misses (10×) |
| Branch-heavy loop (1e8 iters)           | ≤ 400 ms    | ~6.4 s    | misses |
| `memcpy` 1 MiB                          | ≤ 500 µs    | 12.2 ms   | misses (24×) |
| Baseline compile, per KiB of `.text`    | ≤ 200 µs    | n/a       | not measured (per-block-on-demand) |

These targets are achievable with the M6 work above; the baseline as
shipped focuses on getting the pipeline correct so the optimizations
build on a proven foundation.
