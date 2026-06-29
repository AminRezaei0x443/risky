# M15 — real language runtimes (MicroPython + QuickJS) — report

**Can risky actually run a real Python and a real JS runtime compiled for
RISC-V? Yes.** Both are upstream interpreters, cross-compiled to static RV64
Linux ELFs and run under risky's `LinuxLike` across all three engines.

## The runtimes

| Runtime | Source | Build | Size | Status |
| --- | --- | --- | ---: | --- |
| **MicroPython** | github.com/micropython/micropython (unix `minimal`) | musl cross, `-static -no-pie` | 138 KiB | runs |
| **QuickJS** | github.com/quickjs-ng/quickjs (`qjs` CLI) | cmake cross + musl, `-static` | 1.18 MiB | runs |

Toolchain: `musl.cc` `riscv64-linux-musl-cross` (gcc 11.2). Reproduce with
`elfs/runtimes/build-runtimes.sh`. Two cross-compile wrinkles, both handled:
- riscv64 has no native sub-word atomics and this musl toolchain ships no
  `libatomic`; `elfs/runtimes/atomic_shim.c` provides the `__atomic_*` byte/
  halfword builtins (the guest is single-threaded under risky).
- QuickJS is FP-heavy and emits compressed FP double load/store
  (`c.fld/fsd/fldsp/fsdsp`); risky's RVC decoder stubbed those as illegal —
  **found via the M16 audit tracer and fixed (M16.3)**. Without it, qjs
  trapped on the first FP register spill.

## Correctness (a sample, all exact)

- MicroPython: `print(2+3)`→`5`, `sum(range(10))`→`45`, `sorted([3,1,2])`,
  `'x'*5`, `{'a':1}`, `print(sys.version)` — all correct.
- QuickJS: `2+3`→`5`, `Math.sqrt(2)`→`1.4142135623730951` (real RV64 D-ext FP),
  `(new Date(0)).getUTCFullYear()`→`1970`, `JSON.stringify`, `.map/.reduce`,
  `Math.random()` in `[0,1)` — all correct.

## Performance — numbers, across engines

Compute workload, run via `risky run --engine {ref|fast|jit}`:

| Runtime / workload | retired instr | ref | fast | **jit** | jit vs ref |
| --- | ---: | ---: | ---: | ---: | ---: |
| MicroPython `fib(25)` | 226.5 M | 5385 ms · 42.1 MIPS | 2804 ms · 80.8 | **642 ms · 352.9 MIPS** | **8.4×** |
| QuickJS `fib(30)` | 1858.8 M | 43 433 ms · 42.8 MIPS | 23 411 ms · 79.4 | **2717 ms · 684.2 MIPS** | **16.0×** |

The JIT carries a real Python interpreter at **353 MIPS** and a real JS engine
at **684 MIPS** — 8–16× over the reference interpreter, 4–9× over the fast
predecoded interpreter. (684 MIPS = one host x86_64 core executing ~684 M
emulated RV64 instructions/sec through QuickJS's bytecode loop.)

## Startup (small workload)

| Runtime | workload | instr | wall (ref/fast) |
| --- | --- | ---: | --- |
| MicroPython | `print(2+3)` | 73.9 K | ~2 ms / ~1 ms |
| QuickJS | `console.log(2+3)` | 172.5 K (cold init) | ~4 ms / ~2 ms |

QuickJS pays a larger fixed init (it builds its standard objects); MicroPython
minimal starts in tens of µs of guest work.

## Validation

`tests/real_runtimes.rs` runs both runtimes under ref/fast/jit and asserts
output (skips if the binaries aren't built). The earlier `tinyeval` guest
(M15.1) remains as a self-contained minimal demo; **M15.3 is the real thing.**
