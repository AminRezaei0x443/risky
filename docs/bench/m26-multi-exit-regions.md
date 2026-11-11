# M26.4 — profile-guided multi-exit Cranelift regions

Captured 2026-07-25 on Linux x86_64. This milestone replaces the M24.5
one-path trace experiment with a cyclic **multi-exit region**:

- the existing safepoint sampler nominates a hot region head without adding a
  counter to every native edge;
- 16 complete head-to-head iterations are interpreted and merged;
- both observed conditional successors and every observed indirect target stay
  inside one Cranelift function;
- all 32 guest integer registers are SSA variables across the whole graph;
- only edges leaving the region flush architectural state and return to
  Runtime;
- merged graphs are rejected if they contain a cycle that bypasses the
  fuel-checked region head.

The tier is experimental and opt-in with `RISKY_REGION=1`.

## Why this is different from the linear trace

The M24.5 trace compiler emitted one recorded successor per branch. CPython's
bytecode interpreter changes branch direction frequently, so the generated
guards thrashed and `sum(range(2M))` fell to 0.38x baseline speed.

M26.4 retains the small hot subgraph instead. The winning CPython region has
46 guest basic blocks, a maximum 234-instruction head-to-head path, and 66,733
bytes of native code. It enters only 31 times because each entry executes a
large iteration budget inside the region.

## Promotion and profitability policy

Naively incrementing a Rust `HashMap` counter at every runtime dispatch caused
7,271 formation attempts on CPython startup. The final policy uses the M26.3
edge sample already published at the baseline JIT's 4,096-link safepoint:

- promote after 8 samples naming the same target;
- record 16 complete iterations;
- require a maximum in-region path of at least 128 guest instructions;
- disable a region after two consecutive low-value guard exits;
- when no sample is new and no region is installed, an inlined fast check
  bypasses the region engine completely.

On `sum(range(2M))` this reduces formation to one profitable region plus a
small number of rejected candidates. Recording and Cranelift compilation cost
about 26 ms in a roughly 1 second run.

## CPython 3.12.3 results

Static RV64 CPython 3.12.3, identical guest output and retired instruction
counts. The same `--features cranelift` binary is used for both columns;
`RISKY_CLIF_MIN_INSTRS=999999` disables the unrelated blanket per-block
Cranelift experiment. Runs are pinned to CPU 2. Eight paired samples alternate
plain/region order. Speedup is the median of each sample's paired ratio, which
is more robust than a ratio of medians under host noise.

| workload | plain JIT median | region median | paired speedup | outcome |
|---|---:|---:|---:|---|
| startup (`pass`) | 693.1 ms | 690.7 ms | **1.005x** | no region |
| `sum(range(2_000_000))` | 1302.6 ms | 951.9 ms | **1.371x** | one profitable region |
| recursive `fib(28)` | 1583.4 ms | 1692.0 ms | **0.936x** | no region; noisy |
| `sort(100_000)` | 1211.3 ms | 1224.3 ms | **0.984x** | small candidates rejected |
| string hash | 2252.8 ms | 2232.0 ms | **1.012x** | no region |

The paired `sum` range was 1.11x–1.53x. The recursive result had one large
region-mode outlier and no installed region; a separate 20-run threshold
experiment put the chosen threshold-8 median at 1588.7 ms versus 1608.1 ms
plain. The defensible conclusion is therefore **no reliable recursive-Python
change**, not a 6.4% regression. The report keeps the raw paired result visible
instead of replacing it with the more favorable follow-up.

## Other language runtimes

Five paired samples on two allocation/loop-heavy workloads found no stable
region to install. Fixed-size sampler overhead is small relative to run noise:

| workload | plain median | region median | paired ratio |
|---|---:|---:|---:|
| MicroPython loop sum | 939.2 ms | 954.7 ms | 0.971x |
| QuickJS object churn | 3562.5 ms | 3470.8 ms | 1.068x |

The opposite signs are a warning not to claim a language-wide change from
these short runs. They support the narrower result: when no wide region is
installed, the opt-in sampler stays close to baseline; the repeatable gain is
the CPython summation region.

## Correctness evidence

- `risky-jit/tests/trace_diff.rs` constructs an alternating two-arm loop and
  proves both paths remain native with exact register/memory/`instret` results.
- `risky-runtime/tests/region_limits.rs` seeds a real sampled edge, forms the
  region through Runtime, executes both alternating arms without branch exits,
  and stops at an exact 200,003-instruction limit.
- The existing differential, JIT end-to-end, upstream RISC-V, default
  workspace, clippy, rustdoc, and AArch64 cross-check gates are rerun before
  sign-off.

Final sign-off: full release workspace **0 failures**; Cranelift trace/region
tests 4/4; Runtime region/trace limits, differential, JIT e2e, and upstream
corpus 32/32; clippy with `-D warnings`; default and Cranelift rustdoc with
`-D warnings`; AArch64 workspace cross-check. The host initially lacked its
AArch64 C cross compiler (needed by `sha2-asm`); `gcc-aarch64-linux-gnu` was
installed and the unchanged check then passed.

## Insights

1. **A region, not a trace, is the smallest useful optimizing unit for an
   interpreter loop.** Keeping both common paths converts CPython from the
   linear trace's 0.38x result to 1.34x.
2. **Sampling placement matters as much as code generation.** Reusing a
   safepoint that already returns to Rust makes profiling nearly free; a
   per-dispatch counter erased much of the gain.
3. **Profitability is workload-specific.** Recursive Python and sorting do not
   contain the same stable, wide loop. Rejecting their small regions is better
   than compiling them.
4. **This does not replace the baseline JIT.** The baseline remains the
   startup/cold-code tier and supplies the edge profile. Cranelift is useful
   only after a hot region has enough width to amortize compilation and
   boundary costs.

Raw samples: `docs/bench/data/m26-region-cpython-2026-07-25.txt` and
`docs/bench/data/m26-region-languages-2026-07-25.txt`.
