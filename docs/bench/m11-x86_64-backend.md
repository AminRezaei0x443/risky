# M11 — x86_64 backend + OnDisk cache

Tracked on Linux x86_64 during M11 bring-up. Each subphase records
the verification commands that were run and any benchmark signal
available at that point.

## M11.1 — Backend scaffold

Landed:

- `risky_jit::HostIsa` compile-time host selection.
- `risky-jit/src/x86_64.rs` with a small reusable x86_64 byte emitter
  (`Reg64`, `Emit`) covering `mov` and `ret` smoke cases.
- Linux executable-memory W^X tightening:
  - allocate RW, not RWX;
  - finalize with `mprotect(..., RX)`;
  - patch finalized literal pools by temporarily flipping RX -> RW -> RX.
- x86_64 smoke tests for direct machine-code execution and finalized
  mapping patching.

### Verification

Host:

```text
Linux invariant-instance-00 6.8.0-110-generic x86_64
rustc 1.94.0 (4a4ef493e 2026-03-02)
```

Commands:

```text
cargo test -p risky-jit
cargo test -p risky-runtime --tests --no-run
```

Result:

- `risky-jit`: 6 unit tests passed, including all x86_64 scaffold
  tests; doctest compile passed.
- `risky-runtime --tests --no-run`: all runtime integration tests
  compiled on x86_64.
- Existing warnings remain: function-item-to-integer casts in
  `risky-jit/src/helpers.rs`, plus unused runtime imports on x86_64.

### Benchmark

Command:

```text
cargo bench -p risky-runtime --bench elfs -- module/musl_hello.load --sample-size 10
```

Result:

| Benchmark | Time |
| --- | ---: |
| `module/musl_hello.load` | `[1.1192 ms 1.1275 ms 1.1343 ms]` |

Notes:

- M11.1 is scaffold-only; no RV64 block is compiled through x86_64
  codegen yet, so there is no x86_64 JIT workload benchmark to report.
- The long-running RV64 bench fixtures under `elfs/bench/target/...`
  were not built in this workspace, so the filtered Criterion run
  skipped them and measured only `musl_hello` module loading.
