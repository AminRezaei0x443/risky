# Experimental Cranelift codegen tier — lab report (2026-07-22)

**Question:** would compiling risky-jit's IR through Cranelift instead
of the hand-written per-arch emitters reduce complexity and attack
surface, and what does it cost in performance?

**Method:** a standalone lab (`lab/cranelift-draft/`, excluded from the
workspace) that reuses risky-jit's existing `ir::Block` type, adds a
CLIF translator for the ALU / M-extension / shift / W-form subset, and
compares it head-to-head with the shipped x86_64 stack-slot
`compile_ir` on the same blocks. Correctness is checked against an
independent IR-eval oracle. Numbers below are Linux x86_64, release,
this host; run `cargo run --release` in the lab dir to reproduce.

## Results

### Correctness — 1600/1600
200 random 40-op blocks × 8 adversarial input sets (including
div-by-zero and `INT_MIN / -1` overflow) all matched the oracle. The
RISC-V no-trap div/rem semantics are expressible in CLIF by sanitizing
the divisor before the hardware `sdiv`/`srem` and selecting the
spec-mandated result — no host traps.

### Coverage — Cranelift compiles what the shipped backend punts
| Block | shipped stack-slot `compile_ir` | cranelift tier |
| --- | --- | --- |
| 30-op ALU-only | compiled | compiled |
| 30-op with div/rem/mulh | **`None` — bails to interpreter** | **compiled** |

The shipped x86_64 IR backend returns `None` for `Load`/`Store`/`Div`/
`Divu`/`Rem`/`Remu`/`Mulh*`/`DivW`/`RemW` (see `x86_64.rs:1326`), so
those blocks fall back to the direct emitter or the interpreter.
Cranelift covers the whole integer subset natively — closing exactly
the "x86_64 IR coverage gap" the release notes flag as post-0.1 work.

### Performance — the classic AOT-vs-baseline trade, quantified
Compute-dense 60-op ALU block both backends support, medians of 3 runs:

| Metric | cranelift | stack-slot | ratio |
| --- | ---: | ---: | ---: |
| compile time / block | ~294 µs | ~2.1 µs | **~140× slower** |
| exec time / block | ~6.2 ns | ~25 ns | **~4× faster** |
| emitted code size | 232 B | 2000 B | **~8.6× smaller** |

The exec + size win is the same effect every time: Cranelift
register-allocates, the shipped backend spills every SSA value to a
stack slot (its documented model). The compile-time loss is Cranelift
building a full function, running its optimization + regalloc, and
finalizing — ~140× the cost of the single-pass emitter.

## Reading it: complexity, attack surface, performance

**Complexity — a real reduction, but not a deletion.** The lab's
translator is ~230 lines and covers more of the ISA than the shipped
2148-line `x86_64.rs` + 795-line `aarch64.rs` *for the integer subset*.
Adopting Cranelift would let one arch-neutral translator replace two
hand-written backends' integer paths, and delete the bespoke
register/stack-slot allocators. It would **not** delete: the FP/AMO/CSR
direct-emit paths (Cranelift has no RISC-V FP semantics for free — NaN
boxing, fcsr, rounding still need handling), the block-linking / IBC
machinery, the memory fast-path lowering, or the W^X/execmem layer.

**Attack surface — a genuine trade, both directions.** Removing
hand-written machine-code emission removes a class of
codegen-correctness bugs (encoding errors, ABI mistakes) that are the
scariest kind in a sandbox — a miscompile is a sandbox escape.
Cranelift is far more exercised than our emitters. *But* it is a large
third-party dependency (cranelift-codegen + regalloc2 + …, ~tens of
kLoC) pulled into the trusted computing base, versus our small
auditable emitters. For a security-critical sandbox this is the real
decision: fewer bugs-we-write vs. more code-we-don't-control. It also
enlarges cold-start's toolchain-free story only slightly (Cranelift is
in-process, no external `cc` — unlike libriscv), which is a point in
its favor over the libriscv model.

**Performance — depends entirely on block reuse.** At ~140× compile
cost and ~4× exec speedup, the crossover is ~46 executions per block:
below that Cranelift loses on wall-clock, above it wins. risky's target
workloads split cleanly:
- **Long-running compute** (the QuickJS/MicroPython interpreter loops,
  where hot blocks run millions of times): Cranelift's 4× exec win
  dominates; this is where an *optimizing tier* belongs.
- **Serverless / spawn-per-invocation cold start** (M14's whole point):
  the 140× compile cost is fatal; the baseline emitter's µs-scale
  compile is the right tool.

## Recommendation (feeds M24)

Not a replacement — a **tiered** design. Keep the baseline single-pass
emitter as tier-1 (fast compile, cold start, the default). Add
Cranelift as an **opt-in optimizing tier-2** promoted for hot blocks
(a compile counter crosses a threshold → recompile with Cranelift,
hot-swap via the existing block-link machinery). This mirrors
V8/Wasmtime (baseline + optimizing) and matches risky's own
`Reference → Fast → Jit` tiering philosophy. The lab shows the IR is
already the right seam: the same `ir::Block` fed both backends
unchanged. Full plan in `docs/roadmap-m22-m24.md` (M24).

The lab crate stays in-tree (excluded from the workspace) as the
executable evidence behind these numbers.
