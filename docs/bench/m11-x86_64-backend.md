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

> **Correction (2026-06-24).** The warm-cache "signoff" originally recorded
> here was measured against a benchmark that kept the producer `Module`
> alive across the loop, so it timed in-process weak-registry reuse, not an
> on-disk reload — `JitBlockCache::from_ondisk` returns the already-rehydrated
> cache from the process-local registry and never calls `disk.load()` while an
> equivalent module is alive. The benchmark has been corrected (the
> `jit.ondisk_warm` case split into `jit.ondisk_reload` + `jit.inproc_reuse`,
> plus a new `cold_start` group that reads fresh ELF bytes each iteration) and
> all cache numbers re-measured. **Corrected conclusion: the `≤ 1.5 ms`
> cold-start target is NOT met — a true cold start with the cache is ~4.8 ms,
> which is *slower* than recompiling from scratch (~2.7 ms), because the
> per-load SHA-256 over the 1 MiB module dominates.** A separately discovered
> release-mode JIT `SIGSEGV` (an `imm8` stack-frame overflow) was **root-caused
> and fixed** in this pass — see *Correctness* below; the differential suite
> now passes in debug and release on x86_64. See the corrected *Benchmark*,
> *Correctness*, and *Performance decision* sections.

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
  instead of repeatedly decoding the cache file. **This is an in-process
  optimization only**: it helps the many-live-instances case but does nothing
  for a fresh process, where the registry starts empty and the `.rjc` file
  must still be read, decoded, and rehydrated.
- OnDisk cache keys still use SHA-256 over the full module bytes, but
  repeated loads first consult a weak byte-slice hash memo. A cached SHA is
  reused only after exact byte equality against a still-live module image.
  **A true cold start (fresh process, or no byte-equal `Arc` alive) re-pays
  the full SHA-256** — which the corrected benchmark below shows is the
  dominant cold-start cost.
- The one-shot benchmark now passes the already-read ELF bytes as
  `Arc<[u8]>` for all variants, avoiding a 1 MiB `Vec` clone that was not
  part of parse/load/run behavior.

Still external / skipped / NOT met:

- The CI workflow has been added but cannot be proven green until it runs
  on GitHub-hosted Linux x86_64, Linux AArch64, and macOS AArch64 runners.
  Note CI runs tests in **debug only** (`cargo test`, never `--release`) and
  builds **no** RV64 fixtures, so the focused runtime tests (`jit_e2e`,
  `call_api`, most of `tracer`/`sparse_runtime`, and the differential corpus)
  silently skip in CI — they `eprintln!("skip")` when their fixtures are
  absent. CI therefore does not run conformance and would not catch the
  release-mode crash below.
- **The `≤ 1.5 ms` warm-cache cold-start target is NOT met.** A true cold
  start with the on-disk cache is ~4.8 ms (corrected *Benchmark* below).
- **Conformance "all green" is only partially met.** The release-mode JIT
  `SIGSEGV` is now fixed (see *Correctness*) and the differential diff agrees
  ref/fast/JIT on the rv64u* corpus in debug and release on x86_64. Still
  open: the conformance suite (`upstream_riscv_tests.rs`) only runs
  `Engine::{Ref, Fast}` — the JIT is exercised only by the differential diff,
  not an independent conformance pass — and the AArch64 arch leg has not run.
- Cross-host long-bench ratio checks still need comparable GitHub-hosted
  macOS/AArch64 data; the 20-30% cross-host ratio criterion is unverified.
  The local run below establishes the Linux x86_64 side only.
- SparsePages `.jit.sparse` is not emitted by the `elfs` Criterion harness
  on x86_64; SparsePages x86_64 JIT correctness is covered by focused
  `risky-jit` unit tests. (The `sparse_runtime` "4 passed with x86_64
  SparsePages JIT enabled" line overstated this: those 4 x86_64 tests run
  ref/fast — the `run_jit`-on-SparsePages tests are aarch64-gated.)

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

### Benchmark — corrected (2026-06-24)

Command (re-measured on this Linux x86_64 host):

```text
cargo bench -p risky-runtime --bench elfs -- '(one_shot|cold_start)' --sample-size 20
```

One-shot, shared `Arc<[u8]>` bytes. Parse is re-done each iteration but the
byte image stays alive, so the SHA-256 module hash is memoized away — these
rows isolate **execution + cache cost**, not the hash:

| Benchmark | Time `[lo med hi]` | Measures |
| --- | ---: | --- |
| `one_shot/…ref` | `[555.6 µs 558.8 µs 562.6 µs]` | reference interpreter |
| `one_shot/…fast` | `[606.2 µs 663.9 µs 745.1 µs]` | fast interpreter |
| `one_shot/…jit` | `[1.985 ms 2.003 ms 2.028 ms]` | cold JIT, recompile each iter |
| `one_shot/…jit.ondisk_reload` | `[1.312 ms 1.429 ms 1.581 ms]` | **real** `.rjc` read + decode + rehydrate (producer dropped; hash memoized) |
| `one_shot/…jit.inproc_reuse` | `[641.3 µs 661.7 µs 674.5 µs]` | process-local registry hit, no disk — this is what the old `ondisk_warm` actually measured |

Cold start, fresh ELF read each iteration (models an ephemeral plugin spawn:
pays file read + SHA-256 + parse + cache decode / recompile, nothing warm
in-process). This is the number the `≤ 1.5 ms` target should be judged
against:

| Benchmark | Time `[lo med hi]` | Measures |
| --- | ---: | --- |
| `cold_start/musl_hello.nocache.jit` | `[2.727 ms 2.752 ms 2.782 ms]` | recompile every hot block |
| `cold_start/musl_hello.ondisk.jit` | `[4.778 ms 4.803 ms 4.832 ms]` | read + hash + on-disk reload |

Corrected signoff conclusions:

- **The `≤ 1.5 ms` warm-cache cold-start target is NOT met.** A true cold
  start with the on-disk cache is **~4.80 ms** — above the 1.5 ms target and
  above the ~2.7 ms recompile baseline it was meant to beat.
- **The OnDisk cache is currently net-negative for cold start.** Reloading
  from disk (`4.80 ms`) is *slower* than recompiling from scratch
  (`2.75 ms`). The dominant cost is the SHA-256 over the full 1 MiB module,
  paid on every cold load to key the cache file; decode + rehydration adds
  the rest. For this small workload, hashing + decoding costs more than
  re-JITting the handful of hot blocks.
- The cache *does* help once the module's byte image is already resident in
  the process (hash memoized): `ondisk_reload` 1.43 ms < cold compile
  2.00 ms. The pinned-sibling fast path (`inproc_reuse`, ~662 µs) is genuinely
  fast — but that is the **many-live-instances** scenario, not cold start, and
  is exactly what the old `ondisk_warm` number measured.
- Net: as built, the OnDisk cache accelerates warm-process re-instantiation
  but regresses the ephemeral serverless cold start it was designed for. To
  meet the target the per-load SHA-256 must be removed (e.g. a precomputed
  key in the `.risky` format, M14) or the decode path made cheaper than
  recompilation.

Full local sweep, mean times (prior local run; these long-bench ContigArena
numbers are unaffected by the cache correction and were re-audit-confirmed as
real JIT speedups over the fast interpreter):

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
| `instance/hello_run_only.ref` | `14.35 µs` |
| `instance/hello_run_only.fast` | `14.16 µs` |
| `module/musl_hello.load` | `1.165 ms` |
| `module/arith.instantiate_only` | `13.53 µs` |
| `module/arith.instantiate_from_snapshot` | `33.686 ms` |

(The prior `one_shot/musl_hello_world.*` means are superseded by the
corrected, re-measured tables above; the old `ondisk_warm` variant no longer
exists — it was split into `ondisk_reload` + `inproc_reuse`.)

Notes:

- Local Linux x86_64 long workloads show ContigArena JIT speedups over the
  fast interpreter. Cross-host ratio signoff remains external until the
  GitHub-hosted matrix produces comparable AArch64/macOS data.
- CI signoff remains external until the GitHub-hosted matrix runs.

### Correctness — release-mode JIT crash (FIXED)

A release-only memory-safety bug in the x86_64 JIT was found and fixed during
this correction pass. Before the fix the differential suite passed in debug
but `SIGSEGV`'d in release (`diff_rv64ui`); after the fix it passes in both:

```text
cargo test -p risky-runtime --test differential            # 8 passed
cargo test -p risky-runtime --test differential --release   # 8 passed (was SIGSEGV)
```

**Root cause.** The IR backend's variable-size prologue selected the
`sub rsp, imm8` short form whenever the frame fit in a `u8`. But `83 /5 ib`
sign-extends the imm8, so a 136-byte (`0x88`) frame was emitted as
`sub rsp, -120` — RSP moved *up* into the caller's frame, and the block's
SSA-slot stores clobbered the host stack. Guest state stayed correct (the
slots are self-consistent and `cpu` is reloaded from the frame), so the
differential diff *passed* — the corruption was invisible to a guest-state
check and benign in debug's stack layout, but a hard crash in release.
`rv64ui-p-or` triggered it: its 64-bit constant-building blocks need a
136-byte frame (`> 127`). Fix: select the short form on `i8` (-128..=127),
fall back to `sub/add rsp, imm32` otherwise (`risky-jit/src/x86_64.rs`,
`sub_rsp_imm`/`add_rsp_imm`), plus a regression test.

**Two process gaps let it ship undetected** — still worth closing:

- The upstream conformance suite (`tests/upstream_riscv_tests.rs`) runs only
  `Engine::{Ref, Fast}` — never the JIT. JIT correctness is checked solely by
  the differential diff, not an independent conformance pass.
- CI runs `cargo test` in **debug**, never `--release`, so a release-only
  codegen bug like this would not surface in CI even with the matrix green.

### Performance decision — cold-start cache (documented, not optimized)

The corrected benchmark shows the OnDisk cache is net-negative for a true
cold start (~4.8 ms with cache vs ~2.7 ms recompiling). The entire gap is the
SHA-256 over the full 1 MiB module, paid on every cold load to derive the
cache key — decode+rehydrate itself is *faster* than recompiling
(`ondisk_reload` 1.43 ms < cold `jit` 2.00 ms once the hash is amortized).

We are **deliberately not optimizing this now**, because the only lever is the
cache key and changing it is correctness-sensitive: the roadmap's own policy
is "OnDisk cache invalidation is famously hard — hash both inputs, never
accept partial matches." Weakening the key to a cheap non-cryptographic hash
risks a collision loading wrong native code (a crash or silent miscompute).

The correct fix belongs to **M14's `.risky` pre-laid-out format**: store a
precomputed content key (and the compiled blocks) at build time so cold load
neither re-hashes nor re-parses. Until then, the honest guidance is:

- The OnDisk cache is a win for the **many-live-instances / warm-process**
  pattern (the process-local registry hit, ~0.66 ms), not for fresh-process
  cold start. Embedders chasing cold start should wait for the `.risky`
  format rather than enable the OnDisk cache.
- If a cheaper key is pursued before M14, keep SHA-256 *inside* the file and
  verify it on hit; only the *lookup* key may be cheap, and a verified strong
  hash must still gate acceptance.

---

## M11 close-out (M11.7–M11.9, 2026-06)

Loose ends from the corrected M11.6 status, addressed (CI hardening
intentionally postponed to a later milestone).

### M11.7 — Independent JIT conformance pass

The conformance suite (`tests/upstream_riscv_tests.rs`) previously ran only
`Engine::{Ref, Fast}`; the JIT was checked only indirectly by the differential
diff. Added a JIT leg that runs the full `rv64u*` corpus through `run_jit` and
asserts the HTIF `tohost == 1` pass signal directly. A JIT regression now
fails conformance on its own.

It immediately paid for itself: it surfaced an **engine-wide FP bug** the
differential diff could never catch (ref and jit were equally wrong, so they
agreed). `fadd`/`fdiv`/`fsqrt` wrote the host FPU's NaN bits, but RISC-V
mandates the canonical quiet NaN (f32 `0x7fc00000`, f64 `0x7ff8…`). e.g.
`Inf + (-Inf)` failed the exact-bits check in `rv64uf/ud` `fadd` subtest 11 and
`fdiv`. Fixed by canonicalizing NaN results across all FP arithmetic
(add/sub/mul/div/sqrt/fma) and the both-NaN `fmin`/`fmax` case in
`risky-core` — so all three engines benefit (the JIT routes FP through the
interpreter step).

**Result:** 6/6 conformance groups green across Ref, Fast, and JIT
(18/18 tests, debug and release). The "6/6 / all green" claim is now true; it
previously was not even for Ref (`fadd`/`fdiv` flag-subtests failed).

### M11.8 — x86_64 IR peephole (redundant-reload elimination)

The stack-slot IR backend reloaded every operand from its slot, even though
each op leaves its result in RAX immediately before storing it. Added a
forwarding peephole: when an op's first operand is the previous op's value, the
slot reload into RAX is elided (the value is already there). Only the
first-operand-into-RAX load is touched; every other read still goes through the
slot, so the model is otherwise unchanged. Constant-building chains
(`lui → addiw → slli → addi`, common in the corpus) drop one `mov` per op.

Correctness verified against the **full conformance corpus × 3 engines + the
differential diff, in both debug and release** — the strongest available net
for a codegen change.

This is a bounded win, not the full fix. **A real x86_64 IR register allocator
remains future work** — the backend still spills every SSA value to a stack
slot rather than keeping live values in registers, and loads/stores/div/rem/
high-mul/indirect IR shapes still fall back to the direct emitter. x86_64 is at
*correctness* parity with AArch64, not *performance* parity.

### M11.9 — SparsePages cache sharing + backend-aware key + x86_64 coverage

- SparsePages JIT cache moved from a private per-Runtime cache (recompiled for
  every instance) to a Module-held `jit_cache_sparse`, shared across instances.
  A `CompileCounter` test confirms the second SparsePages instance pays zero
  cold-start compiles.
- The OnDisk cache key is now backend-aware (`contig`/`sparse` filename tag),
  so the two backends' caches can never cross-load — the prerequisite the
  roadmap named for sparse persistence.
- Enabled the SparsePages JIT runtime tests and the `.jit.sparse` Criterion
  variant on x86_64 (were aarch64-only).

**Deferred (documented):** on-disk *persistence* of compiled blocks is only
safe same-process today. JIT'd helper calls bake absolute helper addresses
(`mov rax, <addr>; call rax`), so a cross-process reload would call stale
addresses — this affects ContigArena too, and is why even the corrected M11.6
warm-cache reload is an in-process measurement. A correct cross-process cache
needs helper relocation on reload, folded into the M14 `.risky` format work.

### Status after close-out

| Item | State |
| --- | --- |
| JIT conformance (independent, 6/6 × 3 engines) | ✅ done (M11.7) |
| FP NaN canonicalization (all engines) | ✅ done (M11.7) |
| x86_64 IR redundant-reload peephole | ✅ done (M11.8) |
| x86_64 IR register allocator / full op coverage | ⏳ future perf work |
| SparsePages cross-instance cache sharing | ✅ done (M11.9) |
| Backend-aware OnDisk key | ✅ done (M11.9) |
| x86_64 SparsePages JIT test + bench coverage | ✅ done (M11.9) |
| Cross-process OnDisk persistence (helper relocation) | ⏳ deferred to M14 |
| CI hardening (release leg, fixtures, run-not-compile) | ⏸ postponed (later milestone) |
