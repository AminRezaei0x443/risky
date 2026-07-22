# M24 — Cranelift optimizing tier — report

**Goal:** close the x86_64 IR coverage/perf gap with an opt-in
optimizing tier-2, without regressing cold-start or the default trusted
computing base.

## What landed

`risky-jit::cranelift_backend` behind the **`cranelift` cargo feature**
(off by default). `compile_ir_cranelift(&ir::Block) -> Option<CompiledBlock>`
translates risky's per-block IR through Cranelift and returns raw
machine-code bytes in risky's own `CompiledBlock` shape (SysV ABI,
returns `STOP_NEXT_BLOCK` at block end). It reuses the exact `ir::Block`
the stack-slot backend consumes — the IR is the tier seam, unchanged.

Promotes the standalone `lab/cranelift-draft` into the shipped crate:
same translator, now producing risky's block bytes and differentially
tested against risky's own interpreter semantics.

M24.2 wires it into the x86_64 JIT's existing `try_compile_via_ir`
path when the `cranelift` feature is enabled. Unsupported blocks fall
back to the stack-slot/direct backend. Atomic coverage counters expose
how much of a real workload used the tier; the default build remains
unchanged and has no Cranelift dependencies.

## The coverage win — demonstrated in-tree

The shipped x86_64 stack-slot `compile_ir` **bails** (`None`) on
`Div`/`Divu`/`Rem`/`Remu`/`Mulh*`/`DivW`/`RemW` — those blocks fall back
to the direct emitter or the interpreter. Cranelift compiles them,
including the RISC-V no-trap div/rem edge cases (div-by-zero → −1/all-
ones, `INT_MIN / −1` overflow → `INT_MIN`/0), by sanitizing the divisor
before the hardware op and selecting the spec result.

## Numbers / evidence — 3 differential tests, all green

| Test | Result |
| --- | --- |
| `stack_slot_bails_on_div_but_cranelift_compiles` | stack-slot `compile_ir(Div)` → `None`; cranelift compiles + `100/7 == 14` | 
| `cranelift_div_rem_edge_cases_match_oracle` | div & rem over `{100/7, 0/5, 5/0, INT_MIN/-1, -20/3, 20/-3, -1/-1}` all match the RISC-V oracle |
| `cranelift_agrees_with_stack_slot_on_shared_alu` | on a shared 5-op ALU block, cranelift == stack-slot == hand-computed |

Performance (from the lab, `docs/bench/cranelift-draft.md`, reconfirmed
on this host): ~**4× faster exec**, ~**8.6× smaller code**, ~**140×
slower compile** than the stack-slot emitter — crossover ≈ 46 block
executions. That profile is exactly why this is a **tier-2**, not a
replacement.

The real CPython experiment supplies the end-to-end result. Cranelift
compiled **44.9%** of observed IR blocks, but blanket routing made the
guest run slower than plain JIT:

| CPython workload | plain JIT | JIT + Cranelift | slowdown |
| --- | ---: | ---: | ---: |
| startup | 828.5 ms | 1682.4 ms | 2.03× |
| `fib(28)` | 2715.1 | 3806.6 | 1.40× |
| `sum(range(2M))` | 2266.0 | 3559.4 | 1.57× |
| `sorted(100k)` | 1739.6 | 2741.1 | 1.58× |
| string/hash loop | 3031.0 | 4295.9 | 1.42× |

These are medians of five pinned-core runs. Full methodology and raw
data: `docs/bench/m25-cpython-bench.md`.

## Design: tier-2, not replacement

- **Default off.** The feature pulls cranelift-codegen (+ regalloc2,
  tens of kLoC) into the trusted base; that cost is opt-in. `cargo tree
  -p risky-jit` shows **zero** cranelift deps by default.
- **Coverage-first experiment.** The current feature routes every IR
  shape Cranelift accepts through it, including div/rem/mulh. The
  CPython result shows that coverage alone is insufficient without
  preserving links and restricting promotion to hot blocks.
- **Tier-up (future).** A per-block execution counter (the M12.2 tracer
  already sees compiles/dispatches) crosses a threshold → recompile hot
  blocks with Cranelift, hot-swap via the block-link machinery.

## Bottlenecks / scope

- **Terminating blocks only.** The emitted blocks return to the runtime
  at block end (no inline block-linking). Linked exits + helper
  relocation need resolving Cranelift's relocations into risky's
  block-link pool — the module bails (`None`) on any block whose
  compiled output has external relocations, so it never emits code it
  can't place. This is the documented follow-up before tier-2 can be
  the steady-state path for hot loops.
- **Memory ops bail.** `Load`/`Store` route through helpers with the
  arena fast-path; the tier-2 translator returns `None` for them (as the
  lab did), keeping them on the proven path. Integer/M-extension is the
  coverage target and is complete.
- **Security sign-off (open).** Adopting Cranelift as a standing tier
  trades "fewer codegen bugs we write" against "more third-party code in
  the TCB". The feature flag keeps it opt-in until that trade is signed
  off (a `docs/roadmap-m22-m24.md` M24.5 decision item); it is in-process
  with no external `cc`, unlike libriscv.
