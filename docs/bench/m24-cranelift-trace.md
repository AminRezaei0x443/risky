# Trace JIT — bringing the AOT win to a running guest (2026-07-23)

> **Verification update (2026-07-24):** the stable-loop gains reproduce, but
> the CPython number below combined tracing with blanket per-block Cranelift,
> used a non-representative `-Os`/switch-dispatch guest, and lacked separate
> profiling/compile-cost counters. The independent rerun fixes those issues
> and narrows the conclusion: the current single-path policy loses on CPython,
> but cheaper profiling and multi-exit/static regions remain open. See
> [`m24-cranelift-verification.md`](m24-cranelift-verification.md).

The whole-program AOT lab (`m24-cranelift-aot.md`) showed the ceiling: give
Cranelift a whole loop as one function, with guest registers held in host
registers across iterations, and it runs ~4× the per-block JIT. The per-block
work (`m24-cranelift-pushed.md`) showed the floor: per basic block — even
linked, even with full memory coverage — can't beat risky's stack-slot JIT,
because the win needs a *region*, not a block. This is the piece that closes
the gap: a **trace JIT** that captures a hot loop at runtime and compiles it
as one Cranelift function.

## How it works

Opt-in via `RISKY_TRACE` (off by default; `RISKY_TRACE_THRESHOLD` sets the
hotness bar). Three parts, all validated:

1. **Record** (`runtime::tracejit`). When a pc gets hot, interpret from it
   one block at a time — capturing each block's instructions, its terminator,
   and the *direction actually taken* — until control returns to the head (a
   cyclic trace) or it aborts (unsupported instruction, syscall, not a simple
   loop, or too long). Recording is real guest progress: it executes exactly
   one iteration. Crucially it records **through indirect dispatch** (`jalr`)
   by noting the observed target — so it can trace across a function `ret` or
   a computed jump, which the per-block linker cannot.

2. **Compile** (`risky_jit::trace::compile_trace`). The recorded linear trace
   becomes ONE Cranelift function: all 32 xregs are loop-carried SSA
   `Variable`s (Cranelift inserts the phis, keeping them in host registers
   across the whole loop); each recorded branch / indirect jump is a
   **guard** (if control would leave the recorded path, side-exit with exact
   state); loads/stores are inline `ContigArena` fast-window checks whose miss
   is a precise side-exit; the back-edge is a real loop; an iteration budget
   returns to the dispatcher so limits stay checkable.

3. **Dispatch** (`runtime::run_jit`). A run-local engine (no struct changes)
   checks each pc: if a trace covers it, run it; else count hotness and, at
   the threshold, record+compile. Side exits set `cpu.pc` precisely and
   return a STOP code, so the normal dispatcher resumes seamlessly.

**Correctness:** the full workspace suite passes with tracing forced on at
threshold 2 — including the differential harness (**ref = fast = jit**, whole
corpus) and the upstream RISC-V conformance groups ×3 engines (**8 + 18 + 3
= 29 integration tests, 0 failures**), plus two dedicated trace unit tests
(an in-bounds memory-sum loop and a fast-window-miss bail, each checked
against a plain-Rust oracle for accumulator, exact `instret`, and resume pc).

## Results — median MIPS, 3 pinned-core samples (all outputs verified equal)

| workload | plain JIT | **trace JIT** | speedup |
| --- | ---: | ---: | ---: |
| `callloop` — hot loop calling a leaf (a `ret` each iter) | 557 | **5708** | **10.24×** |
| `mix` — register recurrence, self-looping block | 1033 | **4391** | **4.25×** |
| `matmul` — 128³ integer, nested loops | 1563 | **2178** | 1.39× |
| `hash` — FNV-1a over 256 KiB, nested | 1715 | **2000** | 1.17× |
| `memsum` — load-bound single-block self-loop | 1714 | 1766 | 1.03× |
| **CPython** `sum(range(2M))` | 341 | **130** | **0.38×** |
| **CPython** `fib(28)` | 341 | **133** | **0.39×** |

## Reading it

- **The trace JIT reaches the AOT ceiling at runtime.** `mix` runs at
  **4.25×** the per-block JIT — the *same* factor the standalone whole-program
  AOT lab measured (4.3×), now achieved live, without precompiling anything.
  The mechanism (registers in host registers across the loop) transfers
  exactly as predicted.
- **It wins biggest where per-block is weakest — indirect control flow.**
  `callloop` puts a function call in the hot loop, so every iteration returns
  through a `jalr` the block-linker cannot chain: the per-block JIT
  round-trips the dispatcher each `ret` (557 MIPS). The trace records *through*
  the call and return, inlining the whole caller+callee+return into one
  function, and hits **10.24×**.
- **It's neutral where per-block is already good.** `memsum` is a single
  self-looping block the linker already handles inline, so there's nothing for
  a trace to recover (1.03×). `hash`/`matmul` gain modestly on their inner
  loops.
- **CPython gets *slower* (0.38×) — the honest, decisive result.** A single
  linear trace is the wrong shape for CPython's hot path. Its bytecode loop is
  driven by an adaptive, specialising interpreter and threaded through
  data-dependent type checks, so the "hot path" is not one stable sequence:
  a recorded trace mispredicts a guard and side-exits constantly, and the
  recording cost (interpreting a candidate loop, most of which don't form a
  clean cycle) piles on top. Where `callloop` has one stable path, CPython has
  many interleaved ones.

## The synthesis, end to end

Across the whole M24 arc the curve is now fully pinned, on real workloads:

| compilation unit | CPython | real compute |
| --- | --- | --- |
| per basic block (linked, memory-capable) | 0.85–0.96× | ~1.0–1.8× |
| **hot trace (this)** | **0.38×** | **1.0–10.2×** (AOT ceiling at runtime) |
| whole-program AOT (offline) | n/a | 1.6–4.4× |

Cranelift's benefit is governed by how much *stable, straight-line* hot code
you can hand it in one unit. When that exists — a tight loop, a loop with a
call, a recurrence — the trace JIT delivers up to **10×** live. CPython
specifically defeats this implementation: its hot path is neither stable nor
straight-line, so neither the current per-block tier nor its single-path trace
policy helps. The follow-up verification shows that the stronger claim
("only PyPy-scale meta-tracing could win") was not established:
low-overhead sampling, benefit-driven admission, multi-exit regions, and
static hot-function compilation remain untested.

## Reproduce

```sh
cd lab/cranelift-aot && sh workloads/build.sh
CARGO_TARGET_DIR=target-runtime-clif cargo build --release --features risky-runtime/cranelift
B=target-runtime-clif/release/baseline
$B jit workloads/callloop.elf                              # plain per-block
RISKY_TRACE=1 RISKY_TRACE_THRESHOLD=100 $B jit workloads/callloop.elf   # trace JIT

# CPython (from repo root, cranelift build of cpython_bench)
RISKY_TRACE=1 RISKY_TRACE_THRESHOLD=1000 \
  ./target-clif/release/examples/cpython_bench jit 'print(sum(range(2000000)))'
```

Raw data: `docs/bench/data/m24-cranelift-trace-2026-07-23.txt`.
