# M26.2 — cross-block register-resident native ABI

Captured 2026-07-25 on the same Linux x86_64 host and pinned CPU 2 used for
M26.1. This milestone asks whether risky's direct emitter should keep a
selected guest register set in callee-saved host registers across linked
native blocks.

## Implementation

The experimental ABI maps the six hottest integer registers in a static
CPython 3.12 disassembly:

| guest | host |
|---|---|
| `x2` / `sp` | `rbx` |
| `x8` / `s0` | `rbp` |
| `x10` / `a0` | `r12` |
| `x11` / `a1` | `r13` |
| `x14` / `a4` | `r14` |
| `x15` / `a5` | `r15` |

A resident block has two entries:

- canonical SysV entry: save the host's callee-saved registers and load the
  six guest values;
- linked entry: reuse the predecessor's frame and live guest registers.

Resident-to-resident direct edges target the linked entry. Helper calls spill
the resident set to `Cpu64`, call the existing helper ABI, and reload it.
Runtime exits spill the guest values and restore the host ABI.

Mixed blocks are safe by construction. Canonical and resident indirect
branches use separate 64-row inline caches, so the same guest PC cannot alias
two incompatible native entry ABIs. Direct links patch only compatible
entries. OnDisk format/ABI version 2 records the linked-entry offset.

The feature is selected with `RISKY_RESIDENT_MIN_INSTRS=N`. It is **disabled
by default** (`u32::MAX`) because the real-runtime measurements below found
no production win.

## Correctness

The following passed after the dual-cache correction:

- x86 JALR hit, collision, and legal-target-zero unit tests;
- ref/fast/JIT differential suite;
- JIT end-to-end suite;
- OnDisk cache reload and corrupt-cache fallback;
- real MicroPython and QuickJS under all engines;
- upstream RV64 I/M/A/F/D/C tests under ref/fast/JIT.

The first prototype used one IBC table for both ABIs. That accidentally
disabled M26.1's canonical inline JALR cache whenever the target was not
resident, making the initial result look much worse. Separate canonical and
resident tables fixed the design. A five-pair control then showed the disabled
M26.2 build within normal noise of the exact M26.1 commit:

| CPython `sum(range(2M))` | median wall |
|---|---:|
| M26.1 commit | 1,378.2 ms |
| M26.2, resident disabled | 1,355.1 ms |

## Threshold sweep

CPython `sum(range(2M))`, five pinned samples per threshold:

| minimum block instructions | median wall | throughput | vs disabled |
|---:|---:|---:|---:|
| disabled (`999`) | **1,364.8 ms** | **388.4 MIPS** | — |
| 64 | 1,420.5 ms | 373.2 MIPS | -3.9% |
| 32 | 1,376.8 ms | 385.1 MIPS | -0.9% |
| 24 | 1,407.1 ms | 376.8 MIPS | -3.0% |
| 16 | 1,445.6 ms | 366.7 MIPS | -5.6% |
| 8 | 1,546.8 ms | 342.7 MIPS | -11.8% |
| 4 | 1,688.7 ms | 313.9 MIPS | -19.2% |
| 2 | 1,679.3 ms | 315.7 MIPS | -18.7% |

The best active threshold is still slightly slower than the disabled control.
Lower thresholds regress monotonically as more mixed edges and helper
boundaries pay the resident ABI conversion cost.

## Other real runtimes

Five pinned samples; threshold 32 is the least-bad CPython choice:

| workload | disabled median | resident-32 median | change |
|---|---:|---:|---:|
| MicroPython loop/sum 500k | **913.6 ms** | 993.2 ms | **-8.0%** |
| QuickJS loop/sum 2M | **1,205.5 ms** | 1,229.2 ms | **-1.9%** |

Thresholds 16 and 24 did not reverse either result.

Raw observations:

- `docs/bench/data/m26-resident-cpython-thresholds-2026-07-25.txt`
- `docs/bench/data/m26-resident-real-runtimes-2026-07-25.txt`
- `docs/bench/data/m26-resident-disabled-control-2026-07-25.txt`

## Insight

This is not evidence that register residency is intrinsically useless. It is
evidence that **block-local selection is the wrong ownership boundary**.
Dynamic-language interpreters cross many small blocks, indirect targets, and
memory/syscall helpers. Saving six `Cpu64` loads is smaller than:

1. canonical↔resident transitions at mixed edges;
2. six-register spill/reload around helpers;
3. increased prologue/epilogue and code footprint;
4. reserving six x86 registers in blocks whose actual hot values differ.

A region compiler can own a whole loop and choose its resident set from
dynamic liveness, eliminating mixed boundaries. That is the correct place to
revisit this idea. The per-block ABI remains useful, tested infrastructure,
but shipping it on by default would make risky slower; M26.2 therefore rejects
that production change.

