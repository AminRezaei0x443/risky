# M2.1+M2.2 results: predecoded cache + batched limit checks

Captured 2026-05-24 on the same development host as the M1 baseline. The
M1 reference column is the original-step interpreter; the M2 "fast"
column uses `Runtime::run_fast()` which: (1) executes pre-decoded
`Instr` slots cached at `Module::from_elf`, and (2) batches the
limit-check / `tohost` poll every 256 retired instructions.

| Bench                       | M1 ref     | M2 fast    | Speed-up |
| --------------------------- | ---------- | ---------- | -------- |
| `interp/loop_int` (2M)      | 19.8 ms    | 10.8 ms    | 1.83×    |
| `interp/loop_branch` (600K) | 7.3 ms     | 4.6 ms     | 1.57×    |
| `interp/memcpy_1mib` (786K) | 8.9 ms     | 5.6 ms     | 1.61×    |
| `interp/fib28` (14.9M)      | 169.6 ms   | 90.1 ms    | 1.88×    |
| `syscall/write_1byte_x10k`  | 2.9 ms     | 2.8 ms     | 1.03×    |
| `one_shot/musl_hello_world` | 2.6 ms     | 2.8 ms     | 0.92× *  |
| `instance/hello_run_only`   | 2.1 ms     | 2.1 ms     | 1.00× *  |

\* For tiny programs the per-run cost is dominated by Module parsing +
arena setup, not interpreter speed. M4 (snapshot/reset) is the right
optimization for those cases.

## vs DESIGN-v1 targets

| Metric                                  | Target (M1) | Target (M2) | Actual (extrap.) | Verdict          |
| --------------------------------------- | ----------- | ----------- | ---------------- | ---------------- |
| Tight integer loop (1e8 iters)          | ≤ 5 s       | ≤ 1.5 s     | ~1.08 s          | **Meets M2**     |
| Branch-heavy loop (1e8 iters)           | ≤ 8 s       | ≤ 3 s       | ~4.6 s           | Meets M1; missed |
| `memcpy` 1 MiB                          | ≤ 20 ms     | ≤ 5 ms      | 5.6 ms           | Meets M1; missed |
| Syscall `write` 1-byte (1e6 calls)      | ≤ 2 s       | ≤ 800 ms    | ~280 ms          | **Meets M2**     |
| Hello-world one-shot                    | ≤ 5 ms      | ≤ 2 ms      | 2.8 ms           | Meets M1; missed |

The remaining M2 misses (`loop_branch`, `memcpy`, hello one-shot)
should close with macro-op fusion (next slice) and the snapshot-based
instance creation in M4.

## Implementation summary

- `risky-core::predecode` — slot-per-2-bytes table indexed by
  `(pc - base) / 2`, built once at `Module::from_elf` for every
  PT_LOAD with `PF_X`. Arc-shared across instances.
- `risky-core::step_with_instr` — public entry that runs the existing
  `execute` machinery on an already-decoded `Instr`, skipping fetch + decode.
- `risky-runtime::Runtime::run_fast` — outer loop checks limits +
  `tohost` once per 256-instruction batch; inner loop runs predecoded
  slots back-to-back.
- Falls back automatically to per-instruction `step` when PC enters a
  non-predecoded region (e.g. M-mode trap_vector).

All 108 upstream `riscv-tests` binaries pass on both engines. Zero
semantic regressions; clippy clean.
