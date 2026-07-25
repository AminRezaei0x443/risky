# M25 (moonshot) — full CPython and a production JS engine on RV64

Captured 2026-07-22. A deliberately long-shot goal: run the **real**
language runtimes, not the embedded-class ones we ship today
(MicroPython minimal, QuickJS). "Real" means **CPython** (the reference
Python, with its stdlib and C-extension model) and a **production JS
engine** — V8, JavaScriptCore, or SpiderMonkey — the engines that
actually power servers and browsers.

This doc is honest about difficulty. It is a moonshot because one rung
of it (running a JS engine's *own* JIT inside risky's JIT) is
research-grade and genuinely novel for this class of sandbox. The
lower rungs are hard-but-known engineering, and — importantly — they
are the **forcing function** that validates the M18–M21 syscall/thread
work rather than a separate detour.

## Why the current guests are "the smaller stuff"

| We run today | The real thing | Gap |
| --- | --- | --- |
| MicroPython (unix `minimal`, 138 KiB) | CPython 3.x (~a few MB + stdlib) | No real object model depth, no `import` of on-disk stdlib, no threads, no C-extension ABI |
| QuickJS-ng `qjs` (1.18 MiB, **bytecode interpreter, no JIT**) | a JS runtime *with a JIT* — Ant (or, at the far end, V8/JSC/SpiderMonkey) | No self-generated machine code at runtime |

The crucial technical difference is the last row: **QuickJS and
MicroPython are pure interpreters — they never generate machine code at
runtime.** A JS engine that JITs is itself a code generator, and that
single fact is what splits this moonshot into a tractable part and a
research part.

### JS-engine choice: Ant, not V8 (decided 2026-07-22)

The original draft named V8/JSC/SpiderMonkey. On review that framing is
wrong for this project — a full production engine drags in the *worst
possible* version of the guest-JIT problem (see Blocker B) plus a
brutal build. **[Ant](https://github.com/theMackabu/ant)
([antjs.org](https://antjs.org)) is the right vehicle for the JS
milestone**, for concrete reasons:

- **It has a real JIT, but a tractable one.** Ant compiles JS through a
  fork of **[MIR](https://github.com/vnmakarov/mir)** (Vladimir
  Makarov's lightweight compiler backend). MIR **has a riscv64 backend**
  ([`mir-gen-riscv64.c`](https://github.com/vnmakarov/mir/blob/master/mir-gen-riscv64.c)),
  so it can emit RISC-V in-guest — this is a genuine guest-codegen
  workload, not a toy.
- **MIR is write-once, not continuously self-modifying.** It compiles a
  function once and caches the code; it does **not** do V8-style
  tier-up / deopt / code-GC that rewrites already-emitted code. That
  removes the nastiest half of Blocker B — the *invalidation churn* —
  and leaves only "guest emitted a page of code, then runs it," which
  is a one-shot event risky can handle cleanly.
- **MIR also has a pure interpreter mode**, which opens a clean
  *no-guest-codegen* path (Blocker B eliminated entirely) as the first
  rung — the QuickJS category, but a more ambitious runtime.
- **Buildable.** Ant is C + Zig on a Meson build — plausibly
  cross-compilable to `riscv64` musl. V8's GN/ninja + snapshot + ICU is
  a different order of pain, and JSC/SpiderMonkey aren't far behind.

Honest caveats about Ant: it is **young** — ~64% test262 (100% on the
WinterTC compat-table), less ECMAScript-conformant than QuickJS-ng
today — and **riscv64 is not a listed target** (MIR's backend exists,
but Ant's own platform glue would need porting; an interpreter-only
build mode isn't documented either). So Ant is not chosen for being
"more complete than QuickJS"; it is chosen for being **the smallest,
most portable real runtime whose JIT risky could plausibly host** — the
right laboratory for the guest-codegen question without the V8 research
tax. Its conformance will keep improving; ours is a validation target,
not a browser.

## The three genuine blockers (in order of nastiness)

### Blocker A — syscall & runtime surface (known engineering)
CPython at startup is a syscall firehose relative to MicroPython
minimal: it `import`s dozens of on-disk stdlib `.py`/`.so` files (needs
a **real filesystem** — M18), initializes the GIL and thread state
(needs **futex/clone** even single-threaded — M19), installs signal
handlers (**M20**), and touches `epoll`/pipes for `selectors`/`asyncio`
(**M21**). A production JS engine adds: large `mmap` arenas for the GC,
`madvise`, `clock_gettime` via vDSO, and a startup snapshot it `mmap`s.
**This is exactly the M18–M21 arc.** CPython is not a separate project;
it is the *acceptance test* that pulls those milestones. That reframing
is the most useful thing in this doc.

### Blocker B — guest-generated executable code (the interesting part)
A JITting JS engine emits **RISC-V machine code inside the guest**: it
`mmap`s a region RW, writes code into it, `mprotect`s it to RX, and
jumps to it. risky today cannot run this at all:
- `sys_mmap` **ignores the `prot` argument** (maps everything RW; see
  `risky-syscall/src/lib.rs`), so a guest `PROT_EXEC` page isn't
  actually executable in the guest's permission model.
- The default sandbox policy **rejects writable-then-executable** text
  (the W^X posture, `docs/SECURITY.md`) — correct for untrusted plugins,
  fatal for a guest that legitimately generates code.
- risky's own JIT caches compiled blocks by guest PC. If the guest
  **rewrites** code at a PC risky already compiled, risky would run
  stale native code — the classic **self-modifying-code (SMC)
  invalidation** problem.

**How bad this is depends entirely on the guest engine — which is why
the Ant choice matters.** With **V8/JSC** the SMC problem is at its
worst: TurboFan tiers up, deopts, and GCs code continuously, rewriting
executable pages throughout a run, so risky would need constant,
correct block-cache invalidation — genuinely research-grade. With
**Ant/MIR** the guest code is effectively **write-once**: MIR compiles
a function, maps it executable, and leaves it; no tier-up/deopt/code-GC
churn. So the hard half of Blocker B (continuous invalidation) mostly
evaporates, and what remains is a one-shot transition risky can handle:

1. **Honor `prot` in `mmap`/`mprotect`**, gated by a new
   `Cap::CodeGen` grant (default-deny — most plugins never need it; a
   JS-engine host explicitly opts in).
2. **W^X *for the guest*, enforced by risky**: a guest page is
   guest-writable or guest-executable, never both; the RW→RX
   `mprotect` is the signal "this is now code."
3. **One-shot invalidation on RW→RX**: when a page transitions to
   executable, drop any JIT blocks whose source bytes lie in it and let
   them recompile from the new bytes on next dispatch. risky already has
   the pieces — the block cache is keyed by PC and the SparsePages
   generation counter bumps on perm change (M17). With write-once guest
   code this fires once per generated function, not in a hot loop.
4. **Interpreter-first for fresh guest code**: newly-written guest code
   runs under the fast interpreter until hot, then risky JITs it. Yes,
   this is "a JIT hosting a JIT" — but with MIR's write-once model it is
   *benign* nesting, not the V8 nightmare.

No competitor in our comparison set does this: ckb-vm and QuickJS are
interpreters; **libriscv's binary translation actively breaks on guest
SMC** (its `/tmp` shared object is fixed at translate time). Guest-code
support would be a real differentiator, not a me-too feature.

### Blocker C — size, memory, and build (logistics)
This is where Ant wins hardest. Ant is C + Zig on a Meson build,
plausibly cross-compilable to `riscv64` musl; V8 is a multi-hundred-MB
GN/ninja build needing a snapshot blob and ICU. Guest RAM is not the
constraint (risky ran qjs at 768 MiB; SparsePages has no arena
ceiling). CPython static-musl builds exist — its real cost is the
stdlib-on-disk requirement (Blocker A). The escape hatch that skips
Blocker B for the first JS rung is **Ant on MIR in interpreter mode**
(if buildable) — no guest codegen at all.

## Staged plan (each rung independently valuable)

### M25.1 — Real CPython, interpreted (functional core achieved)
Cross-compile CPython 3.x to static RV64; mount its stdlib via the
M18 `HostDirFs`/`InMemoryFs`; satisfy its thread/futex init via M19.
**Success:** `python3 -c` and a real 100-LOC script (stdlib: `json`,
`re`, `collections`, `datetime`) produce byte-identical output to host
CPython, under the showdown harness, across ref/fast/jit. This is
"real Python on risky" and needs **zero** guest-JIT work — CPython's
default is a bytecode interpreter.

**2026-07-22 status:** a 24 MiB static RV64GC glibc CPython 3.12.3 runs
correctly across ref/fast/jit, including comprehensions, sorting, sums,
and string operations. Five-workload benchmarks and cross-engine
comparison are complete (`docs/bench/m25-cpython-bench.md`). The build
is deliberately minimal and omits optional C extensions; the original
100-line/full-stdlib criterion remains the next breadth step rather
than being silently claimed by the functional-core result.

**2026-07-25 performance follow-on:** M27's practical hybrid AOT now
compiles 566 profitable large CPython/glibc functions as whole-CFG
Cranelift units and falls back to the baseline JIT everywhere else. It
improves the complete five-workload CPython matrix by 1.17–1.44x after
module load, with exact output/instruction agreement and no-overshoot
fuel enforcement. See `docs/bench/m27-cpython-hybrid-aot.md`.

### M25.2 — Ant JS runtime, no guest codegen (depends on M18–M21)
Cross-compile **Ant to static RV64 musl** and run it with MIR in
**interpreter mode** (or lazy-gen disabled) — real JS runtime, real
object model / GC / regex, but **zero** guest machine-code generation,
so Blocker B doesn't bite. This is the rung that honors "no JIT in a
JIT." **Success:** Ant evaluates a real script (JSON transform,
`Array`/`Map`/regex, a small compute loop) to correct output under the
showdown harness across ref/fast/jit. Proves risky hosts the *engine*.
Prereq work: porting Ant's platform glue to `riscv64` and confirming an
interpreter-only build mode (undocumented today — first task of the
milestone is to establish it exists or add it).

### M25.3 — Ant with the MIR JIT: benign guest codegen (the stretch)
Turn MIR's riscv64 JIT on and implement Blocker B: `prot`-honoring
mmap/mprotect, guest W^X, `Cap::CodeGen`, one-shot RW→RX block
invalidation. Ant/MIR emits RISC-V in-guest; risky JITs that RISC-V —
a JIT hosting a JIT, but a **write-once** one, so the SMC churn that
makes V8 research-grade is absent. **Success:** Ant with MIR-JIT runs a
compute workload *faster than Ant interpreter-mode under risky* (the
guest JIT earns its keep through two translation layers), with
correctness verified against interpreter-mode output. This is the
milestone's real prize — demonstrating risky can host a code-generating
guest at all, which no competitor can.

### M25.4 — Full production engine (explicit non-goal, noted for scope)
V8/JSC/SpiderMonkey with TurboFan-class JITs remain **out of scope**:
their continuous tier-up/deopt/code-GC turns Blocker B from "one-shot
invalidation" into "constant invalidation in the hot path," a
research problem an order of magnitude past M25.3, on top of a far
worse build. Recorded here only so the scope line is explicit — the
Ant path deliberately stops short of it.

## What it validates, and what it would prove

- **Forcing function**: M25.1/25.2 are the most demanding acceptance
  tests for M18–M21 — if real CPython and a real JS runtime run, the
  syscall/thread/IO surface is genuinely complete, not just "enough for
  the toy guests."
- **Differentiation**: running *real* runtimes (not embedded forks) is
  something none of ckb-vm / libriscv / polkavm demonstrate; M25.3's
  guest-codegen support is beyond what any of them can do by
  construction (libriscv's translation model breaks on it outright).
- **Capability model under stress**: CPython opening its stdlib and Ant
  mapping executable code are exactly the cases that prove the M18 VFS
  confinement and the M25.3 `Cap::CodeGen` gate hold under a real,
  adversarially-complex program — not a fixture.

## Honest risk assessment

- **M25.1 (CPython interp)**: hard but very likely achievable once
  M18+M19 land. Main risk is stdlib breadth surfacing a long tail of
  syscalls — mitigated by the M16 audit tracer driving the work.
- **M25.2 (Ant, no codegen)**: achievable; risks are (a) porting Ant's
  platform glue to `riscv64` (MIR's backend exists; Ant's own target
  layer would need it) and (b) confirming/adding an interpreter-only
  build mode. Both are engineering, not research.
- **M25.3 (Ant + MIR JIT)**: the real stretch, but **far more tractable
  than the original V8 framing** — MIR's write-once codegen means no
  continuous-SMC churn, so the one-shot RW→RX invalidation reuses
  machinery risky already has (M17 generation counter). The open
  question is whether the double translation layer nets a win over
  interpreter mode; that's exactly what the milestone measures.

Explicitly *not* committing to a date. This is the north-star that
gives the M18–M24 work a concrete, ambitious target. If only M25.1 +
M25.2 land — "real CPython and a real JS runtime, sandboxed on risky" —
that is already a strong result; M25.3 is the differentiator that the
Ant/MIR choice turns from moonshot into reach.
