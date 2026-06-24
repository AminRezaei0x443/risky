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

## M11.2 — Integer baseline JIT

Landed:

- x86_64 SysV-entry RV64 block compiler for the ContigArena backend.
- Integer ALU, W-op, branch, `JAL`, `JALR`, and direct
  `AUIPC+JALR` lowering.
- x86_64 block-linking pool entries that patch through the shared
  runtime JIT cache.
- Runtime/native-JIT cfg widening so `Engine::best()` selects JIT on
  x86_64. SparsePages intentionally falls back to `run_fast()` until
  M11.3 adds memory/helper parity.
- Differential, e2e, tracer, and Criterion contig-JIT harnesses now
  run on both AArch64 and x86_64.

### Verification

Commands:

```text
cargo test -p risky-jit
cargo test -p risky-runtime --test jit_e2e --test differential --test tracer --test call_api --test async_run
cargo test -p risky-runtime --tests --no-run
cargo bench -p risky-runtime --bench elfs --no-run
cargo bench -p risky-runtime --bench compare --no-run
```

Result:

- `risky-jit`: 7 unit tests passed, including x86_64 machine-code
  smoke tests and a compiled RV64I block test; doctest compile passed.
- Focused runtime tests passed on x86_64:
  - `call_api`: 6 passed.
  - `differential`: 8 passed, including JIT-vs-reference comparison.
  - `jit_e2e`: 4 passed.
  - `tracer`: 4 passed, including JIT compile/dispatch hooks.
  - `async_run`: compiled with 0 runnable tests in this configuration.
- Full runtime integration tests compiled via `--tests --no-run`.
- Both changed Criterion bench binaries (`elfs`, `compare`) compiled.
- Existing warnings remain: function-item-to-integer casts in
  `risky-jit/src/helpers.rs`.

### Benchmark

Command:

```text
cargo bench -p risky-runtime --bench elfs -- one_shot/musl_hello_world --sample-size 10
```

Result:

| Benchmark | Time |
| --- | ---: |
| `one_shot/musl_hello_world.ref` | `[1.4487 ms 1.4733 ms 1.4964 ms]` |
| `one_shot/musl_hello_world.fast` | `[1.4653 ms 1.4745 ms 1.4849 ms]` |
| `one_shot/musl_hello_world.jit` | `[3.0551 ms 3.0974 ms 3.1393 ms]` |

Notes:

- The long-running RV64 bench fixtures under `elfs/bench/target/...`
  were still absent, so Criterion skipped them and measured the
  available `musl_hello` one-shot path.
- The M11.2 x86_64 JIT is expected to be slower on this workload:
  `musl_hello` exercises memory/syscall-heavy code, while this phase
  only emits integer/control-flow blocks. Loads, stores, FP, CSR, AMO,
  and other helpers still exit to runtime/interpreter paths until M11.3.

## M11.3 — Memory + helper parity

Landed:

- x86_64 SysV helper-call frame: entry `cpu`/memory arguments are saved
  in an aligned stack frame, restored around helper calls, and restored
  before linked tail-calls.
- ContigArena and SparsePages load/store helper dispatch for all RV64
  integer load/store widths.
- AMO/LR/SC, FP, CSR, WFI, MRET, and SRET helper dispatch.
- SparsePages `Engine::Jit` enablement on x86_64.
- Focused x86_64 JIT tests for ContigArena and SparsePages load/store
  blocks.
- Fault polling now preserves helper return values in `RAX` while using
  `R10` as the scratch flag register.

Deferred:

- The x86_64 ContigArena inline region-cache memory fast path is not
  part of M11.3. This phase closes correctness/helper parity first; the
  inline fast path is tracked in M11.4/M11.6 before performance signoff.

### Verification

Commands:

```text
cargo test -p risky-jit
cargo test -p risky-runtime --test jit_e2e --test differential --test sparse_runtime --test tracer --test call_api
```

Result:

- `risky-jit`: 9 unit tests passed, including direct x86_64
  ContigArena and SparsePages load/store helper blocks; doctest compile
  passed.
- Focused runtime tests passed on x86_64:
  - `call_api`: 6 passed.
  - `differential`: 8 passed, including RV64UI/UM/UA/UF/UD/UC and
    `musl_hello` JIT-vs-reference comparison.
  - `jit_e2e`: 4 passed.
  - `sparse_runtime`: 4 passed with x86_64 SparsePages JIT enabled.
  - `tracer`: 4 passed.
- Existing warnings remain: function-item-to-integer casts in
  `risky-jit/src/helpers.rs`.

### Benchmark

Command:

```text
cargo bench -p risky-runtime --bench elfs -- one_shot/musl_hello_world --sample-size 10
```

Result:

| Benchmark | Time |
| --- | ---: |
| `one_shot/musl_hello_world.ref` | `[1.4698 ms 1.4855 ms 1.5167 ms]` |
| `one_shot/musl_hello_world.fast` | `[1.4782 ms 1.5340 ms 1.5724 ms]` |
| `one_shot/musl_hello_world.jit` | `[2.8437 ms 3.0233 ms 3.2256 ms]` |

Notes:

- The long-running RV64 bench fixtures under `elfs/bench/target/...`
  were still absent, so Criterion skipped them and measured the
  available `musl_hello` one-shot path.
- JIT improved slightly from M11.2's `[3.0551 ms 3.0974 ms
  3.1393 ms]`, but remains slower than ref/fast on this cold one-shot
  workload because x86_64 memory operations still go through helpers
  instead of the inline ContigArena fast path.

## M11.4 — ContigArena inline path + IR / optimizer parity

Landed:

- ContigArena inline load/store fast path in the x86_64 direct emitter:
  generated blocks now probe the cached load/RW regions and branch to the
  existing helper slow path only on cache miss or bounds failure.
- Shared IR modules widened from AArch64-only to AArch64/x86_64, with
  architecture-neutral IR branch condition codes.
- x86_64 `compile_ir` bridge and stack-slot backend for ALU/control-flow
  optimized blocks. The route runs `lower_to_ir -> cse -> dce` and falls
  back to the direct emitter when an IR shape is outside this conservative
  backend.
- Unit coverage for direct ContigArena/SparsePages memory blocks and for a
  runnable IR-compiled ALU jump block.

Deferred:

- x86_64 IR register allocation and broader IR op coverage are follow-up
  performance work. This phase establishes correctness and an optimizer
  entry point without forcing memory-heavy or complex IR through a stack
  backend.

### Verification

Commands:

```text
cargo test -p risky-jit
cargo test -p risky-runtime --test jit_e2e --test differential --test sparse_runtime --test tracer --test call_api
```

Result:

- `risky-jit`: 36 unit tests passed, including the new x86_64
  IR-compiled ALU block and direct ContigArena/SparsePages memory blocks;
  doctest compile passed.
- Focused runtime tests passed on x86_64:
  - `call_api`: 6 passed.
  - `differential`: 8 passed, including RV64UI/UM/UA/UF/UD/UC and
    `musl_hello` JIT-vs-reference comparison.
  - `jit_e2e`: 4 passed.
  - `sparse_runtime`: 4 passed.
  - `tracer`: 4 passed.
- Existing warnings remain: function-item-to-integer casts in
  `risky-jit/src/helpers.rs`.

### Benchmark

Command:

```text
cargo bench -p risky-runtime --bench elfs -- one_shot/musl_hello_world --sample-size 10
```

Result:

| Benchmark | Time |
| --- | ---: |
| `one_shot/musl_hello_world.ref` | `[1.4544 ms 1.4930 ms 1.5310 ms]` |
| `one_shot/musl_hello_world.fast` | `[1.4743 ms 1.5331 ms 1.6515 ms]` |
| `one_shot/musl_hello_world.jit` | `[3.0226 ms 3.0528 ms 3.0770 ms]` |

Notes:

- The long-running RV64 bench fixtures under `elfs/bench/target/...` were
  still absent, so Criterion skipped them and measured the available
  `musl_hello` one-shot path.
- The inline memory fast path does not materially change this cold
  one-shot result. Parse/JIT compile/syscall costs dominate, and the
  conservative stack-slot IR route intentionally falls back on memory-heavy
  blocks.

## M11.5 — OnDisk cache

Landed:

- `ModuleConfig::with_ondisk_cache_dir`, enabling a persistent native-code
  cache per parsed `Module`.
- Versioned `.rjc` cache files keyed by module SHA-256, cache format
  version, JIT cache ABI, host architecture, host OS, and JIT version
  string.
- Best-effort load/store behavior: missing, corrupt, stale, or mismatched
  cache files are treated as misses; write failures do not affect the
  in-memory JIT cache.
- Normalized persisted block bytes: process-local block-link pool entries
  are stored as zero and materialized with the current
  `jit_exit_to_runtime` address on reload.
- Reload into executable memory during `Module::from_elf`; cached blocks
  share one `ExecMem` mapping per loaded cache file and then go through the
  existing block-link patch registry.
- Focused integration coverage for reload, corrupt-file miss behavior, and
  zero fresh compile events on a warm cache hit.
- Criterion coverage for `musl_hello_world.jit.ondisk_warm`.

Deferred:

- SparsePages private JIT caches are not persisted yet. The runtime still
  uses a backend-specific private cache for SparsePages, so persistence
  needs a backend-aware cache key before it is safe.
- Warm-cache performance signoff remains M11.6 work. The functional cache
  hits, but eager decode/rehydration is still slower than cold JIT on the
  current `musl_hello` one-shot benchmark.

### Verification

Commands:

```text
cargo test -p risky-runtime --test ondisk_cache -- --nocapture
cargo test -p risky-jit
cargo test -p risky-runtime --test jit_e2e --test differential --test sparse_runtime --test tracer --test call_api --test ondisk_cache
cargo test -p risky-runtime --tests --no-run
cargo bench -p risky-runtime --bench elfs --no-run
```

Result:

- `ondisk_cache`: 2 passed. The warm-cache reload test verifies a fresh
  `Module::from_elf` preloads cached blocks and a tracer observes zero
  new `on_block_compile` events on the second run.
- `risky-jit`: 36 unit tests passed; doctest compile passed.
- Focused runtime tests passed on x86_64:
  - `call_api`: 6 passed.
  - `differential`: 8 passed, including RV64UI/UM/UA/UF/UD/UC and
    `musl_hello` JIT-vs-reference comparison.
  - `jit_e2e`: 4 passed.
  - `ondisk_cache`: 2 passed.
  - `sparse_runtime`: 4 passed.
  - `tracer`: 4 passed.
- Full runtime integration tests compiled via `--tests --no-run`.
- The `elfs` Criterion benchmark binary compiled with the new warm-cache
  case.
- Existing warnings remain: function-item-to-integer casts in
  `risky-jit/src/helpers.rs`.

### Benchmark

Command:

```text
cargo bench -p risky-runtime --bench elfs -- one_shot/musl_hello_world --sample-size 10
```

Result:

| Benchmark | Time |
| --- | ---: |
| `one_shot/musl_hello_world.ref` | `[1.4495 ms 1.4629 ms 1.4822 ms]` |
| `one_shot/musl_hello_world.fast` | `[1.4564 ms 1.5866 ms 1.7889 ms]` |
| `one_shot/musl_hello_world.jit` | `[3.0489 ms 3.1002 ms 3.1558 ms]` |
| `one_shot/musl_hello_world.jit.ondisk_warm` | `[6.2812 ms 6.3482 ms 6.3999 ms]` |

Notes:

- The long-running RV64 bench fixtures under `elfs/bench/target/...` were
  still absent, so Criterion skipped them and measured the available
  `musl_hello` one-shot path.
- The warm-cache result proves the cache path is not yet a performance
  signoff: it avoids recompilation, but `Module::from_elf` still pays
  eager cache-file read, decode, block rehydration, and link patching costs.
  M11.6 must either reduce that cost or explicitly defer the
  `≤ 1.5 ms` warm-cache target.

## M11.6 — CI + bench signoff

Landed:

- GitHub Actions workflow at `.github/workflows/ci.yml` with a native-JIT
  matrix for:
  - Linux x86_64: `ubuntu-24.04`.
  - Linux AArch64: `ubuntu-24.04-arm`.
  - macOS AArch64: `macos-15`.
- Each matrix leg runs:
  - `cargo test -p risky-jit`
  - focused runtime native-JIT tests (`jit_e2e`, `differential`,
    `sparse_runtime`, `tracer`, `call_api`, `ondisk_cache`)
  - `cargo test -p risky-runtime --tests --no-run`
  - `cargo bench -p risky-runtime --bench elfs --no-run`
- OnDisk preload now installs cached blocks in two passes: first build the
  complete block table, then patch cached link sites. This avoids the
  pending-link registry churn used for live incremental compilation.
- OnDisk warm reload now uses a process-local weak cache registry so
  equivalent live modules can share an already rehydrated native-code cache
  instead of repeatedly decoding the cache file.
- OnDisk cache keys still use SHA-256 over the full module bytes, but
  repeated loads first consult a weak byte-slice hash memo. A cached SHA is
  reused only after exact byte equality against a still-live module image.
- The one-shot benchmark now passes the already-read ELF bytes as
  `Arc<[u8]>` for all variants, avoiding a 1 MiB `Vec` clone that was not
  part of parse/load/run behavior.

Still external / skipped:

- The CI workflow has been added but cannot be proven green until it runs
  on GitHub-hosted Linux x86_64, Linux AArch64, and macOS AArch64 runners.
- Cross-host long-bench ratio checks still need comparable GitHub-hosted
  macOS/AArch64 data. The local run below establishes the Linux x86_64 side.
- SparsePages `.jit.sparse` is not emitted by the `elfs` Criterion harness
  on x86_64; SparsePages x86_64 JIT correctness is covered by focused
  runtime tests instead.

### Verification

Commands:

```text
rustup target add riscv64imac-unknown-none-elf
./elfs/build.sh
cargo test -p risky-runtime --test ondisk_cache -- --nocapture
cargo bench -p risky-runtime --bench elfs -- --sample-size 10
cargo bench -p risky-runtime --bench elfs -- instance/hello_run_only --sample-size 10
cargo bench -p risky-runtime --bench elfs -- module/arith --sample-size 10
```

Result:

- `ondisk_cache`: 2 passed after process-local cache reuse and exact-byte
  SHA memoization. The tests explicitly drop the first module before reload
  where disk behavior, not process-local reuse, is being checked.
- `./elfs/build.sh`: built `arith`, `bench`, `echo_argc`, and `hello`
  RV64 fixtures after installing the `riscv64imac-unknown-none-elf` target.
- `elfs` Criterion sweep: all Linux x86_64 ContigArena long workloads were
  measured locally; previously skipped `instance/hello_run_only` and
  `module/arith.instantiate_*` were measured after building their fixtures.
- Existing warnings remain: function-item-to-integer casts in
  `risky-jit/src/helpers.rs`.

### Benchmark

Warm-cache command:

```text
cargo bench -p risky-runtime --bench elfs -- one_shot/musl_hello_world --sample-size 10
```

Focused warm-cache result:

| Benchmark | Time |
| --- | ---: |
| `one_shot/musl_hello_world.ref` | `[593.84 µs 608.48 µs 619.18 µs]` |
| `one_shot/musl_hello_world.fast` | `[598.53 µs 611.47 µs 624.74 µs]` |
| `one_shot/musl_hello_world.jit` | `[2.1379 ms 2.1775 ms 2.2083 ms]` |
| `one_shot/musl_hello_world.jit.ondisk_warm` | `[588.87 µs 602.37 µs 615.06 µs]` |

Full local sweep, mean times:

| Benchmark | Ref | Fast | JIT | Sparse ref | Sparse fast | JIT / fast |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `interp/fib28` | `342.076 ms` | `179.126 ms` | `32.888 ms` | `1.347 s` | `610.196 ms` | `0.18x` |
| `interp/loop_branch` | `12.573 ms` | `4.316 ms` | `846.60 µs` | `68.093 ms` | `34.490 ms` | `0.20x` |
| `interp/loop_int` | `33.049 ms` | `14.033 ms` | `3.935 ms` | `147.183 ms` | `46.853 ms` | `0.28x` |
| `interp/memcpy_1mib` | `15.300 ms` | `8.075 ms` | `681.18 µs` | `85.056 ms` | `45.494 ms` | `0.08x` |
| `syscall/write_1byte_x10k` | `1.582 ms` | `1.146 ms` | `681.23 µs` | `35.729 ms` | `32.144 ms` | `0.59x` |
| `workload/base64_decode_1k_x1k` | `330.028 ms` | `140.253 ms` | `14.519 ms` | `886.118 ms` | `221.120 ms` | `0.10x` |
| `workload/sha256_1mib` | `1.795 s` | `767.703 ms` | `38.452 ms` | `4.559 s` | `1.213 s` | `0.05x` |
| `workload/string_scan_256k_x100` | `833.233 ms` | `375.904 ms` | `28.754 ms` | `2.687 s` | `499.319 ms` | `0.08x` |

Other local means:

| Benchmark | Mean |
| --- | ---: |
| `one_shot/musl_hello_world.ref` | `611.78 µs` |
| `one_shot/musl_hello_world.fast` | `616.43 µs` |
| `one_shot/musl_hello_world.jit` | `2.182 ms` |
| `one_shot/musl_hello_world.jit.ondisk_warm` | `744.59 µs` |
| `instance/hello_run_only.ref` | `14.35 µs` |
| `instance/hello_run_only.fast` | `14.16 µs` |
| `module/musl_hello.load` | `1.165 ms` |
| `module/arith.instantiate_only` | `13.53 µs` |
| `module/arith.instantiate_from_snapshot` | `33.686 ms` |

Notes:

- Local warm-cache `musl_hello` signoff is now below the `≤ 1.5 ms` target
  in both the focused run and the full local sweep.
- Local Linux x86_64 long workloads show ContigArena JIT speedups over the
  fast interpreter. Cross-host ratio signoff remains external until the
  GitHub-hosted matrix produces comparable AArch64/macOS data.
- CI signoff remains external until the GitHub-hosted matrix runs.
