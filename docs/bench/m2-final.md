# M2 final: predecode + batched limits + macro-op fusion + region cache

All M2 features landed. Captured 2026-05-24 on the development host with
`cargo bench -p risky-runtime --bench elfs -- --sample-size 20
--measurement-time 3` for stable numbers.

| Bench                       | M1 ref   | M2 fast  | Speed-up |
| --------------------------- | -------- | -------- | -------- |
| `interp/loop_int` (2M)      | 18.2 ms  | 10.6 ms  | 1.72×    |
| `interp/loop_branch` (600K) | 8.1 ms   | 4.9 ms   | 1.63×    |
| `interp/memcpy_1mib` (786K) | 10.0 ms  | 6.7 ms   | 1.49×    |
| `interp/fib28` (14.9M)      | 154.9 ms | 81.1 ms  | **1.91×** |
| `syscall/write_1byte_x10k`  | 3.0 ms   | 2.9 ms   | 1.04×    |
| `one_shot/musl_hello_world` | 2.9 ms   | 3.1 ms   | 0.93× *  |
| `instance/hello_run_only`   | 2.6 ms   | 2.5 ms   | 1.05× *  |

\* small-program one-shots are dominated by ELF parse + arena setup; M4
(snapshot/reset) is the right fix.

## MIPS achieved (M2 fast)

- `loop_int`: 2M / 10.6ms = **189 MIPS**
- `fib28`: 14.9M / 81.1ms = **184 MIPS**
- `loop_branch`: 600K / 4.9ms = **122 MIPS**

Up from ~88–130 MIPS at M1 baseline.

## vs DESIGN-v1 targets (extrapolated)

| Metric                                  | M1 target | M2 target | Actual    | Verdict     |
| --------------------------------------- | --------- | --------- | --------- | ----------- |
| Tight integer loop (1e8 iters)          | ≤ 5 s     | ≤ 1.5 s   | ~1.06 s   | **Meets M2** |
| Branch-heavy loop (1e8 iters)           | ≤ 8 s     | ≤ 3 s     | ~4.9 s    | misses M2   |
| `memcpy` 1 MiB                          | ≤ 20 ms   | ≤ 5 ms    | 6.7 ms    | misses (close) |
| Syscall `write` 1-byte (1e6 calls)      | ≤ 2 s     | ≤ 800 ms  | ~290 ms   | **Meets M2** |
| Hello-world one-shot                    | ≤ 5 ms    | ≤ 2 ms    | 3.1 ms    | misses (parse-bound) |

Two M2 targets cleared with margin; three miss but within ~2× of target.
The remaining gap to M5 (JIT) is ~10–15×.

## Implementation summary (cumulative M2)

| Slice  | What                                                                                                       |
| ------ | ---------------------------------------------------------------------------------------------------------- |
| M2.1   | Predecoded slot table built at `Module::from_elf`; one slot per 2-byte half-word; Arc-shared.              |
| M2.2   | `run_fast` outer loop batches limit + `tohost` checks every 256 retired instructions.                      |
| M2.3   | Macro-op fusion: `AUIPC+ADDI`, `LUI+ADDI`, `AUIPC+JALR`, `SLLI+SRLI` (zext32), `SLLI+SRAI` (sext32).        |
| M2.4   | `ContigArena` caches the last-matched region index — turns per-access region scan into one compare. Also dropped a redundant bounds re-check inside the access fast path. |

All four slices are correctness-neutral: 108 upstream `riscv-tests`
binaries × both engines = 216 conformance runs all pass. 17/17 workspace
test groups green. Clippy clean with `-D warnings`.

## Where the remaining gap is

- `loop_branch` and `memcpy` still pay full per-instruction dispatch
  cost (big match on internal opcode). Going below ~5ns/instruction
  needs either threaded dispatch / computed-goto, or moving to M5 JIT.
- Hello-world one-shot is dominated by parsing + `LinuxLike` heap
  layout. M4 snapshot/reset would amortize both.
