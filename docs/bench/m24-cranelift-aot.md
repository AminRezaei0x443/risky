# Cranelift AOT (whole-program) — experiment (2026-07-23)

> **Verification update (2026-07-24):** the wide-region speedups reproduce.
> A new bounds-guarded mode shows a 26–29% cost on memory-intensive cases;
> the original trusted-flat-memory numbers are therefore upper bounds rather
> than sandbox-equivalent throughput. See
> [`m24-cranelift-verification.md`](m24-cranelift-verification.md).

Follow-up to `m24-cranelift-tier.md`. That report measured Cranelift wired
as a **per-block** tier and found it 1.4–2.0× *slower* than risky's own JIT
on CPython. The diagnosis was that the loss came from the *integration*
(one Cranelift function per basic block, terminating exits, compiled
eagerly), not from Cranelift's codegen. This experiment tests that
diagnosis directly by going to the opposite extreme: translate the **entire
guest program into a single Cranelift function**, with all 32 integer
registers held as SSA `Variable`s, so Cranelift's optimizer and register
allocator see the whole CFG and keep guest registers in host registers
across the loop.

It is a **lab**, not a shipped path: `lab/cranelift-aot/` (excluded from the
workspace). It answers one question — *what is Cranelift's codegen ceiling
for risky when the compilation unit is wide?* — and is honest about what it
does **not** do (see "Scope & limits").

## Method

- Two freestanding RV64GC kernels (`lab/cranelift-aot/kernels/`), hand-written
  so the whole program is translatable (no libc, no data segment, exit via
  `ecall`):
  - **mix** — a multiply/xorshift **recurrence**, register-only hot loop
    (each iteration depends on the last, so there is no ILP to hide latency:
    a fair scalar-codegen test). 1.2 B retired instructions.
  - **memsum** — fills a 32 KiB stack buffer, then sums it 50 000×: a
    load-bound hot loop (`ld`+`add`). 1.02 B retired instructions.
- The AOT translator (`src/aot.rs`) reuses risky's own decoder
  (`risky_core::decode`, RVC-aware), recovers the CFG (leaders + block
  cutting), and emits **one** Cranelift function via `FunctionBuilder`
  (`opt_level="speed"`). Two backends:
  - **jit** — `cranelift-jit`, finalized in-process to a callable pointer.
  - **object** — `cranelift-object`, emit a native `.o`, link with `cc
    -shared` to a `.so`, `dlopen` and call (the persistent-artifact path,
    the shape libriscv-BT uses).
- Baseline (`src/baseline.rs`) runs the **same ELF** under risky's
  reference, fast, and JIT engines. Medians of 3 pinned-core samples
  (`taskset -c 2`) after one warm-up; raw data in
  `docs/bench/data/m24-cranelift-aot-2026-07-23.txt`.
- **Correctness:** every engine — risky ref/fast/jit and both AOT backends —
  produced the **identical** final `a0` on each kernel
  (`6767751614183343108` for mix, `419328000000` for memsum). The AOT
  retired count is +1 vs risky (it counts the terminating `ecall`; risky
  exits on it) — cosmetic, no MIPS effect.

## Results — median emulated throughput (MIPS)

Higher is better. `AOT vs jit` is the AOT-jit path over risky's per-block JIT.

| kernel | ref | fast | risky **jit** | **AOT jit** | AOT object | AOT vs jit |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| mix (register recurrence) | 70.3 | 168.1 | 1045.0 | **4531.4** | 4421.4 | **4.34×** |
| memsum (load-bound) | 64.6 | 166.0 | 1730.2 | **7574.0** | 5568.1 | **4.38×** |

Wall time, for feel (mix, 1.2 B instrs): **17.1 s (ref) → 1.15 s (risky jit)
→ 0.26 s (AOT)**.

## Compile cost & artifact

| kernel | AOT codegen | object size | link (`cc`) |
| --- | ---: | ---: | ---: |
| mix | 0.53 ms | 1296 B | 9.0 ms |
| memsum | 0.64 ms | 1368 B | 9.0 ms |

At this scale compile cost is negligible: translating + optimizing +
emitting the whole program is sub-millisecond, and the native object is
~1.3 KB. (These kernels are tiny — a few basic blocks — so this measures the
*rate*, not a big-binary translate time; see limits.)

## Reading it

- **Whole-program Cranelift AOT is ~4.3–4.4× faster than risky's per-block
  JIT** on the same guest — and that is against risky's JIT *at its best*.
  These micro-kernels are the JIT's ideal case (a tiny, fully block-linked
  hot loop with no cold code), so it reaches 1045–1730 MIPS here, far above
  its ~324 MIPS on CPython. Cranelift still clears it by 4×.
- **This is the same Cranelift that lost as a per-block tier.** The only
  thing that changed is the compilation unit. With the whole function in
  one CLIF function and registers as SSA `Variable`s, the register allocator
  keeps the accumulator, index, and pointer in host registers across the
  entire loop instead of reloading them from the `Cpu64` struct at every
  block boundary — which is exactly the win the per-block tier structurally
  cannot get. **The earlier loss was integration, not codegen.** Confirmed.
- **The JIT-finalized path is the fair codegen number.** The object path
  runs the identical machine code but measured somewhat slower on memsum
  (5568 vs 7574 MIPS); it is reported for the artifact/link story, not as
  the codegen ceiling. The in-process AOT-jit figure is the ceiling.
- **Compile speed is the deployment contrast with libriscv-BT.** libriscv's
  binary translator took **653 s** (GCC compiling emitted C) to translate
  the 24 MiB CPython (`m25-cpython-bench.md`). Cranelift is architecturally a
  *fast* compiler — the same engine wasmtime ships — so a Cranelift AOT tier
  would translate in a fraction of that, and in-process (no C toolchain, no
  `dlopen`). This experiment does not translate a CPython-sized binary, so it
  puts **no number** on a CPython AOT translate time; it only shows the
  per-unit cost is tiny.

## Scope & limits (what this is NOT)

This measures a **codegen ceiling on translatable compute**, not a
deployable CPython AOT. The lab deliberately sidesteps everything that makes
whole-program AOT of a real binary hard:

- **Only static control flow.** The kernels are single functions with
  branch/jump targets known at translate time. No `jalr`/returns, no
  indirect calls, no computed jumps — so no runtime PC→function dispatch and
  no code discovery over a stripped, indirect-heavy binary. (Real CPython is
  dominated by an indirect-threaded bytecode loop.)
- **Trusted flat memory, no bounds checks.** Loads/stores are
  `ram_base + addr` with `MemFlags::trusted()`. A real sandboxed AOT needs
  the guarded memory model (the arena/CoW path the shipped JIT already has).
- **No FP, no atomics, no syscalls beyond exit.** CPython uses all three.
- **Tiny binaries.** Compile-cost and artifact-size numbers are per-unit
  rates, not a projection to a 24 MiB program.

Closing all of that is essentially building a full sandboxed binary
translator — the multi-year artifact libriscv *is*. The honest takeaway is
narrow and real: **when Cranelift is given a wide compilation unit, its
output is ~4× risky's per-block JIT.** That is the empirical case for the
next rung — a **whole-function / hot-trace Cranelift tier** (design-space
item 3), promoted on hot regions with the guarded memory model — rather than
the per-block blanket tier that M24 shipped as an experiment.

## Reproduce

```sh
lab/cranelift-aot/kernels/build.sh          # assemble the RV64 kernels
cd lab/cranelift-aot
cargo build --release
./target/release/aot kernels/mix.elf              # AOT jit
./target/release/aot kernels/mix.elf --object     # AOT object (.o → .so)
./target/release/baseline jit kernels/mix.elf     # risky, same ELF
RUNS=3 sh bench.sh > data.txt && python3 summarize.py data.txt
```
