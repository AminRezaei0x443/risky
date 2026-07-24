# M24.6 — independent Cranelift/trace verification

Date: 2026-07-24  
Branch: `codex/verify-cranelift-results`  
Base: `851556c` (`M24.5` trace JIT)  
Host: Intel Xeon E-2176G, Linux x86_64, 6 cores / 12 threads  
Toolchain: rustc 1.97.1, Cranelift 0.116.1  
Benchmark affinity: logical CPU 2, no concurrent benchmark jobs

## Executive verdict

### Yes: the central code-generation result is real

- risky's stack-slot x86_64 emitter is a strong low-latency baseline tier.
- Cranelift performs badly when invoked eagerly for isolated basic blocks.
- Cranelift performs very well when it sees a wide region and can keep guest
  registers in SSA across loop iterations.
- A stable linear trace can transfer much of the whole-program AOT gain into
  a live runtime. Fresh results reproduce large wins on `callloop` and `mix`.

### No: the original CPython conclusion was too final

The M24.5 data proved that the implemented *single-path trace policy* was bad
for the benchmarked CPython. It did not prove that CPython cannot benefit from
Cranelift, nor that only a PyPy-scale meta-tracer can help.

The old comparison neglected several material effects:

1. The "trace" CPython number also enabled blanket per-block Cranelift. It was
   not a trace-only measurement.
2. Trace candidate counting used a `HashMap` lookup/update at every JIT
   dispatch. Merely enabling profiling costs 3–14% here, with zero traces.
3. Every hot PC was attempted once, including unsuitable PCs; successful but
   low-value traces remained installed forever.
4. Recording and trace execution were not bounded by remaining instruction
   fuel. This was a correctness issue for limit/gas users.
5. The CPython guest was built with `-Os` and without computed-goto dispatch.
   That is useful as a compatibility fixture, but it is not representative of
   a normal optimized CPython interpreter.
6. The whole-program AOT ceiling used trusted flat memory without sandbox
   bounds, permissions, or CoW checks. Its raw memory-workload speedups were
   optimistic.

This verification fixes or measures each of those items.

## Artifact correction: representative CPython

`elfs/cpython/build.sh` now produces a clean-worktree-reproducible, static
RV64 CPython 3.12.3 with:

- `-O3`;
- `--with-computed-gotos`;
- a two-stage configure so `Modules/Setup.local` actually affects the generated
  Makefile;
- only the minimal always-static core modules; and
- `make python`, avoiding the host-only shared-extension audit.

Artifact SHA-256:

```
29a9114c33b55d11f3e605a0c8054a0791e2dcaa91f9d765eb2853f87de4a682
```

### Real blocker found and fixed

The first computed-goto build failed identically in ref/fast/JIT:

```
LoadFault { pc: 0x60f22, addr: 0 }
```

This was not a Cranelift or RVC decoder bug. CPython's `getpath_isfile` placed
an RV64 `struct stat` at `sp+8`, with a saved `s2` at `sp+144`. risky zeroed
144 bytes for `fstat/newfstatat`, using the host x86_64 struct size. Linux's
asm-generic RV64 `struct stat` is 128 bytes, so risky overwrote the saved
register. The later null load was only the symptom.

The serializer now writes exactly 128 bytes, with a sentinel regression test
at offset 128. The representative build completes `print(42)` in all three
engines with identical retired counts:

```
ref  : 62,132,817 instructions, exit 0
fast : 62,132,817 instructions, exit 0
jit  : 62,132,817 instructions, exit 0
```

This is an important positive result: the apparent "computed-goto/CPython
blocker" was a narrow syscall ABI defect and is resolved.

## CPython matrix: separating the costs

Median MIPS, `n=3`, pinned to CPU 2. Every sample exited 0 and produced the
expected output.

Configurations:

- **plain** — shipped stack-slot JIT, no Cranelift feature;
- **perblock32** — per-block Cranelift only, minimum 32 guest instructions;
- **profile only** — trace candidate accounting enabled, threshold unreachable,
  no Cranelift compilation;
- **legacy trace only** — M24.5 permanent single-path traces, per-block
  Cranelift disabled;
- **adaptive4** — bounded recording (`max_blocks=4`), low-value deopt enabled,
  per-block Cranelift disabled;
- **published-like** — legacy trace plus blanket per-block Cranelift, recreating
  the earlier combined methodology.

| workload | plain | perblock32 | profile only | legacy trace only | adaptive4 | published-like |
|---|---:|---:|---:|---:|---:|---:|
| startup / `print(42)` | **89.5** | 82.0 (0.92×) | 86.6 (0.97×) | 29.5 (0.33×) | 84.5 (0.94×) | 17.5 (0.20×) |
| `sum(range(2M))` | **348.1** | 335.5 (0.96×) | 309.5 (0.89×) | 222.6 (0.64×) | 303.3 (0.87×) | 138.1 (0.40×) |
| sort 100k integers | **215.4** | 193.6 (0.90×) | 185.4 (0.86×) | 97.7 (0.45×) | 190.5 (0.88×) | 64.2 (0.30×) |

### What the counters say

One representative `sum(range(2M))` legacy-trace sample:

- 276 recording attempts, 118 installed, 158 failed;
- 402,162 trace entries;
- 399,961 low-value exits (99.45%);
- 256,349 branch exits and 145,783 indirect exits;
- 6,954 recorded blocks / 31,267 guest instructions compiled;
- 3.49 MiB native code emitted;
- 1.42 seconds spent recording/compiling in a 2.36-second run.

The matching published-like sample additionally compiled 3,314 of 4,356
per-block candidates. It fell from 224.5 MIPS (trace only) to 139.9 MIPS.
Therefore the old ~0.38–0.40× result is real for that configuration, but it is
the sum of two independently losing policies.

The adaptive four-block policy avoids the compilation explosion: only two
traces installed and compile time fell to about 4 ms. It still loses 6–13%,
mostly because every dispatch pays generic `HashMap` profiling/bookkeeping.
That overhead is an implementation choice, not a Cranelift ceiling.

## Trace correctness and observability changes

The experimental trace tier now has:

- a runtime iteration allowance passed into generated code;
- allowance capped by both `RISKY_TRACE_ITER_BUDGET` and remaining instruction
  fuel;
- an exact single-step tail when fewer than one trace iteration remains;
- bounded recording via `RISKY_TRACE_RECORD_BUDGET`;
- configurable maximum blocks via `RISKY_TRACE_MAX_BLOCKS`;
- distinct branch-guard and indirect-target exit codes;
- counters for attempts, failures, installs, entries, exit reasons, retired
  instructions, compile time, guest scope, and native bytes;
- adaptive disabling after repeated low-value exits
  (`RISKY_TRACE_DEOPT_AFTER`, zero restores legacy behavior).

The exact-fuel regression uses a 66-instruction indirect loop and a
non-divisible limit of 100,003. It now stops at exactly 100,003 instructions.
An alternating-path case exercises low-value exits and adaptive disabling.

These changes make the feature safer to experiment with; they do not make the
current CPython trace selector profitable.

### Sparse backend isolation bug

The full `cranelift` feature suite found a second correctness defect:
`SparsePages` could enter `compile_direct_cranelift`, whose generated memory
accesses assume the `ContigArena` struct layout. The sparse musl-hello test
segfaulted in the host process. The direct tier is now restricted to
`BackendKind::ContigArena`; SparsePages retains its backend-specific helper
emitter. The isolated eight-test sparse suite, including musl hello and shared
cache reuse, passes with the `cranelift` feature enabled.

## Stable-loop and real-computation reproduction

Fresh `n=5` medians confirmed the earlier qualitative result. All final
register/output values matched the risky JIT.

| workload | risky JIT | trace JIT | trace / risky | Cranelift AOT | AOT / risky |
|---|---:|---:|---:|---:|---:|
| call in hot loop | 632 | 5,349 | **8.47×** | 7,553 | **11.96×** |
| dependent mix loop | 1,060 | 3,807 | **3.59×** | 4,526 | **4.27×** |
| matrix multiply | 1,595 | 1,545 | 0.97× | 2,455 | **1.54×** |
| FNV-style hash | 1,713 | 2,013 | **1.18×** | 5,150 | **3.01×** |
| memory sum | 1,807 | 1,806 | 1.00× | 7,479 | **4.14×** |

The trace win is real but shape-dependent. `callloop` and `mix` are excellent
regions. Matrix multiply and memory sum show that recording a loop is not
sufficient by itself; the region must eliminate meaningful dispatch/register
traffic or unlock useful optimization.

## AOT sandbox-cost correction

The AOT lab now has `--guarded`, which performs a non-wrapping flat-RAM bounds
check before every guest memory access. This is still not production sandbox
equivalence: it lacks per-page permissions, CoW behavior, helper slow paths,
and precise guest faults. It does isolate the largest omitted cost.

Median MIPS, `n=5`, interleaved:

| workload | unguarded AOT | bounds-guarded AOT | guarded / unguarded |
|---|---:|---:|---:|
| callloop | 7,538 | 8,889 | 1.18× |
| hash | 5,312 | 3,756 | **0.71×** |
| matrix multiply | 2,493 | 2,735 | 1.10× |
| mix | 4,530 | 4,531 | 1.00× |
| memory sum | 7,521 | 5,542 | **0.74×** |

The >1.0 rows have little/no hot guest memory and reflect code-layout/noise;
they are not evidence that checks are free. The memory-intensive hash and sum
show a 26–29% cost. Even after that correction, wide-region Cranelift remains
materially ahead of risky's per-block JIT on those lab workloads, but the
published unguarded factors must be described as upper bounds.

## Have we hit a CPython blocker?

### Yes, for the current single-linear-trace implementation

CPython's optimized evaluator has adaptive, data-dependent control flow and
indirect dispatch. One recorded path is rarely reusable: 99%+ of trace entries
in the legacy configuration exited before eight useful iterations. Eagerly
forming hundreds of those traces is decisively unprofitable.

### No, not a fundamental Cranelift or CPython blocker

The following alternatives remain untested and are substantially smaller than
"build PyPy":

1. **Near-zero-cost profiling.** Put saturating counters in predecode/JIT cache
   slots or sample every Nth dispatch; remove `HashMap` work from every block.
2. **Benefit-driven admission.** Record only PCs with high retired-time or
   dispatch cost, not every PC that crosses a raw hit count.
3. **Compile budget and eviction.** Bound native bytes and compile milliseconds
   per runtime; evict candidates whose measured saved time does not amortize
   compile cost.
4. **Multi-exit regions / trace trees.** Keep common branch alternatives in one
   Cranelift CFG instead of treating every divergence as deoptimization.
5. **Static function regions.** Recover and compile selected hot ELF functions
   (especially the evaluator and helpers) with guarded side exits. This is
   closer to the successful AOT experiment than linear tracing is.
6. **OSR into loop regions.** Enter at a proven loop header with explicit live
   register mapping and return to linked tier-1 code on uncommon exits.
7. **Dynamic coverage metrics.** Report retired instructions and time inside
   each tier; unique compiled-block percentage is not execution coverage.

The most defensible next experiment is a small multi-exit region compiler for
one measured hot CPython function, preceded by cheap sampling. It should have
an explicit acceptance gate:

- disabled feature overhead below 1%;
- profiling-only overhead below 2%;
- compile budget below 50 ms and 1 MiB for the workload;
- no candidate installed without measured amortization;
- exact instruction fuel in all exits; and
- speedup on at least two CPython workloads, not a synthetic loop alone.

If that experiment cannot beat the baseline, risky should retain the current
stack-slot JIT for dynamic workloads and limit Cranelift to explicit AOT/static
region compilation.

## Reproduction evidence

- CPython raw matrix:
  `docs/bench/data/m24-cranelift-verification-cpython-2026-07-24.txt`
- stable-loop/real-compute raw matrix:
  `docs/bench/data/m24-cranelift-verification-compute-2026-07-24.txt`
- guarded AOT raw matrix:
  `docs/bench/data/m24-cranelift-verification-aot-guarded-2026-07-24.txt`

All measurements report guest-retired instructions and wall-clock execution
time. Cranelift AOT MIPS excludes code-generation time and is therefore a
steady-state ceiling; trace-JIT MIPS includes recording and compilation in the
same process run.
