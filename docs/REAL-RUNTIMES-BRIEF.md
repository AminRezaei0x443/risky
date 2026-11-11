# Brief: real Python & JavaScript runtimes on risky — with numbers

**Question:** can risky run a *real* Python and a *real* JS engine compiled for
RISC-V — not a toy? **Answer: yes, both, correctly, fast.**

Two upstream interpreters were cross-compiled to **static RV64 Linux** ELFs and
run under risky's `LinuxLike` across all three engines:

- **MicroPython** (github.com/micropython/micropython, unix `minimal`) — 138 KiB
- **QuickJS** (github.com/quickjs-ng/quickjs, `qjs` CLI) — 1.18 MiB

Toolchain: `riscv64-linux-musl` (gcc 11.2). One-command reproduce:
`elfs/runtimes/build-runtimes.sh`. Run: `risky run <bin> --engine jit -- <args>`.

## Headline performance numbers

Compute workload (recursive fib), one host x86_64 core:

| Runtime / workload | retired instructions | reference | fast interp | **JIT** | JIT speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| **MicroPython** `fib(25)` | 226,470,172 | 5385 ms (42.1 MIPS) | 2804 ms (80.8 MIPS) | **642 ms (352.9 MIPS)** | **8.4× / 4.4×** |
| **QuickJS** `fib(30)` | 1,858,805,175 | 43,433 ms (42.8 MIPS) | 23,411 ms (79.4 MIPS) | **2717 ms (684.2 MIPS)** | **16.0× / 8.6×** |

- The JIT runs a **real Python interpreter at 353 MIPS** and a **real JS engine
  at 684 MIPS**.
- JIT is **8.4× (Python)** and **16× (JS)** faster than the reference interp;
  **4.4×–8.6×** faster than the predecoded fast interp.
- Both produce **bit-exact correct output** (fib(25)=75025, fib(30)=832040).

## Correctness spot-checks (all exact)

| | MicroPython | QuickJS |
| --- | --- | --- |
| arithmetic | `2+3`→5, `sum(range(10))`→45 | `6*7`→42, `[1,2,3].reduce(+)`→6 |
| **floating point** | — | `Math.sqrt(2)`→1.4142135623730951 |
| stdlib | `sorted`, `dict`, `'x'*5`, `sys.version` | `JSON.stringify`, `.map`, `Date(0).getUTCFullYear()`→1970, `Math.random()`∈[0,1) |

## What it took (cross-cutting findings)

1. **ISA gap found via the M16 audit tracer (fixed, M16.3):** QuickJS is
   FP-heavy and emits compressed FP load/store (`c.fld/fsd/fldsp/fsdsp`);
   risky's RVC decoder stubbed those as illegal, so qjs trapped on its first FP
   spill. Implemented all four → both runtimes run. Conformance stayed 18/18.
2. **Syscall surface (M16) — already sufficient.** Audited surface:
   MicroPython uses 9 syscalls, QuickJS 10; **zero denials, zero ENOSYS
   failures**. risky's `LinuxLike` runs real Python + JS as-is.
3. **Build wrinkles handled:** a single-threaded `__atomic_*` shim (riscv64 has
   no sub-word atomics; no `libatomic` in the toolchain), and `-static -no-pie`
   for fixed-address `ET_EXEC` (risky's loader doesn't relocate PIE).
4. **M14 `.risky` format — measured, honest:** storing predecoded state can't
   speed Module construction (parse+predecode is already cheap; the predecoded
   table is ~16× the code). The real cold-start cost is JIT *compilation*; the
   format's value is bundling pre-compiled JIT blocks (future work). Numbers in
   `docs/bench/m14-risky-format.md`.

## Cross-emulator comparison (added 2026-07-21)

An 11-workload suite (not just fib) now runs both runtimes across
risky, libriscv-bt, and ckb-vm — see
`docs/bench/real-runtimes-showdown.md`. Short version: risky is the
only engine that runs everything; libriscv is 2.3–4.9× faster where it
runs but pays 7¼ minutes of blocking host GCC per new binary
(measured) and aborts on the allocation-heavy workloads; ckb-vm can't
load these binaries at all.

## Real CPython hybrid AOT (added 2026-07-25)

M27 now compiles the real static RV64GC CPython 3.12.3 binary into a
module-keyed Cranelift AOT image, with baseline-JIT fallback for unsupported
or unprofitable functions. The practical min-256 image contains 566 large
functions / 106,916 entry PCs and improves all five measured CPython
workloads after module load:

| CPython workload | linked JIT | hybrid AOT | speedup |
|---|---:|---:|---:|
| startup | 795.3 ms | **551.4 ms** | **1.44x** |
| `fib(28)` | 1,752.8 | **1,493.3** | **1.17x** |
| `sum(range(2M))` | 1,428.7 | **1,225.3** | **1.17x** |
| `sorted(100k)` | 1,321.7 | **1,067.2** | **1.24x** |
| string/hash | 2,380.1 | **2,035.0** | **1.17x** |

The 147 MiB artifact takes ~1.01s to validate/install, so it is a warmed
shared-Module optimization (3–5-run break-even), not a one-shot cold-start
win. Exact output and guest instruction counts match the baseline. Full
architecture, security boundary, failures, and raw data:
`docs/bench/m27-cpython-hybrid-aot.md`.

## CLI for reproduction

```
risky run elfs/runtimes/qjs --engine jit --mem 805306368 -- -e "console.log(40+2)"
risky run elfs/runtimes/micropython --engine jit -- -c "print(6*7)"
risky run <bin> --audit -- ...        # print the syscall surface + cap denials
```

`--engine ref|fast|jit`, `--audit`, and wall-time/MIPS reporting were added to
the CLI (M16.3). Tests: `crates/risky-runtime/tests/real_runtimes.rs` runs both
under all three engines.
