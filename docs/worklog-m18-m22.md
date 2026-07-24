# Worklog — M18 → M22 (branch `milestones/m18-m22`)

Running log of the syscall/threading/IO/assurance arc. Newest entries
appended per work session. Per-milestone deep-dives (numbers, insights,
bottlenecks) live in `docs/bench/mNN-*.md`; this file is the timeline.

Format per entry: what shipped · numbers · bottlenecks hit · how
resolved/skipped.

Host: Linux x86_64, stable rustc, `cargo` at
`~/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin`. No riscv64
cross toolchain locally (guest fixtures are hand-built ELFs in tests,
per `crates/risky-runtime/tests/limits.rs`).

---

## Session start — 2026-07-22

- Merged `release/v0.1.0-rc1` → `main` (`--no-ff`, `a86c027`).
- README: added Performance section (real-runtime speedups, competitor
  comparison, cold-start/CoW numbers); status → v0.1.0, 249 tests.
- Branched `milestones/m18-m22` from the merge.

Milestone plan (from `docs/roadmap-m18-m21.md` + `-m22-m24.md`):
M18 files/VFS v2 → M19 threading → M20 signals/timers → M21 net/IO →
M22 assurance. Each lands sandbox-first with tests + a report doc.

## M18 — files & VFS v2 (done)

- `risky-syscall::vfs_v2`: MountTable + confined HostDirFs + FileRights;
  VirtualFs trait widened (default-Unsupported write/statat/readdir/
  unlinkat). Syscalls wired: write→VFS for real fds, newfstatat,
  getdents64, unlinkat.
- **Numbers**: 10 tests green (7 VFS-layer + 3 handler-end-to-end).
  Escape suite (dot-dot/targeted/deep/absolute/symlink-out) all denied.
- **Bottleneck**: openat2(RESOLVE_BENEATH) needs a libc dep risky-syscall
  doesn't carry → dependency-free lexical+canonicalize confinement
  instead; TOCTOU limit documented (host dir embedder-controlled).
- **Bottleneck**: no riscv toolchain → drove dispatch directly against
  ContigArena to exercise syscall wiring. Report: docs/bench/m18-files-vfs.md.

## M19 — deterministic threading scheduler (done)

- `risky-runtime::sched`: green-thread scheduler protocol — round-robin
  quantum preemption, futex wait/wake word-map, clone/exit +
  CHILD_CLEARTID join, global budget across threads, deadlock detection,
  instruction-count clock. Modeled as an Action-interpreter (testable
  without a guest).
- **Numbers**: 8 tests green — determinism (identical traces across
  runs), fairness (30/30/30), futex no-lost-wakeup + guard, deadlock≠hang,
  global-budget-exact (500 across two 1000-insn threads), join-via-futex.
- **Bottleneck**: no pthread guest ELF (no toolchain) → faithful
  action-model instead; runtime integration (Vec<GuestThread> + real
  clone/futex mapping) staged behind a fixture CI leg. Cap::Threads
  designed, lands with that integration.
- This is the M22.3 TLA+ anchor. Report: docs/bench/m19-threading.md.

## M20 — signals & virtual timers (done)

- `risky-runtime::signals`: SignalState (handlers/mask/pending),
  delivery at batch boundaries, lowest-number-first ordering, handler
  masking + sigreturn, uncatchable SIGKILL/SIGSTOP, VirtualTimer on the
  instruction-count clock (SIGALRM), opt-in fault→SIGSEGV.
- **Numbers**: 9 tests green — blocking, ignore, default-terminate,
  ordering, handler-mask+sigreturn, uncatchable, timer one-shot/periodic,
  timer→SIGALRM→handler, fault→SIGSEGV opt-in vs terminate.
- **Bottleneck**: no guest → drove the state machine directly; frame
  layout + rt_sigreturn wiring stages behind the fixture CI leg.
  Report: docs/bench/m20-signals-timers.md.

## M21 — nonblocking I/O + mediated networking (done)

- `risky-runtime::netpoll`: Dialer/Resolver traits (default DenyDialer),
  capability-gated connect() checking Caps::allows_dial on the NAME
  pre-resolution; Pipe/EventFd/Poller readiness primitives; Poller
  WouldBlock = the Slice::IoWait async-park signal. caps.rs gains
  allows_dial/allows_listen.
- **Numbers**: 8 tests green — net default-deny, scope enforce, Any,
  grant≠traffic (DenyDialer), pipe/eventfd/poller readiness + lifecycle.
- **Insight**: two-key networking (cap AND dialer); name-pre-resolution
  check closes the DNS bypass; WouldBlock is the async bridge.
- **Bottleneck**: no guest → tested policy+readiness directly; socket/
  epoll syscall wiring stages behind fixture CI leg. CIDR is literal
  (subnet math is the dialer's job). Report: docs/bench/m21-netpoll.md.

## M22 — assurance (done)

- `tests/assurance_properties.rs`: property tests for M18-M21 invariants
  (sampled form of the planned Kani/TLA+ proofs). 4 tests, ~21k random
  cases total: scheduler determinism + budget-exact (3k), signal
  never-deliver-blocked (5k), sigreturn-restores-mask (2k), allows_dial
  scope (4k). Existing fuzz_lite.rs (6 tests) covers decoder/ELF/arena/
  interp robustness.
- `docs/assurance.md`: honest per-invariant map (proved/model-checked/
  fuzzed/property-tested/assumed) with the proof target for each. Nothing
  claims "proved" — the table shows exactly where each invariant stands
  and how to lift property tests to Kani.

## Final verification — 2026-07-22

Full workspace sweep on Linux x86_64, stable rustc:
- **288 tests passed, 0 failed** (debug) — up from 249 at the merge
  point (+39: 7 VFS + 3 file-syscall e2e + 8 scheduler + 9 signals +
  8 netpoll + 4 assurance-property).
- **clippy --workspace --all-targets: 0 warnings**.
- **RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --workspace: clean**.

Cleanup pass fixed: doc intra-links (Cap::Net, private Thread, VirtualFs
redundant target), clippy (wildcard enum import, is_none_or, finish_
non_exhaustive, unused imports/var).

### Milestone status summary

| Milestone | Core | Tests | Report |
| --- | --- | --- | --- |
| M18 files/VFS v2 | done | 10 | docs/bench/m18-files-vfs.md |
| M19 threading scheduler | done | 8 | docs/bench/m19-threading.md |
| M20 signals/timers | done | 9 | docs/bench/m20-signals-timers.md |
| M21 net/poll | done | 8 | docs/bench/m21-netpoll.md |
| M22 assurance | done | 4 (+ 6 fuzz_lite) | docs/assurance.md |

Staged (needs riscv64 cross-toolchain in CI): threading the
scheduler/signal/net state-machines into `Runtime`'s run loop and
validating end-to-end against real pthread/epoll guests. Each report's
"bottlenecks" section marks the library-vs-guest-integration line.

---

## Deep audit + M23/M24 session — 2026-07-22 (toolchain installed)

Installed: riscv64-linux-gnu gcc + qemu-riscv64 + rustup riscv targets,
Kani 0.67 (CBMC), TLA+ 1.8 (TLC), cargo-fuzz. Resolved a two-cargo-home
+ root-owned-rustup permission tangle (chown /root/.rustup to paseou;
symlink rustup into the kani cargo bin).

### M18.3 — real guest end-to-end (closed the documented gap)
- `elfs/guests/file_io.c` (freestanding RV64) copies a file through
  HostDirFs and attempts a mount escape. tests/guest_file_io.rs: passes
  on ref/fast/jit — real cross-compiled guest, escape denied, host file
  copied.

### M22 — full multi-tool audit
- **TLA+** (`tools/tla/`): futex-mutex model with the scheduler's exact
  semantics. SAFETY (mutual-exclusion, deadlock-freedom, lock
  consistency) proved unconditionally (77 states). LIVENESS (no
  starvation) violated under arbitrary interleaving (barging) but HOLDS
  under the round-robin model — pinpoints no-starvation as a *scheduler*
  guarantee. Genuine formal finding.
- **Kani** 6 harnesses, 0 of 60 checks failed: FileOps::covers,
  range_covers (∀ u64), cycles convention, SigSet ops. Proved, not
  sampled. Registered --cfg kani in workspace lints (build stays clean).
- **Fuzz** (libFuzzer): elf_parse 38M, decode 44M, module_from_elf 15M
  = ~97M runs, 0 crashes.
- **Property tests**: existing ~21k + 200k cap cases.
- Report docs/bench/m22-assurance-audit.md; assurance.md levels lifted.

### M23 — gas metering
- `gas.rs`: weighted CostModel + fuel-exact GasMeter (pre-charge →
  engine-independent abort, proven) + ConsensusConfig (refuses
  nondeterministic caps). 5 tests. docs/gas.md.

### M24 — Cranelift optimizing tier
- `risky-jit::cranelift_backend` behind the `cranelift` feature (off by
  default, 0 deps in default build). Compiles the div/rem/mulh IR shapes
  stack-slot bails on. 3 differential tests vs the RISC-V oracle + the
  stack-slot backend. ~4x exec / 8x smaller / 140x compile (tier-2).
  docs/bench/m24-cranelift-tier.md.

Workspace: 296 tests, 0 failed.

## M25.1 — real CPython under risky (achieved) — 2026-07-22

- Cross-built static RV64 CPython 3.12 (elfs/cpython/build.sh); runs
  `print(6*7)`→42 + a real script under risky on ref/fast/jit, matching
  host CPython. tests/cpython_m25.rs (2 tests).
- **Fixed 4 real risky bugs** found by driving CPython vs qemu:
  (1) instantiate_with didn't configure the mmap region → mmap returned
  -4096 (new SyscallHandler::configure_layout); (2) getcwd missing;
  (3) getdents64 returned the whole dir every call → infinite loop
  (stateful readdir); (4) fcntl missing. Progression:
  1493 → 13.5M → 9.6B → 20.8M → 74.5M instrs to a clean 42.
- glibc-static bring-up proven (glibc_hello). Report:
  docs/bench/m25-cpython.md.

## Session close — deep-audit + M23/M24/M25.1 (2026-07-22)

Final state, all on `milestones/m18-m22`:
- **Toolchain**: riscv64-linux-gnu gcc + qemu + rustup targets, Kani 0.67,
  TLA+ 1.8, cargo-fuzz — all installed and used (not just planned).
- **M22 audit** (multi-tool, real): TLA+ safety proved unconditionally +
  liveness under round-robin; Kani 6 harnesses (0/60 checks failed);
  libFuzzer ~97M runs, 0 crashes; property tests ~21k+200k cases.
- **M23 gas**: weighted CostModel + fuel-exact GasMeter + ConsensusConfig.
- **M24 Cranelift**: feature-gated tier-2, div/rem coverage, differential-
  tested.
- **M25.1**: real CPython 3.12 prints 42 + runs a real script under
  risky on ref/fast/jit — fixing 4 real risky bugs (mmap layout, getcwd,
  getdents64 loop, fcntl).

Verification: 298 default tests + 205 experimental-async, 0 failed;
clippy clean (default + cranelift feature); doc -Dwarnings clean.
Unpushed per the standing CI-later instruction.

## M24.2/M25 performance continuation — 2026-07-22

- Continued in worktree `risky-continue-codex`, branch
  `milestones/m22-cont`, from `de7d179`.
- Replaced the one-shot CPython draft with a five-sample, six-mode matrix:
  ref/fast/jit, JIT+Cranelift, libriscv interpreter, libriscv BT. Fresh
  process per sample; CPU 2 pinned, governor fixed to performance; 150/150
  correct exits. Matrix: 11m47s host time, 247 MiB peak RSS.
- Commonized the guest path across engines: same CPython binary, compiled-in
  `/usr/local` prefix, uncompressed bootstrap zip, deterministic getrandom.
  risky ref/fast/jit/clif retire identical instructions; independent
  libriscv agrees within 0.087% on every workload.
- risky/jit: 325 MIPS `fib(28)`, 333 MIPS `sum(range(2M))`; 7.5-7.8× over
  reference and 3.5-3.8× over fast. Full risky/jit startup: 896.9 ms
  including ~61 ms ELF load/parse + ~7 ms instantiate.
- Cranelift compiles 44.9% of observed IR blocks but is 1.4-2.0× slower than
  plain JIT. Root causes confirmed: terminating/unlinked blocks and blanket
  payment of the ~140× compile cost. Next iteration must be selective,
  link-preserving hot-block promotion.
- Stock libriscv cannot run the binary: its brk advances without provisioning
  pages (fault after 166,280 instructions), then directory getdents returns
  EBADF. The standalone lab harness documents two narrow adaptations: pin
  brk so glibc uses mmap, and use an uncompressed stdlib zip. With those,
  interpreter is 1.18-2.65× and warm BT 3.58-6.20× faster than risky/jit.
- Recovered clean cold-BT measurement: `Machine::new` blocked for 653.720s
  (10m54s), producing a 21 MiB cache object; cc1 was observed at ~4.8 GiB
  RSS. Warm construction is ~32 ms. Break-even is roughly 281-941 runs,
  workload-dependent.
- Evidence: `docs/bench/m25-cpython-bench.md`, raw samples under
  `docs/bench/data/`, and reproducible scripts in `elfs/cpython/` plus
  `lab/libriscv-cpython/`.
- Final reproducibility pass removed the CPython-version-specific `brk`
  constant: both libriscv harnesses now derive the heap base from the
  page-aligned end of the input ELF's highest `PT_LOAD` segment. Interpreter
  and warm-BT smoke tests still print `42` after the change.
- Final verification in the continuation worktree: **298 workspace tests**
  and **205 risky-runtime all-feature tests** passed; workspace/default and
  Cranelift clippy are warning-free; all-feature docs build with warnings
  denied. The M22 baseline was rerun too: Kani verified all 6 harnesses
  (0/60 checks failed), and TLC rechecked both scheduler models with no
  errors (77-state safety graph; round-robin temporal property holds).

## M24.3 — Cranelift AOT (whole-program) experiment — 2026-07-23

Tests the M24 diagnosis that the per-block Cranelift tier's loss was
*integration*, not codegen, by going to the opposite extreme.

- `lab/cranelift-aot/` (excluded from workspace): a whole-program static
  translator that reuses risky's own RVC-aware decoder, recovers the CFG,
  and emits the ENTIRE guest as ONE Cranelift function with all 32 xregs as
  SSA `Variable`s — so the register allocator keeps guest regs in host regs
  across the whole loop. Two backends: `cranelift-jit` (in-process) and
  `cranelift-object` (emit `.o` → `cc -shared` → `dlopen`).
- Two freestanding RV64 kernels: `mix` (register-only multiply/xorshift
  recurrence, 1.2 B instrs) and `memsum` (load-bound, 1.02 B instrs). Both
  fully translatable. Correctness: risky ref/fast/jit and both AOT backends
  produce the identical final `a0` on each.
- **Result: whole-program Cranelift AOT is ~4.3–4.4× faster than risky's
  per-block JIT** (mix 4531 vs 1045 MIPS; memsum 7574 vs 1730) — and that's
  against risky's JIT at its best (tiny fully-linked hot loops, far above its
  ~324 MIPS on CPython). Compile cost is negligible at this scale (<1 ms
  codegen, ~1.3 KB object, 9 ms link). **The earlier per-block loss was
  integration, not codegen — confirmed.**
- Honest scope: static control flow only, trusted flat memory, no FP/atomics/
  syscalls beyond exit, tiny binaries. This is a codegen *ceiling* on
  translatable compute, NOT a deployable CPython AOT (that needs the full
  sandboxed binary-translator libriscv already is). The empirical case for
  the next rung: a whole-function / hot-trace Cranelift tier, not the
  per-block blanket.
- Report `docs/bench/m24-cranelift-aot.md`; raw data under `docs/bench/data/`.

## M24.4 — Cranelift pushed: linked exits + guest memory + AOT on real work — 2026-07-23

Goal: push the Cranelift tier with every technique that could help, measured
on real workloads (real CPython + real computations, no toys). Built and
validated three things:
- **Linked exits** (`x86_64::wrap_linked_body`): Cranelift blocks return an
  exit index and route through risky's budget-checked linked-exit shell, so
  hot blocks tail-chain instead of round-tripping the dispatch loop.
- **Guest memory** (`cranelift_backend::compile_direct_cranelift`): a direct
  Instr→CLIF path with inline ContigArena fast-window load/store checks; a
  miss flushes *precise* mid-block state (dirty regs, pc, partial instret) and
  bails to the interpreter (exit 2 → STOP_UNSUPPORTED). Lifts CPython clif
  coverage 45%→92%.
- **Size gate** `RISKY_CLIF_MIN_INSTRS` (default 8).
- **Correctness:** full workspace suite incl. differential + upstream RISC-V
  conformance ×3 engines passes with clif forced on **every** block
  (`=1`): **151 tests, 0 failures**.
- **AOT lab extended** to real multi-function C binaries: segment loading +
  `jal`/`jalr` PC-dispatch (`br_table` over leaders). Workloads `hash` (FNV-1a
  over 256 KiB, `noinline` call) and `matmul` (128³ integer).

Measured verdict (real workloads):
- **CPython: per-block Cranelift does NOT beat the stack-slot JIT** — best
  0.96× (min=32), worse below; coverage↑ ⇒ throughput↓. CPython is tiny-block
  + indirect-dispatch, so per-block boundary reload/spill dominates. Honest,
  decisive.
- **Linked exits DO win where structurally possible:** self-looping chunky
  block `mix` → **1.80×** (1899 vs 1058 MIPS) under the runtime JIT.
- **Whole-program AOT wins on real compute: 1.6–4.4×** (hash 3.2×, matmul
  1.6×, mix 4.3×, memsum 4.4×) — all verified vs risky's engines (identical a0).
- Synthesis: Cranelift's benefit scales with compilation-unit width. Per
  block → parity/loss on CPython. Whole program → up to 4.4×. The CPython
  path forward is a whole-function/trace tier (tracing JIT), for which the
  machinery (link-capable blocks, guest memory, whole-program translator) now
  exists. Report `docs/bench/m24-cranelift-pushed.md`.

## M24.5 — trace JIT: the AOT win, live — 2026-07-23

Built the whole-function/trace tier the M24.4 synthesis pointed to, and
measured it on real workloads.

- **Record** (`runtime::tracejit`, run-local — no struct changes): at a hot
  pc, interpret one iteration block-by-block, capturing each block + its
  recorded branch direction / indirect target, until it loops back (compile)
  or aborts (unsupported/syscall/too-long/not-a-loop). Records **through**
  `jalr`, so it traces across function returns the per-block linker can't.
- **Compile** (`risky_jit::trace::compile_trace`): the linear trace becomes
  ONE Cranelift function — 32 xregs as loop-carried SSA `Variable`s, each
  branch/indirect a **guard** that side-exits with exact state on
  misprediction, inline ContigArena fast-window loads/stores with precise
  fault side-exit, a real loop back-edge, an iteration budget.
- **Dispatch** (`run_jit`): opt-in via `RISKY_TRACE`; run the trace when its
  head is hit, else count hotness and form at the threshold.
- **Correctness:** full suite with tracing forced (threshold 2) — differential
  ref=fast=jit + upstream conformance ×3 (29 integration tests) 0 failures;
  plus 2 trace unit tests (memory-sum + fast-window-miss bail) vs a Rust
  oracle (accumulator, exact instret, resume pc).
- **Results (median MIPS, outputs verified equal):**
  - `callloop` (hot loop with a call → indirect `ret`): 557 → **5708 = 10.24×**.
  - `mix` (register recurrence): 1033 → **4391 = 4.25×** — the *same* factor as
    the offline AOT lab (4.3×), now achieved **at runtime**.
  - `matmul` 1.39×, `hash` 1.17×, `memsum` 1.03× (per-block already good).
  - **CPython** `sum(2M)` 341 → **130 = 0.38×**, `fib(28)` 341 → **133 = 0.39×**
    — *slower*. A single linear trace is the wrong shape: CPython's adaptive,
    data-dependent bytecode loop has no stable straight-line hot path, so
    guards thrash and recording cost dominates.
- **Decisive synthesis:** Cranelift's benefit = how much stable straight-line
  hot code fits one unit. Trace JIT delivers up to **10×** live on stable
  loops (and hits the AOT ceiling), but CPython escapes both per-block and
  single-trace tiers; only a trace-tree / meta-tracing design (PyPy-scale)
  could win there. Report `docs/bench/m24-cranelift-trace.md`.

## M24.6 — independent verification + blocker audit — 2026-07-24

Performed in the isolated `codex/verify-cranelift-results` worktree.

- Rebuilt CPython from a clean tree and found the prior fixture was `-Os`
  without computed gotos. Made the build reproducible and representative:
  static RV64 CPython 3.12.3, `-O3`, computed-goto dispatch.
- The new guest initially failed identically in ref/fast/JIT. Root cause was
  a real syscall ABI bug: risky wrote 144 bytes for RV64 `struct stat`;
  Linux RV64 uses 128 bytes. This overwrote CPython's adjacent saved `s2`.
  Fixed and pinned with a sentinel regression; computed-goto CPython now exits
  cleanly in all three engines with identical retired counts.
- Separated per-block Cranelift, trace profiling, trace-only, adaptive trace,
  and the old combined configuration. On computed-goto CPython the old
  combined setup reproduces at 0.20–0.40×, but trace-only is 0.33–0.64× and
  profiling alone costs 3–14%. The old number was accurate for the combined
  configuration, not a clean measurement of tracing.
- Added trace exit/compile/coverage counters, bounded recording, exact
  remaining-fuel iteration budgets, exact single-step tails, and adaptive
  low-value deoptimization. A 100,003-instruction regression now stops
  exactly at 100,003.
- The full feature suite exposed a host segfault: SparsePages could enter the
  direct Cranelift path even though its generated memory probes assume
  ContigArena layout. Restricted that path by backend; all eight sparse tests
  (including musl hello) now pass with `cranelift` enabled.
- Legacy CPython trace diagnostics show the actual failure mode:
  99.45% low-value exits, 118 installed traces, 3.49 MiB emitted, and
  1.42 seconds recording/compiling during a 2.36-second `sum(2M)` run.
- Added a bounds-guarded AOT mode. Flat bounds checks cost 26–29% on the
  memory-intensive hash/memsum cases; the prior unguarded AOT figures are
  codegen ceilings, not sandbox-equivalent throughput.
- Reproduced stable-region wins with fresh `n=5` samples: trace 8.47× on
  callloop and 3.59× on mix; AOT 1.54–11.96× depending on workload.
- Corrected the M24.5 conclusion: the current single-linear-trace policy is
  blocked on CPython, but "only PyPy-scale meta-tracing can win" was not
  established. Cheap sampling, benefit-driven admission, bounded code
  budgets, multi-exit regions, and static hot-function regions remain open.

Full report: `docs/bench/m24-cranelift-verification.md`; raw pinned-core data
is under `docs/bench/data/m24-cranelift-verification-*.txt`.
