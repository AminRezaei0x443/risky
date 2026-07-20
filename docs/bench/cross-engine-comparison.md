# Cross-engine RISC-V emulator comparison

Captured 2026-05-25 on Apple Silicon (development host).
**Fresh 2026-07-20 Linux x86_64 numbers (post-M11 JIT) live in
`docs/RELEASE-v0.1.md` §3** — headline change: risky/jit now leads
ckb-vm/asm on all seven fixtures.
Run via `cargo bench -p risky-runtime --bench compare -- --quick`.

## Engines

| Engine                | Type                       | Source                                |
| --------------------- | -------------------------- | ------------------------------------- |
| **risky/fast**        | Predecoded interp          | Our M2 fast interpreter               |
| **risky/jit**         | Baseline JIT (AArch64)     | Our M5/M6 single-pass JIT             |
| **ckb-vm/interp**     | Pure-Rust interp           | Nervos CKB's `DefaultMachine`         |
| **ckb-vm/asm**        | Asm dispatch (aarch64)     | Nervos CKB's `AsmMachine`             |
| **libriscv/interp**   | Threaded-bytecode interp   | libriscv with BT compiled out         |
| **libriscv/bt**       | Binary translation         | libriscv with BT compiled in          |

The `libriscv/interp` vs `libriscv/bt` numbers come from two separate
builds — the C wrapper doesn't expose a runtime toggle, so the
`binary-translation` Cargo feature decides which one you measure.
`Cargo.toml` defaults to the BT build; capture interp numbers by
temporarily dropping the feature (commented in the Cargo.toml).

All engines share the same RV64IMAC ELF inputs, exit via the
Linux-style `SYS_exit` (a7=93) syscall, and run with `instruction_limit
= u64::MAX`.

Engines deliberately not included:

- **rvemu** — expects raw binary at DRAM_BASE (0x8000_0000); would need
  a separate linker target. Not worth a one-data-point comparison.
- **PolkaVM** — uses its own bytecode/ABI; our Linux-userspace ECALL
  ELFs don't run as-is. Would require maintaining parallel bench
  targets in their toolchain.

## Results (median wall time, --quick)

| Bench              | risky/fast | risky/jit | ckb/interp | ckb/asm    | libriscv/interp | libriscv/bt |
| ------------------ | ---------: | --------: | ---------: | ---------: | --------------: | ----------: |
| `loop_int` (2M)    | 11.1 ms    | 2.62 ms   | 14.2 ms    | 2.39 ms    | 5.42 ms         | 2.83 ms     |
| `loop_branch`      |  4.86 ms   | 4.73 ms   | —          | 1.94 ms    | 3.24 ms         | 2.83 ms     |
| `memcpy_1mib`      |  5.58 ms   | 3.48 ms   |  5.57 ms   | 1.11 ms    | 5.27 ms         | 2.72 ms     |
| `fib28` (14.9M)    | 79.6 ms    | 45.0 ms   | 150.9 ms   | 25.6 ms    | 24.0 ms         | **8.5 ms**  |
| `sha256_1mib`      | 357 ms     | 304 ms    | (skipped)  | 87.5 ms    | 99.0 ms         | **14.8 ms** |
| `base64_decode`    | (skipped)  | 82.6 ms   | (skipped)  | (skipped)  | 24.2 ms         | **5.2 ms**  |
| `string_scan_256k` | 217 ms     | 66.7 ms   | (skipped)  | 40.9 ms    | 65.9 ms         | **7.2 ms**  |

`(skipped)` = criterion's --quick mode bailed on the slowest engines
for that bench (their per-iteration cost exceeded the time budget).
Re-run without `--quick` to fill those cells (slow: ~10 minutes total).

Criterion reports a 95% confidence interval as `[lo, median, hi]` for
every measurement; only the median is shown here. The HTML report at
`target/criterion/report/` has per-bench distribution plots, outlier
counts, and PDF/violin plots.

## Reading the table

- **Pure-Rust interpreters** (risky/fast vs ckb/interp): risky/fast wins
  ~1.3-1.8×. Our predecoded slot table + batched limit checks pay off.
- **libriscv/interp** beats both pure-Rust interpreters on every bench
  except `loop_int` — their threaded-bytecode dispatch (computed-goto
  C++ on the host) outperforms our predecoded-slot interpreter on
  realistic workloads. Useful reality check: just doing a *better*
  interpreter (no JIT, no binary translation) gets you 3-5× over our
  current M2 fast interpreter on long programs.
- **Compiled engines** (risky/jit vs ckb/asm): ckb/asm wins ~1.2-3×.
  Their hand-tuned aarch64 dispatch loop has been refined over years;
  our M6 JIT is ~2 weeks of work. Closing this gap is the main M7
  opportunity (block linking, inline caches, more macro-op fusion).
- **libriscv/bt** is a different category: it compiles RISC-V to host
  machine code at first execution. On the short benches the compile
  cost shows (`loop_int` 2.83 vs ckb/asm 2.39); on longer benches it
  amortizes spectacularly — 5-10× faster than the next-best engine.
  This is our M7+ target: get to "libriscv on a bad day" with a
  tracing engine.
- **libriscv interp → BT speedup**: 1.9× on `loop_int` (compile
  overhead drag), 6.7× on `sha256`, 9.2× on `string_scan`. The
  amortization curve flattens past a few hundred ms of work.

## Caveats

- **System variance**: Apple Silicon has variable boost behavior;
  re-running back-to-back can shift absolute numbers ±10%. The
  *ratios* between engines are stable.
- **Bench shapes**: all benches end via `SYS_exit`. Each engine pays
  one instantiate + one teardown per criterion sample, included in the
  measured time. For the longer workloads (fib28+) this overhead is
  negligible; for `loop_int` it's a small but real factor.
- **Memory model differences**: ckb-vm uses paged sparse memory;
  libriscv uses contiguous DRAM; risky uses ContigArena. Memory
  faulting semantics differ but our benches don't fault.
- **No `--bench-size` sweep yet**: numbers are at a single workload
  size per bench. A 1KiB / 64KiB / 1MiB sweep on memcpy would reveal
  per-byte vs setup costs more clearly. Tracked as future work.

## How to reproduce

```sh
# Build the bench ELFs (one-time, then cargo notices changes):
cd elfs/bench && cargo build --release && cd ../..

# Quick run (~3 min):
cargo bench -p risky-runtime --bench compare -- --quick

# Full run with confidence intervals (~15 min):
cargo bench -p risky-runtime --bench compare

# Single bench, all engines:
cargo bench -p risky-runtime --bench compare -- "memcpy"

# Browse HTML report:
open target/criterion/report/index.html
```

## Bench source

- Microbenchmarks (loop_int, loop_branch, memcpy, fib) — naked asm in
  `elfs/bench/src/`.
- Mini-workloads (sha256, base64, string_scan) — hand-rolled no_std
  Rust in `elfs/bench/src/`, also there.
- Bench harness — `crates/risky-runtime/benches/compare.rs`.

## Known limitations

- ckb-vm and libriscv comparisons live in `dev-dependencies` of
  `risky-runtime`. They're only built when running benches/tests, not
  in the main build, but they do add to the workspace download size.
- libriscv requires a C++ toolchain at build time (it's a CMake C++
  library wrapped via FFI). On macOS, Xcode CLI tools suffice; on
  Linux, `build-essential` does.
- libriscv binary translation invokes a C compiler at *runtime* on
  first execution to JIT-compile the loaded program. Some platforms
  may need GCC/clang in `PATH`.
