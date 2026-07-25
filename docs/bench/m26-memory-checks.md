# M26.6 — memory-check hoisting and guarded-VM-cage experiment

Captured 2026-07-25 on Linux x86_64. This milestone asks whether the bounds
and permission probe before every Cranelift-region load/store can be removed
without weakening risky's sandbox.

The answer splits cleanly:

- **yes for statically bounded pointer loops**: version the loop with one
  entry guard and run its memory operations unchecked inside the already
  validated fast window;
- **not generally for CPython's evaluator region**: its address registers are
  rewritten throughout a 46-block cyclic graph, so the compiler has no sound
  loop-wide range proof yet;
- **a guard-page VM cage has an effectively free valid path**, but an RV64
  cage needs substantially more fault-recovery and pointer-containment
  machinery than a wasm32 cage. It remains a lab ceiling, not production
  sandbox code.

The optimization is opt-in with the rest of the experimental region tier:

```text
RISKY_REGION=1
RISKY_REGION_MEM_HOIST=1
```

## Production-safe loop versioning

### Invariant bases

If a memory base xreg is never written by any block or terminator in the
region, the compiler validates each unique `(read/write, base, offset, width)`
once at entry. The generated region then computes host addresses directly
without repeating the fast-window branch.

The entry predicate is deliberately the exact existing predicate, not a
looser min/max approximation. This preserves RV64 wrapping-address behavior.
A miss flushes the original architectural state, retires zero instructions,
parks `pc` at the region head, and returns `STOP_UNSUPPORTED` so the baseline
engine re-executes safely.

### Bounded pointer induction

Real C loops normally mutate their pointer, so invariant-base analysis alone
is insufficient. M26.6 additionally recognizes a conservative single-block
shape:

```text
load/store [p + constant]
...
p = p + positive_constant_stride
if p != invariant_end: backedge
```

It requires:

- exactly one write to `p`, a positive self-`addi`;
- no write to the end register;
- every access based on `p` to precede the increment;
- the `bne` taken edge to return to the region head.

At entry it proves:

1. `end > p`;
2. `(end - p) % stride == 0`, so the loop reaches its bound;
3. first and last effective addresses, including access width, are inside the
   same contiguous load/store fast window;
4. the effective-address interval does not wrap.

Every intermediate address is therefore in the same validated contiguous
window. The region's iteration allowance can stop early; that only executes a
safe prefix. Failed shape/range guards fall back before any guest instruction.

The persistent-region cache ABI was bumped and the hoist option is part of its
SHA-256 key, so checked and hoisted native blobs cannot be confused.

## Correctness evidence

`trace_diff.rs` adds four focused properties:

- invariant-base checked and hoisted regions produce identical xregs, pc,
  `instret`, and exit code;
- an invalid invariant address exits before retirement;
- a bounded pointer sum matches the checked region over 512 iterations;
- a misaligned trip distance or final address outside the window is rejected
  before retirement.

The wider feature suite was then run with
`RISKY_REGION_MEM_HOIST=1`, exercising region formation, exact fuel,
interpreter fallback, persistent cold/warm/corruption recovery, background
handoff, differential engines, real CPython, and upstream ISA fixtures.
It passed 201 tests with the feature enabled; the default release workspace
passed 305 tests. Default and Cranelift clippy pass with `-D warnings`,
default and Cranelift rustdoc pass with `-D warnings`, the AOT lab is
clippy-clean, and the complete workspace cross-checks for
`aarch64-unknown-linux-gnu`.

## Paired real-workload measurements

Eight samples per mode, execution pinned to CPU 2, alternating mode order.
The same release binaries and guest inputs are used; only
`RISKY_REGION_MEM_HOIST` changes. Per-block Cranelift is disabled so the
comparison isolates the region compiler.

| workload | checked median | hoisted median | paired speedup | eligible static accesses |
|---|---:|---:|---:|---:|
| CPython 3.12 `sum(range(2M))` | 951.9 ms | 955.9 ms | **0.998x** | 0 |
| C FNV/hash pipeline | 407.7 ms | **272.7 ms** | **1.494x** | 2 |
| C blocked integer matmul | 392.9 ms | 388.8 ms | 1.015x | 4 |

All outputs and retired-instruction counts are identical. CVs were 0.8% /
2.1% for CPython, 1.0% / 7.1% for hash (one hoisted host outlier; paired
median retained), and 2.3% / 1.0% for matmul.

### Why hash wins and matmul barely moves

Hash contains exactly the canonical shape twice:

- a fill loop stores a word through `p`, increments `p` by 4, and compares it
  with an invariant end pointer;
- the hash loop loads a word through `p` with the same induction.

Those two regions retire 768,651,740 of 819,905,387 guest instructions
(93.75%). Removing two static checks therefore removes a dynamic check from
almost the entire workload.

Matmul reports four eligible accesses, but its installed regions retire only
4,943,097 of 592,913,095 instructions (0.83%). Even perfect region memory
code cannot materially accelerate the other 99.17%; the observed 1.5% is at
the noise/Amdahl boundary and is not presented as a stable win.

### Why CPython is unchanged

The profitable CPython region contains 86 static memory instructions. Every
base used by those instructions is also rewritten somewhere in the 46-block
cycle. Neither invariant-base nor the deliberately narrow counted-pointer
proof applies, so **zero checks are removed**. The 0.998x paired result is the
desired outcome: no speculative optimization and no regression beyond noise.

This points to the next compiler problem precisely: a CFG-wide affine/range
analysis over multi-block phis, not a broader unsound heuristic.

## Guarded VM cage experiment

The AOT lab now offers `--cage`: Linux `mmap` reserves a 64 MiB RW payload
with 64 KiB `PROT_NONE` guard ranges on both sides, and the translated guest
uses direct unchecked host loads/stores. Unit tests prove that the payload is
writable and the first byte after it terminates a child with `SIGSEGV`.

Eight paired samples:

| workload | unchecked AOT | software bounds guard | VM cage | cage / unchecked |
|---|---:|---:|---:|---:|
| hash | 154.2 ms | 180.4 ms | 154.8 ms | **1.001x** |
| matmul | 240.9 ms | 174.3 ms* | 239.2 ms | **1.008x** |

\* The counterintuitive guarded matmul improvement is repeatable in this tiny
whole-program artifact and appears to be code-layout/register-allocation
perturbation; it is not evidence that checks are free. Hash, where the memory
probe is on the dominant loop, shows a 14.9% throughput cost.

The cage confirms the attractive ceiling: valid memory traffic pays no
software check. It is **not a production result** for three reasons:

1. RV64 pointers span 64 bits. Unlike wasm32, no practical finite reservation
   catches every arbitrary address; a far pointer can jump over a small guard.
2. Returning a precise risky trap from `SIGSEGV` requires process-global
   signal chaining, per-thread active-runtime state, host-PC-to-guest-PC fault
   metadata, an async-signal-safe recovery stub, and reconstruction of SSA
   guest registers. The lab intentionally lets the child die instead.
3. Bounds are only one policy. Page permissions, CoW write faults, executable
   transitions, and multiple runtime instances must also be represented in
   the host VM map without weakening isolation.

That machinery would add more trusted complexity than the current explicit
check and directly conflicts with the goal of reducing JIT LOC. The pragmatic
order is therefore: extend provable range hoisting first; reconsider a
dedicated mmap-backed arena only when measurements show checks dominate
workloads that range analysis cannot cover.

## Reproduction

- Paired region matrix: `scripts/bench-m26-memory.sh`
- AOT cage matrix: `scripts/bench-m26-cage.sh`
- Raw region data:
  `docs/bench/data/m26-memory-hoist-2026-07-25.txt`
- Raw cage data: `docs/bench/data/m26-vm-cage-2026-07-25.txt`
