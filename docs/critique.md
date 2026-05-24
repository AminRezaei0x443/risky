# Critique of `DESIGN.md`

A critical review of the risky design document. Direct rather than diplomatic,
because that's more useful for a design doc.

## Pros

- **Right product shape.** Userspace-first, full-system explicitly out of scope
  and not allowed to leak in. That decision alone is what kills most VM
  projects.
- **Tiered engine plan mirrors what actually works** (V8/JSC/Wasmtime+Winch):
  reference → fast predecoded → baseline → tracing. Keeping the reference
  forever as a conformance oracle is the right call.
- **Predecode-once, execute compact ops** is the correct shape, and the right
  takeaways are already identified from libriscv, RVVM, and ckb-vm.
- **Versioned semantics from day one** (DESIGN.md:138-142) is a thing most
  people add too late.
- **W^X, code cache invalidation, deopt metadata, and JIT helper ABI are called
  out before JIT lands** (DESIGN.md:660-671), not after the first segfault.
- **Determinism on by default** with host time / random / FS as explicit opt-ins
  is a strong sandbox posture.
- **Prior-art section has real takeaways and explicit "don't copy" lines** —
  it's not just a literature review.

## Cons

- **RV128 is the single weakest part of the doc.** The justification is
  "designed in early, not added as a refactor" — but: no ratified spec (the doc
  says so), no toolchain emitting it, no ELF ABI, fixtures are
  self-referential, no real workload. It is going to tax decode, ALU, memory
  addressing, syscall arg extraction, JIT lowering (DESIGN.md:333-336), and
  tests *forever*, in exchange for a research feature nobody is asking for.
  PolkaVM narrowed scope deliberately; this widens it for unclear benefit. The
  Xlen trait monomorphization mitigates runtime cost — it does not mitigate
  development cost, surface area, or maintenance burden. Push hard on whether
  this belongs in v0 at all, or whether the promise can be only "we don't
  preclude RV128" (clean abstraction boundaries) without actually implementing
  it.
  - [AMIN]: This was mostly meant for blockchain operation, so we can cheaply support u128. If this is too much hassle, then let's just forget about it. we can redesign it later.
- **The 16-byte Op target is hand-waved.** Count it:
  u16+u8+u8+u8+i64+u32+u16 = 19 bytes → 24 padded. To hit 16 you have to drop
  fields, or move imm to a side table, or shrink `next`. Also: what is
  `next: u32` for? Straight-line execution has implicit PC+1. If it's for
  branch targets they belong in a block table, not every op.
  (DESIGN.md:362-372)
  - [AMIN]: fix this.
- **`panic = "abort"` vs structured errors is internally contradictory**
  (DESIGN.md:245-246). Panic strategy is a profile/crate setting, not per-API.
  If the CLI binary aborts, the library cannot also "return structured errors
  for guest faults" from the same crate. Pick one.
  - [AMIN]: the abort is mentioned for CLI release. however, let's prioritize clean errors over UB. if there is any possible way to support panic abort then let's consider that too. 
- **`mmap` in the v0 syscall list contradicts the contiguous-arena default**
  (DESIGN.md:469-471 vs 524-535). Real programs will mmap heap; arena can't
  satisfy that. Either drop `mmap` from v0 or promote sparse pages to v0.
  - [AMIN]: fix this. let's prioritize whichever is faster.
- **The v0 syscall set is far too thin for "hello world / echo / malloc-free"
  by M1.** Missing at minimum: `openat`, `close`, `lseek`, `readv`, `ioctl`
  (TTY detection), `futex` (libc startup hits it even single-threaded),
  `rt_sigaction`/`rt_sigprocmask`, `prlimit64`, `set_robust_list`, `rseq`.
  musl is lighter than glibc, but not this light.
  - [AMIN]: fix this.
- **No floating point in v0** is a much larger real-world gap than "Later"
  implies (DESIGN.md:307-310). Almost every realistic RV64 binary built by
  stock GCC/Clang uses F/D unless you carefully build a soft-float musl. State
  this explicitly as "v0 will not run typical distribution binaries."
  - [AMIN]: fix this.
- **Block-level gas fast path is narrower than it sounds**
  (DESIGN.md:700-704). A block "with no trapping instruction" excludes any
  block with a load, store, division, or unaligned access — i.e. most blocks.
  Either the fast path is rarely taken, or some traps are being declared
  non-trapping. Worth being honest about.
  - [AMIN]: fix this.
- **Milestones put tracing JIT before AArch64 backend** (M6 has "AArch64
  backend planning"). For Mac/ARM-Linux users that means interpreter forever
  during the JIT era. Reconsider ordering: cross-host baseline before tracing.
  - [AMIN]: priority is linux for now, but yeah def, let's reorder.

## Missing

- **No threat model.** The doc lists mitigations (W^X, bounded buffers, deny
  syscalls) but never says who the attacker is — untrusted guest, untrusted
  host integrator, untrusted JIT output? It shapes which mitigations matter.
  Particularly relevant given "generated-code verifier" is named but not
  specified.
  - [AMIN]: we need to be a safe sandbox, prioritize.
- **No TLS / `tp` register handling** at load time. Static-PIE and static-musl
  binaries set up TLS — without this, even simple programs crash early.
  - [AMIN]: fix this.
- **No signals story.** Either "we deliver synthetic SIGSEGV on guest fault"
  or "no signals, period." Pick one and write it down.
  - [AMIN]: fix this. whichever better.
- **No vDSO strategy.** Real RISC-V Linux binaries call `clock_gettime` via
  vDSO. Without a fake vDSO or PLT interception, those calls become illegal
  instructions, not syscalls.
  - [AMIN]: fix this.
- **`auxv` contents unspecified** (DESIGN.md:349). At minimum musl needs
  `AT_RANDOM`, `AT_PAGESZ`, `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_ENTRY`.
  glibc needs more. "Minimal auxv" hides real work.
- **`fence.i` policy in default (no-SMC) mode unspecified.** Is it a no-op, a
  barrier, a trap? The whole SMC story is prominent (DESIGN.md:482-483,
  666-667) but default policy rejects writable text, so why is it prominent?
- **`A` extension progress guarantee.** RISC-V specifies constrained LR/SC
  sequences that must eventually succeed. The doc correctly forbids the
  "always-succeed" cheat (DESIGN.md:439-441) but doesn't say what it *does*
  guarantee.
  - [AMIN]: fix this.
- **Snapshot/reset is a one-liner in M4** (DESIGN.md:872-876) but it's one of
  the strongest possible selling points for a low-latency embedder (serverless,
  function-as-a-service). Zero design detail on copy-on-write vs. full reset,
  dirty-page tracking integration, or whether the JIT cache survives reset.
  - [AMIN]: fix this.
- **Concrete performance targets are absent.** "Blazingly fast" is mentioned
  but there are no numbers — no µs targets for one-shot hello world, no MIPS
  targets for the tight loop, no instance-creation budget. PolkaVM publishes
  these. Without targets, "first performance milestone" (DESIGN.md:42) has
  nothing to measure against.
- **No async / cancellation API.** A library-first runtime that only has
  `Runtime::run() -> RunResult` will be hard to embed into modern Rust
  services. Deadline is necessary but not sufficient.
  - [AMIN]: fix this.
- **Code cache key (DESIGN.md:616-617) is incomplete.** Missing: host OS (page
  size), CPU features (AVX2/BMI2/NEON variant), risky's own version, possibly
  rustc version. Cache-poisoning footgun.
- **Go/no-go criteria per milestone.** "RV64IMAC interpreter coverage" —
  measured how? % of riscv-tests passing? Differential vs. Spike on what
  corpus?
  - [AMIN]: fix this.
- **License & ecosystem implications.** Binary translation borrowing from QEMU
  is a GPL trap. Even decode tables copied from another project carry
  implications. Worth a paragraph.
  - [AMIN]: fix this. don't get GPL trapped.

## Not carefully evaluated

- **RV128 cost/benefit** — justified almost entirely by "easier early than
  late," with no honest accounting of the surface area cost or the absence of
  users.
- **Macro-op fusion safety under inbound branches.** If `AUIPC+JALR` is fused
  at predecode and another instruction branches to the JALR, the fused op
  gives wrong results. The fusion list (DESIGN.md:648-657) is correct as
  candidates, but the predecode pass needs branch-target awareness, and the
  doc doesn't mention this.
- **Cranelift-as-later vs. Cranelift-as-AArch64.** Once the cost of a portable
  codegen layer is accepted, Cranelift might be the *right* answer for non-x86
  hosts, deferring all the custom emitter work. The doc dismisses it on
  startup cost without comparing to "no JIT at all on ARM."
- **Versioned semantics scope.** ckb-vm needs consensus-grade determinism.
  Does risky? If yes, the determinism requirements get vastly stricter (no
  flags affecting semantics, no transient state-dependent behavior). If no,
  weaker versioning is fine. The idea was inherited without scoping it.
- **Dispatch experiment commitment.** "Benchmark large match vs.
  function-pointer table vs. generated source" (DESIGN.md:592-596) is the
  kind of thing that gets deferred forever. Pick a default and write the
  benchmark gate that would change it.
- **`Op` stream cache footprint.** 16–24 bytes/op × 100KB program =
  800KB–1.2MB op stream, vs. ~25KB after RVC for the raw program. The trade
  is I-cache pressure for decode cost. That trade is probably correct, but
  the doc doesn't quantify or even acknowledge it.
- **Snapshot vs. JIT cache interaction.** Sharing immutable text across
  instances is mentioned (DESIGN.md:91); whether *JIT-compiled* code is
  shared, per-instance, or invalidated on reset is not.

## TL;DR

The bones are good — engine tiering, predecode-once, deny-by-default syscalls,
deterministic-by-default, prior-art-informed. The biggest risks are **scope
creep into RV128 with no honest cost accounting**, **a v0 syscall/auxv/TLS
surface that won't actually run real binaries**, and **no stated threat model
or concrete performance targets** for a project whose stated goal is speed.
Cut RV128 to "preserve the abstraction, don't implement," ship F/D in v0 (or
admit v0 won't run typical binaries), write down the threat model and the
target numbers, and the doc becomes substantially stronger.
