# Pushing Cranelift as far as it goes — measured (2026-07-23)

> **Verification update (2026-07-24):** the per-block result reproduces on a
> clean `-O3` computed-goto CPython build. The follow-up also separates
> per-block, profiling-only, trace-only, and combined costs, and corrects the
> AOT memory-sandbox comparison. See
> [`m24-cranelift-verification.md`](m24-cranelift-verification.md).

Goal: take the Cranelift tier from the M24 experiment (per-block, terminating,
ALU-only — *slower* than risky's own JIT on CPython) and push it with every
technique that could help, measuring each on a **real workload** (real
CPython, and real computations — never a toy). This is the honest map of
what each technique bought.

Three things were built and validated; then measured on CPython and on real
compute. Headline up front:

| technique | mechanism proven? | CPython | real compute |
| --- | --- | --- | --- |
| **Linked exits** (Cranelift blocks tail-chain, no per-block dispatch round-trip) | ✅ 1.8× on a self-looping block | no gain | (folded into JIT) |
| **Guest memory in Cranelift** (loads/stores + precise mid-block fault-bail) | ✅ 151/151 conformance tests | coverage 45%→92% | enables it |
| **Whole-program AOT** (one Cranelift function, regs in SSA across the loop) | ✅ | n/a (needs FP/syscalls) | **1.6–4.4×** |

**The decisive CPython result:** even with linked exits *and* full memory
coverage (92% of blocks now Cranelift-compiled), per-block Cranelift **does
not beat risky's stack-slot JIT on CPython** — best case 0.96× at a high size
threshold, worse below. CPython's hot path is *many tiny basic blocks* joined
by *indirect dispatch* (the bytecode loop), so the per-block boundary cost —
reloading/spilling guest registers through the `Cpu64` struct at every block
edge — dominates, and better in-block codegen can't recover it. The win only
materialises when the compilation unit spans the loop (AOT: up to 4.4×).

## What was built

All behind the off-by-default `cranelift` feature; the default build pulls
zero Cranelift deps.

1. **Linked-exit wrapper** (`x86_64::wrap_linked_body`). A Cranelift body now
   returns an *exit index* (0 = jump/fall-through, 1 = branch-taken, 2 =
   bail); the wrapper routes 0/1 through risky's standard budget-checked
   linked-exit shell — so hot Cranelift blocks **tail-jump straight into their
   successor's code** instead of returning to the dispatch loop each block,
   exactly like the native backend.
2. **Guest memory** (`cranelift_backend::compile_direct_cranelift`). A new
   translation path straight from decoded instructions (not the memory-blind
   IR) emits inline `ContigArena` fast-window checks for every load/store. On
   a window hit the access is inline; on a miss it flushes *precise*
   architectural state — only the registers dirtied so far, the faulting pc,
   and the partial `instret` — and returns exit code 2, so the runtime
   resumes in the interpreter for that one access (`STOP_UNSUPPORTED`
   semantics). This is the piece the shipped tier was missing: it can now
   compile CPython's load/store-heavy interpreter core, not just the 45% of
   ALU-only blocks.
3. **Size gate** (`RISKY_CLIF_MIN_INSTRS`, default 8). Only blocks with ≥ N
   guest instructions route through Cranelift; tiny blocks can't amortise the
   wrapper + boundary reload/spill.

**Correctness:** the full workspace suite — including the differential
harness (ref = fast = jit, whole corpus) and the upstream RISC-V conformance
groups × 3 engines — passes with the memory-capable Cranelift path forced on
**every** block (`RISKY_CLIF_MIN_INSTRS=1`): **151 tests, 0 failures**. The
mid-block fault-bail preserves exact architectural state.

## CPython — the hard target (real workload)

`fib(28)` and `sum(range(2M))`, static RV64 CPython 3.12.3, medians of 3
pinned-core samples (MIPS; higher is better):

| workload | plain JIT | clif (min=32) | clif (min=16) |
| --- | ---: | ---: | ---: |
| `fib(28)` | **335.7** | 322.4 (0.96×) | 285.4 (0.85×) |
| `sum(range(2M))` | **346.5** | 334.2 (0.96×) | 268.8 (0.78×) |

Coverage vs throughput on `fib(28)`, sweeping the size gate:

| min instrs | clif coverage | MIPS |
| ---: | ---: | ---: |
| 1 | **92.3%** | 108 |
| 8 | 75.1% | 207 |
| 16 | 84.1% | 252 |
| 32 | 88.5% | 325 |
| plain | — | 331 |

Reading it: the more blocks Cranelift takes, the *slower* it runs. Every
Cranelift block reloads the guest registers it uses from `Cpu64` on entry and
spills the dirty ones on exit — the same memory traffic the stack-slot
backend has, but the stack-slot backend's blocks are cheaper to enter/leave
(no wrapper call, no reload of a fresh SSA world). At the largest threshold
only the few chunky blocks route through Cranelift and it *approaches*
parity, but it never overtakes. Full memory coverage did not change the
verdict; it just made it measurable.

**Why CPython specifically is immune to a per-block optimising tier:** its
interpreter is an indirect-threaded `switch`/computed-goto loop. One bytecode
is a handful of tiny blocks, and control leaves each block almost immediately
— often through an indirect jump the block-linker can't even chain. There is
almost no *straight-line region* long enough for an optimiser to work over.
The only way to give Cranelift something to optimise is to widen the unit
past the block, which for CPython means tracing through the indirect dispatch
— a real tracing JIT, out of scope here.

## The linked-exit mechanism does work (real compute)

Where blocks *are* chunky and *do* self-loop, linked Cranelift wins cleanly.
A register-dense recurrence kernel whose hot block branches to itself, run
through risky's runtime JIT with the linked Cranelift tier:

| kernel | plain JIT | linked clif | speedup |
| --- | ---: | ---: | ---: |
| `mix` (self-looping recurrence) | 1058 MIPS | **1899 MIPS** | **1.80×** |

So the linked-exit machinery is not the problem — it delivers 1.8× the moment
the code has a hot block big enough to matter and an exit the linker can
chain. CPython simply has neither.

## Whole-program AOT — the regime where Cranelift wins (real compute)

The ceiling technique (item 5): translate the entire guest into **one**
Cranelift function with all 32 registers as SSA `Variable`s, so registers
stay in host registers across the whole loop. Extended this session to real
multi-function C binaries (segment loading + `jal`/`jalr` PC-dispatch via a
`br_table` over block leaders). Real computations, medians of 3 pinned-core
samples:

| workload | ref | fast | risky JIT | **AOT (jit)** | AOT vs JIT |
| --- | ---: | ---: | ---: | ---: | ---: |
| `hash` — FNV-1a over 256 KiB ×2500, via a `noinline` call | 62 | 159 | 1668 | **5333** | **3.20×** |
| `matmul` — 128³ integer matmul ×40, via a call | 57 | 146 | 1577 | **2474** | **1.57×** |
| `mix` — register recurrence (prior report) | 70 | 168 | 1045 | 4531 | 4.34× |
| `memsum` — load-bound sum (prior report) | 65 | 166 | 1730 | 7574 | 4.38× |

(`hash`/`matmul` exercise the new `jal`/`jalr` path — real function calls and
returns — with `.bss`/`.rodata` loaded into guest RAM. Every AOT result was
verified against risky's own engines: identical final `a0`.)

## The synthesis

Cranelift's benefit to risky is a function of **compilation-unit width**, and
the data now pins the curve end to end:

- **Per basic block** (even linked, even with full memory coverage): parity-
  to-loss on CPython (0.85–0.96×); ~1.8× only when a hot block is chunky and
  self-loops. The boundary reload/spill is the floor.
- **Whole program** (AOT, registers in SSA across the loop): **1.6–4.4×** on
  real computations.

So "how much faster can we make it" has two honest answers. For *compute with
long straight-line hot regions*, a lot — up to ~4× via whole-region
compilation, and the AOT lab shows it end to end. For *CPython*, essentially
nothing at the per-block granularity, because its structure denies an
optimiser any region to work on; the productive path there is a
whole-**function/trace** tier (compile the hot bytecode trace through the
indirect dispatch as one Cranelift function), which is a tracing JIT and a
much larger build than a feature flag.

The machinery to get there now exists and is validated: link-capable
Cranelift blocks, guest memory with precise fault semantics, and a
whole-program translator. What remains is the region former.

## Reproduce

```sh
# CPython: plain vs memory-capable linked cranelift
CARGO_TARGET_DIR=target-clif cargo build --release -p risky-runtime \
    --example cpython_bench --features cranelift
RISKY_CLIF_MIN_INSTRS=32 ./target-clif/release/examples/cpython_bench jit '<code>'

# self-loop win + AOT real compute
cd lab/cranelift-aot && sh workloads/build.sh && cargo build --release
./target/release/aot workloads/hash.elf         # AOT
./target/release/baseline jit workloads/hash.elf # risky, same ELF
```

Raw data: `docs/bench/data/m24-cranelift-linked-cpython-2026-07-23.txt`,
`docs/bench/data/m24-cranelift-aot-real-2026-07-23.txt`.
