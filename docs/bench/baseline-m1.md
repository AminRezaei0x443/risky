# M1 reference-interpreter baseline

Captured on `2026-05-23` on the development host. Run with
`cargo bench -p risky-runtime --bench elfs -- --quick`.

| Bench                       | Median time | Instructions | ~MIPS |
| --------------------------- | ----------- | ------------ | ----- |
| `interp/loop_int`           | 15.5 ms     | 2,000,004    | 129   |
| `interp/loop_branch`        | 6.8 ms      | 600,055      | 88    |
| `interp/memcpy_1mib`        | 8.4 ms      | 786,519      | 94    |
| `interp/fib28`              | 137.9 ms    | 14,912,626   | 108   |
| `syscall/write_1byte_x10k`  | 2.9 ms      | (varies)     | —     |
| `one_shot/musl_hello_world` | 2.9 ms      | 827          | —     |
| `instance/hello_run_only`   | 3.3 ms      | 7            | —     |

## Extrapolated comparison to DESIGN-v1 targets

| Metric (design)                    | Target (M1) | Target (M2) | Actual (extrap.) | Verdict        |
| ---------------------------------- | ----------- | ----------- | ---------------- | -------------- |
| Tight integer loop (1e8 iters)     | ≤ 5 s       | ≤ 1.5 s     | ~1.55 s          | Meets M2       |
| Branch-heavy loop (1e8 iters)      | ≤ 8 s       | ≤ 3 s       | ~6.8 s           | Meets M1 only  |
| `memcpy` 1 MiB                     | ≤ 20 ms     | ≤ 5 ms      | 8.4 ms           | Meets M1 only  |
| Syscall `write` 1-byte (1e6 calls) | ≤ 2 s       | ≤ 800 ms    | ~290 ms          | Meets M2       |
| Hello-world one-shot               | ≤ 5 ms      | ≤ 2 ms      | 2.9 ms           | Meets M1 only  |

Hot paths needing M2 work: branch-heavy dispatch, per-instruction
overhead (memcpy / hello one-shot).
