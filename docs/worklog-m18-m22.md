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
