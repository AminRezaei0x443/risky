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
| QuickJS-ng `qjs` (1.18 MiB, **bytecode interpreter, no JIT**) | V8 / JSC / SpiderMonkey | No self-generated machine code, far smaller heap/GC, no snapshot blob, no production JIT |

The crucial technical difference is the last row: **QuickJS and
MicroPython are pure interpreters — they never generate machine code at
runtime.** Every production JS engine is itself a JIT. That single fact
is what splits this moonshot into a tractable part and a research part.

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

### Blocker B — guest-generated executable code (the research part)
A production JS engine JITs JavaScript to **RISC-V machine code inside
the guest**: it `mmap`s a region RW, writes code into it, `mprotect`s
it to RX, and jumps to it. risky today cannot run this:
- `sys_mmap` **ignores the `prot` argument** (maps everything RW; see
  `risky-syscall/src/lib.rs`), so a guest `PROT_EXEC` page isn't
  actually executable in the guest's permission model.
- The default sandbox policy **rejects writable-then-executable** text
  (the W^X posture, `docs/SECURITY.md`) — correct for untrusted plugins,
  fatal for a guest that legitimately generates code.
- risky's own JIT caches compiled blocks by guest PC. If the guest
  **overwrites** code at a PC risky already compiled (which JS engines
  do — tier-up, deopt, GC of code), risky would run stale native code.
  This is the classic **self-modifying-code (SMC) invalidation**
  problem.

Supporting this means teaching risky to treat guest code generation as
a first-class case:
1. **Honor `prot` in `mmap`/`mprotect`**, with a new
   `Cap::CodeGen`-style grant (default-deny — most plugins never need
   it; a JS-engine host explicitly opts in).
2. **W^X *for the guest*, enforced by risky**: a guest page may be
   guest-writable or guest-executable, never both simultaneously; the
   RW→RX `mprotect` is the signal "this is now code."
3. **SMC invalidation**: when a guest page transitions RW→RX (or is
   written while executable, if we ever allow it), **invalidate any JIT
   blocks whose source bytes lie in that page.** risky already has the
   pieces — the block cache is keyed by PC and the SparsePages
   generation counter bumps on perm change (M17). The RW→RX transition
   becomes a cache-invalidation event: drop affected blocks, let them
   recompile from the new bytes on next dispatch.
4. **Interpreter-first for fresh guest code**: newly-written guest code
   runs under the fast interpreter until it's hot, then risky JITs it —
   risky JITting the JS-engine's JITted code. A JIT hosting a JIT.

No competitor in our comparison set does this: ckb-vm and QuickJS are
interpreters; **libriscv's binary translation actively breaks on guest
SMC** (its `/tmp` shared object is fixed at translate time). Guest-JIT
support would be a real differentiator, not a me-too feature.

### Blocker C — size, memory, and build (logistics)
V8 is a multi-hundred-MB build needing its own snapshot blob, ICU, and
a GN/ninja toolchain cross-targeting `riscv64`; it wants hundreds of MB
of guest RAM (risky handles configurable `mem_size` — we already ran
qjs at 768 MiB, and SparsePages has no arena ceiling). CPython static
musl builds exist but the stdlib-on-disk requirement (Blocker A) is the
real work. JSC's `cloop` (portable C++ interpreter, no JIT) and V8's
`--jitless`/`--single-threaded` modes are the escape hatches that
sidestep Blocker B for the first rungs.

## Staged plan (each rung independently valuable)

### M25.1 — Real CPython, interpreted (depends on M18 + M19)
Cross-compile CPython 3.x to static RV64 musl; mount its stdlib via the
M18 `HostDirFs`/`InMemoryFs`; satisfy its thread/futex init via M19.
**Success:** `python3 -c` and a real 100-LOC script (stdlib: `json`,
`re`, `collections`, `datetime`) produce byte-identical output to host
CPython, under the showdown harness, across ref/fast/jit. This is
"real Python on risky" and needs **zero** guest-JIT work — CPython's
default is a bytecode interpreter.

### M25.2 — Production JS engine, jitless (depends on M18–M21)
Run **V8 `--jitless`** or **JSC `cloop`** (interpreter-only builds of a
production engine). Large, syscall-heavy, snapshot-loading — exercises
the full M18–M21 surface hard — but still generates **no** runtime
machine code, so Blocker B doesn't bite. **Success:** a production JS
engine evaluates a real script (e.g. a JSON transform, a small
`Array`/`Map`/regex workload) to correct output. This proves risky can
host the *engine*, deferring the *engine's JIT*.

### M25.3 — Guest-JIT / SMC support (the true long shot)
Implement Blocker B: `prot`-honoring mmap/mprotect, guest W^X,
`Cap::CodeGen`, and SMC block invalidation. Then run **full V8 /
JSC / SpiderMonkey with their JIT enabled** — the engine emits RISC-V,
risky JITs that RISC-V. **Success:** a full-JIT production engine runs a
compute workload *faster than its own jitless mode under risky*
(proving the guest JIT actually helps through two translation layers),
with SMC correctness verified (tier-up/deopt/code-GC don't corrupt
risky's block cache). This rung is where the moonshot earns the name.

## What it validates, and what it would prove

- **Forcing function**: M25.1/25.2 are the most demanding possible
  acceptance tests for M18–M21 — if real CPython and a production JS
  engine run, the syscall/thread/IO surface is genuinely complete, not
  just "enough for the toy guests."
- **Differentiation**: running *real* runtimes (not embedded forks) is
  something none of ckb-vm / libriscv / polkavm demonstrate; M25.3's
  guest-JIT support is beyond what any of them can do by construction.
- **Capability model under stress**: CPython opening its stdlib and V8
  mmapping a snapshot are exactly the cases that prove the M18 VFS
  confinement and the M25.3 `Cap::CodeGen` gate hold under a real,
  adversarially-complex program — not a fixture.

## Honest risk assessment

- **M25.1 (CPython interp)**: hard but very likely achievable once
  M18+M19 land. Main risk is stdlib breadth surfacing a long tail of
  syscalls — mitigated by the M16 audit tracer driving the work.
- **M25.2 (jitless prod JS)**: achievable; main risk is build/size
  logistics (V8's toolchain is famously heavy) more than runtime
  semantics. JSC `cloop` may be the pragmatic first target.
- **M25.3 (guest-JIT)**: genuinely uncertain — this is the moonshot.
  SMC invalidation interacting with block linking and the OnDisk cache
  is intricate (the M17 CoW risk notes already flag pointer-stability
  concerns), and the performance question — whether a JIT-in-a-JIT
  beats interpreter-in-a-JIT — could go either way. Worth attempting
  precisely because the answer isn't obvious and the capability is
  novel.

Explicitly *not* committing to a date. This is the north-star that
gives the M18–M24 work a concrete, ambitious target to aim at. If only
M25.1 lands, "real CPython runs sandboxed on risky" is already a strong
result.
