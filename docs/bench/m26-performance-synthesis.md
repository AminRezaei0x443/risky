# M26 performance arc — synthesis and next ceiling

M26 started with a broad question: can risky become the fastest sandboxed
RV64 runtime while using Cranelift to reduce—not increase—the amount of
trusted hand-written JIT code?

Six measured stages now answer most of it.

## What moved real workloads

| stage | real-workload result | disposition |
|---|---|---|
| M26.1 x86 JALR inline cache | CPython sum **1.08x**, MicroPython fib **1.18x**, QuickJS loop **1.41x** | enabled |
| M26.2 register-resident block ABI | CPython best 0.99x; MicroPython 0.92x; QuickJS 0.98x | implemented, disabled |
| M26.3 safepoint edge profiler | 18,847 CPython samples / 102 edges at **+0.13%** | enabled only when attached |
| M26.4 multi-exit Cranelift region | CPython sum **1.371x** | experimental opt-in |
| M26.5 background/persistent regions | pinned background **1.012x**; warm cache **1.028x** vs synchronous cold | experimental opt-in |
| M26.6 loop-versioned memory | real C hash **1.494x**; CPython 0.998x (no eligible proof) | experimental opt-in |

The arc contains both positive and negative results on purpose. Blanket
per-block Cranelift and a cross-block register ABI looked attractive and lost
on real runtimes. Profile-guided wide regions and provable loop bounds won.

## The central compiler insight

**Cranelift quality was never the problem; compilation-unit width was.**

- One basic block gives Cranelift no cross-edge register allocation and pays
  expensive reload/spill boundaries. It loses to risky's tiny emitter.
- A stable whole loop lets Cranelift keep RV64 registers in SSA, retain both
  branch arms, inline indirect targets observed by the profile, and hoist
  checks. That wins 1.37x on CPython's stable evaluator subgraph and up to
  1.49x from memory loop versioning.
- A single linear trace is not enough for adaptive interpreters. CPython's
  branch behavior needs a cyclic multi-exit graph; the old trace tier measured
  0.38x on CPython.

This suggests a durable two-tier architecture:

1. risky's direct emitter remains the low-latency, full-coverage baseline;
2. Cranelift receives only profile-proven cyclic regions or precompiled
   functions large enough to amortize it.

That is closer to Winch + Cranelift than “replace the JIT with Cranelift.”

## Are we closer to “fastest runtime”?

There is no honest single fastest metric. The useful axes are:

- first-sight latency;
- warm steady-state throughput;
- sandbox fidelity and fault precision;
- guest compatibility;
- peak memory and artifact size.

risky is structurally strong on first sight: in-process lazy compilation, no
host C toolchain, and no multi-minute translation pause. libriscv's translated
CPython remains the known steady-state ceiling: about 1,257 MIPS on the prior
common workload versus risky's M26 region result around 557 MIPS, but only
after benchmark adaptations and a measured 653.7-second first translation
using roughly 4.8 GiB in host `cc1`. Stock libriscv did not complete CPython.

The gap is therefore not “make each basic block 2x faster.” M26 disproves
that route. The gap is keeping guest state in host registers over much larger
semantic units while preserving risky's fast start and sandbox.

On stable compiled loops, M26 is already close to that ceiling:

- hash with region range hoisting: roughly 3.0 GIPS;
- runtime trace/region experiments: 4–5+ GIPS on register loops;
- whole-program AOT ceiling: 1.6–4.4x over the baseline JIT.

The challenge is making more real code safely eligible.

## Did Cranelift reduce complexity?

Not yet. It reduced the need to write an optimizing register allocator and
machine-code scheduler, but the experiments temporarily increased total LOC:

- `x86_64.rs`: about 2.8 k lines;
- `cranelift_backend.rs`: about 0.7 k;
- `trace.rs` (linear trace + regions + stats): about 1.9 k;
- IR/lowering: about 1.0 k combined.

Cranelift cannot remove risky's guest decoder, syscall/fault policy, exact
fuel accounting, W^X executable memory, memory permissions, or cold baseline
compiler. Running both a per-block Cranelift backend and the direct emitter
therefore duplicates semantics and grows the trusted integration.

The LOC-reduction path is now clearer:

1. **Delete the blanket per-block Cranelift route.** It loses on every real
   runtime and duplicates the direct emitter.
2. **Retire the resident-block ABI experiment** if it is not reused by a
   future region entry; its real-runtime matrix is negative.
3. **Converge linear trace and multi-exit region machinery.** Keep one
   bounded region recorder/compiler and one side-exit protocol.
4. **Use one semantic region lowering** for JIT and AOT. Let Cranelift own
   register allocation and host instruction selection only at wide scope.
5. **Keep the baseline emitter intentionally simple.** Do not grow a second
   optimizer inside it; generated instruction tables/macros can reduce
   repetitive encoding LOC later.

That can leave less risky-owned optimizing code than before M24 while
preserving the fast tier that Cranelift cannot replace economically.

## Highest-value next chunks

### 1. CFG-wide affine/range analysis

M26.6's narrow counted-pointer proof produced the largest new compute win:
1.494x on hash. Generalize it over multi-block SSA phis:

- discover affine induction variables across all head-to-head paths;
- prove min/max offsets for nested loops;
- version the region with one set of entry guards;
- remove load/store checks inside the validated subgraph.

This is the strongest path for C/C++ compute and numeric runtimes. CPython's
current region has 86 memory instructions but no base accepted by the narrow
proof, so a real CFG analysis—not a looser heuristic—is required.

### 2. Polymorphic indirect-call caches

M26.1 proves dispatch is still a broad language-runtime lever. CPython sum has
a 97.4% one-entry JALR-cache hit rate, but QuickJS still records about four
million misses. A compact two-way or four-way per-site PIC, profile-sized by
M26.3, should target polymorphic call sites without penalizing monomorphic
ones. It is smaller and more general than another compiler tier.

### 3. Hot/cold code layout and region manifests

Persistent native bytes remove compilation, but a warm process still profiles
and records before loading them. Persist the validated region graph/profile
alongside code so a known module can nominate hot heads immediately. Combine
that with hot/cold block ordering to improve I-cache and BTB locality.

This is a latency/consistency win (roughly the remaining 1–3% in M26.5), not
a 2x throughput claim.

### 4. Inline high-frequency helpers

Profile the residual side exits and helper calls in QuickJS/MicroPython:
integer memory helpers, FP conversions, atomics, and syscall shims. Inline
only the top few with exact differential tests. Helper elimination is likely
more valuable to JS than additional generic ALU optimization.

### 5. Function AOT for explicitly discoverable code

For statically linked, non-self-modifying modules with reliable symbols/CFG,
compile selected guest functions or strongly connected components through
Cranelift and persist relocation-free native blobs. This captures part of the
whole-program AOT ceiling without libriscv's C/GCC step or attempting to
discover every indirect target.

## Recommendation

The next major implementation should be **CFG-wide range analysis inside the
existing multi-exit region tier**, followed by **profile-sized polymorphic
JALR caches**. Both build directly on measured wins and preserve the
two-tier/low-LOC architecture.

Cranelift remains the right optimizing backend—but only at wide scope. The
cleanest end state is not “Cranelift everywhere”; it is “one tiny risky
baseline compiler plus one bounded, profile-driven Cranelift region/AOT
compiler,” with the losing per-block experiments removed after the research
branch is reviewed.
