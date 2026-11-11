# CPython 3.12 under risky — cross-engine benchmark

Captured 2026-07-22 on Linux x86_64. This experiment runs the same
static RV64GC CPython 3.12.3 binary and the same five Python workloads
through risky's reference, fast, and JIT engines, the experimental
JIT+Cranelift path, and libriscv 0.3's interpreter and binary translator.

## Method

- Host: Intel Xeon E-2176G (6 cores / 12 threads, up to 4.7 GHz), Linux
  6.8.0. Runs were pinned to CPU 2 with its governor set to `performance`.
- Toolchain: rustc 1.94.0. Guest: 24 MiB statically linked CPython 3.12.3,
  built by `elfs/cpython/build.sh` with `-march=rv64gc`.
- Five measured runs per workload/engine after one warm-up. Every sample is
  a fresh host process and fresh guest runtime. Tables report medians; raw
  ranges and CV are retained below and all 150 samples are in
  `docs/bench/data/m25-cpython-matrix-2026-07-22.txt`.
- All engines use CPython's compiled-in `/usr/local` prefix and the same
  uncompressed `python312.zip`. `getrandom` is deterministic in both
  harnesses, so the guest instruction path is repeatable.
- `run ms` starts immediately before guest execution. For risky, `total ms`
  also includes ELF read/parse (~61 ms median) and Runtime instantiation
  (~7 ms). For libriscv, total adds `Machine::new` (~32 ms from a warm
  translation cache).

The full matrix consumed 11m47s of host time at 99% of one CPU and peaked
at 247 MiB RSS. Every run produced the expected output and exited zero.

## Results: median guest-run wall time

Lower is better. `clif` means risky JIT with the Cranelift feature enabled;
it is not a fourth execution engine.

| workload | ref | fast | **jit** | clif | libriscv interp | libriscv BT (warm) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| startup (`pass`) | 2278.5 ms | 1126.1 | **828.5** | 1682.4 | 312.1 | **133.7** |
| `fib(28)` | 20431.0 | 10280.9 | **2715.1** | 3806.6 | 1433.3 | **757.5** |
| `sum(range(2M))` | 17600.0 | 7924.2 | **2266.0** | 3559.4 | 1264.7 | **601.1** |
| `sorted(100k)` | 8664.0 | 4196.7 | **1739.6** | 2741.1 | 1109.5 | **349.5** |
| string/hash loop | 18085.2 | 9323.0 | **3031.0** | 4295.9 | 2567.2 | **701.3** |

Median emulated throughput (MIPS):

| workload | ref | fast | **jit** | clif | libriscv interp | libriscv BT |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| startup | 45.4 | 91.9 | **124.9** | 61.5 | 331.8 | **774.7** |
| `fib(28)` | 43.2 | 85.8 | **324.8** | 231.6 | 615.3 | **1164.2** |
| `sum(range(2M))` | 42.9 | 95.3 | **333.4** | 212.3 | 597.5 | **1257.1** |
| `sorted(100k)` | 43.8 | 90.4 | **218.1** | 138.4 | 341.7 | **1084.7** |
| string/hash loop | 43.1 | 83.5 | **257.0** | 181.3 | 303.4 | **1110.9** |

The main risky result is stable: on compute-heavy CPython, the baseline JIT
is **7.5-7.8x faster than reference** and **3.5-3.8x faster than fast**.
Sort and object/string-heavy code is more memory/helper-bound, reducing the
JIT advantage to 5.0-6.0x over reference.

## End-to-end startup

The startup row is deliberately a complete `python3 -S -c pass`, not a tiny
ELF fixture. For risky/jit, the 828.5 ms guest run becomes **896.9 ms total**
after ELF load/parse and instantiate. libriscv's warm binary-translated path
is **166.2 ms total** (133.7 ms run + ~32 ms cached Machine construction).

The earlier M25 draft reported 74M startup instructions via a directory at
`PYTHONHOME=/py`. The common-prefix/zip setup used here retires 103.5M. This
is a workload change made for cross-engine parity, not a runtime regression.

## Cranelift: real coverage, wrong integration shape

Cranelift compiles **44.9%** of CPython's observed IR blocks, and output is
correct, but blanket routing is slower than the baseline JIT on every
workload:

| workload | clif slowdown vs plain JIT |
| --- | ---: |
| startup | 2.03x |
| `fib(28)` | 1.40x |
| `sum(range(2M))` | 1.57x |
| `sorted(100k)` | 1.58x |
| string/hash loop | 1.42x |

The experiment validates the M24 design conclusion rather than the current
integration: Cranelift must be a selective hot-block tier with linked exits.
The current blocks return to the dispatcher at every boundary and pay the
~140x higher compile cost even when a block is cold. Better local codegen
cannot recover those two taxes on CPython's memory-heavy interpreter loop.

## libriscv: faster steady state, but not stock and not cold

Unmodified libriscv 0.3 does **not** run this CPython binary:

1. Its `brk` handler advances the reported program break without making the
   added pages writable. CPython faults after 166,280 instructions on its
   first glibc heap growth (`Protection fault`, address 0).
2. Holding `brk` at the ELF heap base makes glibc use libriscv's working
   `mmap` allocator, but stdlib directory enumeration then returns `EBADF`.
3. An uncompressed bootstrap stdlib zip avoids `getdents64` and the omitted
   zlib extension. A deterministic `getrandom` callback removes Python hash
   seed variation. These benchmark-only adaptations live in
   `lab/libriscv-cpython/`; they do not patch libriscv itself.

With those explicit workarounds, libriscv's interpreter is **1.18-2.65x
faster** than risky/jit, and its warm binary translator is **3.58-6.20x
faster**. That is the current throughput ceiling.

The first binary-translated load is a separate deployment cost. A clean
CPython translation measured **653.720 seconds (10m54s) blocked inside
`Machine::new`** before guest execution; the generated cache artifact is
21 MiB, and the host `cc1` process was observed at ~4.8 GiB RSS. A cached
load is ~32 ms. Approximate first-sight break-even versus risky/jit is:

| workload | invocations needed to amortize 653.7s translation |
| --- | ---: |
| startup-only | ~941 |
| `fib(28)` | ~334 |
| `sum(range(2M))` | ~393 |
| `sorted(100k)` | ~470 |
| string/hash loop | ~281 |

This is why libriscv-BT and risky-JIT answer different deployment needs:
libriscv buys peak throughput with whole-program C generation, a host C
toolchain, high first-sight latency, and a persistent artifact; risky starts
executing lazily in-process and pays compilation only for reached blocks.

## Behavioral cross-check

Once `getrandom` was pinned, each engine's retired count was identical across
its five samples. risky ref/fast/jit/clif agree exactly. The two independent
emulators agree within **0.087%** on every workload (within 0.015% on four of
five), despite different syscall implementations. That is useful differential
evidence that the benchmark is executing the same guest path; it is not a
formal ISA proof, which remains covered separately by the M22 assurance work.

## Variance and raw data

Most risky rows have 0.6-6.0% run-time CV. Median is used because a few
libriscv samples were descheduled (visible as isolated 15-38% CV rows); the
instruction counts remained fixed, showing host scheduling rather than guest
behavior changed. Min/max/CV for every row can be regenerated with:

```sh
python3 elfs/cpython/summarize.py \
  docs/bench/data/m25-cpython-matrix-2026-07-22.txt
```

## Reproduce

```sh
elfs/cpython/build.sh
elfs/cpython/prepare-libriscv.sh
RUNS=5 elfs/cpython/bench-matrix.sh > cpython-matrix.txt
python3 elfs/cpython/summarize.py cpython-matrix.txt
```

The setup script installs the experiment's `/usr/local` symlinks and
uncompressed bootstrap zip. `bench-matrix.sh` builds isolated target trees for
plain risky, Cranelift, libriscv-interpreter, and libriscv-BT so Cargo feature
unification cannot silently change a mode.
