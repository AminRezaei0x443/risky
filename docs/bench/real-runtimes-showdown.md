# Real-runtime showdown — MicroPython & QuickJS across emulators (2026-07-21)

The M15 numbers proved risky runs real Python and JS. This report runs
those runtimes through the **competitor emulators too**, on a broader
workload suite than fib — same guest binaries, same host (Linux
x86_64, 12-core), one core per run.

Harness: `crates/risky-runtime/examples/runtime_showdown.rs` +
`elfs/runtimes/showdown.sh`. Engines: risky-fast (predecoded interp),
risky-jit (baseline JIT), **libriscv 0.3 with binary translation**
(whole-program → C → host GCC), **ckb-vm 0.24** (interp + asm).
Wall time covers execution only; guest binaries are the M15
cross-compiles (MicroPython minimal 138 KiB, quickjs-ng `qjs`
1.18 MiB, static RV64 musl).

## Headline

- risky and libriscv **agree on retired instructions within ~0.01 %**
  on every workload (e.g. qjs fib30: 1,858,804,188 vs 1,858,827,679 —
  the delta is startup bookkeeping). Two independent implementations
  retiring the same count is strong cross-validation of both.
- **ckb-vm cannot run either binary**: `MemOutOfBound` at load/startup
  under both its interpreter and asm engines (fixed 4 MiB guest
  address space), and it implements RV64IMC+A+B only — no F/D, which
  the hard-float builds require anyway.
- **libriscv fails two of six QuickJS workloads** out of the box: the
  allocation-heavy `obj_churn` and `str_join` die at ~3–4 M
  instructions with a guest `EBREAK` (abort — the musl/qjs OOM path)
  under its default syscall emulation. risky runs all eleven
  workloads to correct output.
- Where libriscv-bt runs, it is **2.3–4.9× faster** than risky-jit —
  bought with a *first-ever-binary* translation cost, measured clean:
  **435 s (7¼ min) of blocking wall time** for qjs (it emits 28 MB of
  C and compiles it with host `cc -O2`, single-core, synchronously
  inside machine construction; cached thereafter, ~10 ms warm load).
  risky's lazy per-block JIT compiles qjs's startup path inline in
  ~70 ms with no toolchain dependency.

## MicroPython (unix minimal) — 5 workloads

| Workload | retired instr | risky-fast | risky-jit | jit MIPS | libriscv-bt | bt vs jit |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `fib25` (recursion) | 226.5 M | 2815 ms | **606 ms** | 374 | 124 ms | 4.9× |
| `loop_sum` 500 k | 525.7 M | 5336 ms | **1195 ms** | 440 | 322 ms | 3.7× |
| `dict_churn` 300 k | 373.6 M | 4505 ms | **947 ms** | 394 | 239 ms | 4.0× |
| `sort` 100 k | 178.8 M | 1479 ms | **354 ms** | 505 | 96 ms | 3.7× |
| `str_hash` 132 k chars | 312.8 M | 3165 ms | **874 ms** | 358 | 208 ms | 4.2× |

All outputs exact on every engine that runs.

## QuickJS (qjs) — 6 workloads

| Workload | retired instr | risky-fast | risky-jit | jit MIPS | libriscv-bt | bt vs jit |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `fib30` (recursion) | 1858.8 M | 22 772 ms | **2611 ms** | 712 | 1009 ms | 2.6× |
| `loop_sum` 2 M | 880.4 M | 9315 ms | **1723 ms** | 511 | 670 ms | 2.6× |
| `obj_churn` 300 k | 911.3 M | 12 065 ms | **3555 ms** | 256 | **fails** (guest abort) | — |
| `sort` 100 k (comparator) | 1391.8 M | 17 214 ms | **2611 ms** | 533 | 744 ms | 3.5× |
| `str_join` 200 k | 654.5 M | 8357 ms | **2168 ms** | 302 | **fails** (guest abort) | — |
| `float_sqrt` 1 M (D-ext FP) | 1026.4 M | 12 462 ms | **2238 ms** | 459 | 992 ms | 2.3× |

## Reading the results

- **Coverage beats peak MIPS for the plugin use case.** risky is the
  only engine here that runs all 11 workloads: ckb-vm can't load the
  binaries, and libriscv's default Linux emulation aborts on the two
  workloads that stress the allocator (rapid string/object churn →
  heap growth patterns its default syscall surface mishandles; the
  guest's malloc gives up and hits the musl abort `ebreak`). risky's
  `LinuxLike` brk/mmap surface — audited against exactly these
  runtimes in M16 — handles them.
- **risky-jit's spread is informative**: 712 MIPS on call-heavy fib30
  down to 256 MIPS on obj_churn. The allocation-heavy workloads are
  helper-call-heavy (loads/stores dominate); that's precisely the
  x86_64 regalloc/IR-coverage gap called out as post-0.1 perf work.
- **The libriscv comparison is a cold-start trade, not a strict
  ranking.** Its 2.3–4.9× advantage assumes the 7¼-minute GCC
  translation of a new binary already happened (measured: 435 s
  blocking in `Machine::new` for qjs, cold cache; ~seconds for the
  138 KiB MicroPython). Through the Rust crate the wait is
  unavoidable — upstream C++ libriscv offers background live-patch
  translation and an embedded-TCC mode, but the wrapper exposes
  neither. Per-invocation sandboxes that see new binaries can't
  amortize that; risky compiles lazily per block with no external
  compiler and starts qjs in tens of ms cold. (libriscv caches
  translations in `/tmp/rvbintr-*`, keyed by segment CRC.)
- Engine-agreement instruction counts also pin the *workload sizes*:
  the suite spans 179 M – 1.86 B retired instructions per run.

## Reproduce

```console
$ cargo build --release -p risky-runtime --example runtime_showdown
$ elfs/runtimes/showdown.sh                      # risky-fast risky-jit libriscv
$ elfs/runtimes/showdown.sh risky-jit            # one engine
$ elfs/runtimes/showdown.sh ckb-interp ckb-asm   # records the failures
```

First libriscv qjs invocation pays the GCC translation (minutes);
subsequent runs hit `/tmp/rvbintr-*`. `INSTR_LIMIT=<n>` bounds a
libriscv run for diagnosis; `VERBOSE=1` surfaces its loader/abort
detail.
