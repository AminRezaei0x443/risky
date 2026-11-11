# Roadmap M18 → M21 — richer syscalls, threading, I/O, under the capability model

Captured 2026-07-21, after v0.1.0-rc1. Predecessor:
`docs/roadmap-m11-plus.md` (M11–M17 all landed or explicitly
deferred). This doc plans the syscall-surface growth the M16 audit
deliberately postponed until workloads demanded it — files, threads,
signals/timers, and nonblocking network I/O — with the sandboxing
design as a first-class part of each milestone, not a follow-up.

> **Status (2026-07-22, branch `milestones/m18-m22`):** the sandbox
> cores of M18–M21 (+ M22 assurance) are **implemented and tested** —
> see the per-milestone reports `docs/bench/m18…m21-*.md`,
> `docs/assurance.md`, and the timeline in `docs/worklog-m18-m22.md`.
> What is done: the confined VFS + file syscalls (M18), the
> deterministic thread scheduler (M19), the signal/timer state machine
> (M20), and mediated networking + polling (M21) — each as a
> fully-unit-tested library core with the security-critical logic
> covered. What is staged: threading the schedulers/state-machines
> into `Runtime`'s run loop and validating end-to-end against a real
> pthread/epoll guest, which needs the riscv64 cross-toolchain in CI
> (no local toolchain). Each report's "bottlenecks" section is explicit
> about the library-vs-guest-integration line.

## Design pillars (apply to every milestone below)

1. **No syscall without a policy story.** Every new syscall lands in
   the same commit as: its capability mapping (extending
   `syscall_required_cap` to argument-dependent checks where needed),
   its scope check, its audit event through `on_cap_check`, its
   deny/halt tests, and a row in a new `docs/syscalls.md` table
   (syscall → policy → cap → scope semantics). The M16 audit tracer
   remains the discovery tool; this roadmap is the implementation
   discipline.
2. **Rights attach to the fd, not the operation** (Capsicum-style).
   Capabilities are checked at *acquisition* (`openat`, `socket`,
   `clone`) exactly as M13.5 established; the resulting fd/thread
   carries a frozen rights mask (read/write/stat/…). Hot-path ops
   (`read`, `write`, `epoll_wait`) check the fd's rights — a bitmask
   test — never re-walk path patterns. This resolves the M13 "hot
   syscall paths need a fast path" risk by construction.
3. **Host-mediated, never host-passthrough.** Files go through the
   VFS mount table; network through a `Dialer`/`Resolver` the
   embedder controls; time through the `Cap::Time` clock; entropy
   through `Cap::Rng`. The host's own fds/sockets/paths never leak
   into the guest by default.
4. **Deterministic by default, real concurrency opt-in.** Guest
   threading arrives as *scheduled single-host-thread* execution
   (deterministic, replayable); timers can be instruction-count
   driven; entropy can be seeded. Wall-clock timers and host-parallel
   execution are explicit opt-ins, and host-parallelism is out of
   scope for this arc entirely.
5. **Validation-driven, workload-first.** Each milestone graduates by
   running a real workload that needs it (qjs `std` file scripts,
   MicroPython `_thread`, a pthread fixture, an epoll echo server)
   under the showdown harness, with the audit tracer proving zero
   ENOSYS and every boundary crossing logged.

---

## M18 — Files done right: VFS v2 + fd rights

**Goal:** the full everyday file-syscall family works against a
mount-table VFS with capability scoping enforced at open, and a
host-directory backend that cannot be escaped.

**Syscalls:** `fstat`/`fstatat`/`statx`, `faccessat`, `getdents64`,
`mkdirat`, `unlinkat`, `renameat2`, `ftruncate`, `pread64`/`pwrite64`,
`readv` (completing `writev`), `dup`/`dup3`, `fcntl`
(`F_GETFL`/`F_SETFL`/`F_DUPFD`), real `readlinkat`, virtual
`getcwd`/`chdir`, `umask` (bookkeeping). Deliberately absent:
`sendfile`, `io_uring`, xattrs — no workload driver yet.

**VFS v2:**
- **Mount table**: path prefix → backend. Backends: `InMemoryFs`
  (exists), **`HostDirFs`** (a real host directory, mediated),
  `ReadOnly<B>` wrapper, synthetic mounts (see M21 for `/dev`,
  `/proc`).
- **`HostDirFs` confinement is the security centerpiece**: all host
  resolution uses `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`
  relative to the mount's root fd (Linux ≥ 5.6; fallback:
  per-component `O_NOFOLLOW` walk). Guest-visible paths are
  lexically normalized before mount lookup; `..` cannot cross a
  mount root by construction, symlink targets resolve *inside* the
  sandbox root or fail, and TOCTOU renames can't redirect resolution
  outside the root because the kernel enforces RESOLVE_BENEATH.
  Escape-attempt tests (dot-dot, absolute symlinks, dirfd tricks,
  rename-during-walk) are part of the milestone's definition of done.
- **fd rights**: `Cap::File{paths, ops}` is consulted once at
  `openat`; the opened fd stores `FileOps` (+ append-only flag).
  `FileOps` grows `create`/`unlink` bits for the mutating syscalls.
  A read-only fd EPERMs `write`/`ftruncate` from the rights mask
  without touching the mediator.
- **Quotas**: `Limits` gains `max_open_fds` and per-mount
  written-byte quotas (the existing `output_byte_limit` stays
  stdout/stderr-specific).

**Success criteria:** qjs `std.loadFile`/`std.open` scripts and
MicroPython file I/O run under a `HostDirFs` mount scoped to a temp
dir; the escape-attempt suite EPERMs everywhere; `--audit` shows
every acquisition; syscall-heavy I/O bench (1 MiB in 4 KiB writes)
shows < 5 % overhead vs the pre-M18 handler.

---

## M19 — Guest threading: clone/futex on a deterministic scheduler

**Goal:** pthread-shaped guests (musl `pthread_create`) run with
many guest threads **multiplexed on one host thread** — keeping
`Runtime: Send`, keeping determinism, keeping every existing limit.

**Model — green threads, batch-boundary preemption:** the runtime
holds `Vec<GuestThread>` (each: `Cpu64`, state
Runnable/Blocked-on-futex/Sleeping/Exited). The scheduler preempts at
the **existing 256-instruction batch boundary** — the exact site
where fast/JIT engines already check limits — so thread switching
requires *no new JIT machinery*: the batch check gains one branch,
and a switch is "persist LimitState, swap Cpu64 pointer, resume."
Round-robin with a fixed quantum ⇒ scheduling is a pure function of
retired instructions ⇒ **fully deterministic and replayable**.

Because all guest threads execute on one host thread, sequential
consistency is trivial, the A-extension works unchanged, and the JIT
caches/`GuestMemory` need no `Sync` story. LR/SC reservations clear
on context switch (they already clear on ecall).

**Syscalls:** `clone` (the pthread flag-shape: `CLONE_VM | FS |
FILES | SIGHAND | THREAD | SETTLS | PARENT_SETTID |
CHILD_CLEARTID`; anything else → EINVAL), `futex` (`WAIT`, `WAKE`,
`WAIT_BITSET`, `WAKE_BITSET`; requeue variants when a workload
demands), `gettid`, `sched_yield`, thread-exit semantics (`exit` ends
the thread, `exit_group` the runtime), real `set_tid_address` +
`CHILD_CLEARTID` futex wake on exit, `get/set_robust_list` +
`membarrier` accept-and-record. Per-thread TLS via `CLONE_SETTLS`
(per-thread `tp`); thread stacks are guest `mmap`s (already work).

**Sandboxing:** new `Cap::Threads { max }` — default-deny like
everything else: un-granted `clone` → EPERM (soft) or `Halted`
(hard). The cumulative instruction/wall limits stay *global* across
all threads (one budget per Runtime — a plugin can't multiply its
cycles by spawning threads); `limit_state` grows per-thread retired
counters for attribution in the audit trail.

**Async host integration:** `run_slice` semantics extend naturally —
a slice runs the scheduler, not a single thread; "all threads
blocked on futexes" with no timer pending is a deadlock →
`RunOutcome::Trapped(Deadlock)` rather than a hang.

**Success criteria:** a musl pthread fixture (spawn/join, mutex
contention, condvar via futex) passes on ref/fast/jit with identical
deterministic output and thread interleavings across runs;
MicroPython built with `_thread` runs; showdown suite gains a
threaded workload; `Cap::Threads` denial and max-threads cap tested.

---

## M20 — Signals & timers (synthetic, scheduler-integrated)

**Goal:** the minimal signal machinery real runtimes actually use —
handler bookkeeping, self-directed delivery, and virtual timers —
without pretending to be a full POSIX signal implementation.

**Scope:**
- `rt_sigaction`/`rt_sigprocmask` become real bookkeeping (per-thread
  masks, per-process handlers).
- **Delivery points are batch boundaries** (same site as scheduling):
  pending signal → push a minimal signal frame, redirect PC to the
  handler, `rt_sigreturn` restores. Only self-directed signals exist
  (`kill`/`tkill`/`tgkill` to own pid/tids); there is no external
  process to signal.
- **Virtual timers**: `nanosleep`/`clock_nanosleep` block the thread
  with a deadline in the scheduler's timer queue; `setitimer`/
  `timer_create(SIGALRM)` fire as deliverable signals. Two clock
  drivers: wall-clock (gated by `Cap::Time` resolution) and
  **instruction-count clocks** — deterministic timers for replayable
  runs, selected via `Cap::Time { source }` growing alongside
  `RngSource`'s host/deterministic split.
- **Fault-to-signal opt-in**: a guest fault currently ends the run as
  `Trapped`. With an installed `SIGSEGV` handler *and* an explicit
  `RuntimeConfig` opt-in, convert to delivery instead. Default stays
  `Trapped` — safer for the host, no silent guest-side fault
  swallowing.

**Sandboxing:** signals are process-internal, so no new cap kind;
timer *resolution* rides `Cap::Time`; the audit trail records
deliveries (`on_signal` tracer hook). Signal-frame writes go through
normal checked guest-memory paths.

**Success criteria:** MicroPython `signal`-using scripts and a
CPython-style SIGALRM timeout pattern work; deterministic-clock runs
produce bit-identical interleavings; `wall_deadline` still wins over
any guest timer games.

---

## M21 — Nonblocking I/O, polling, and mediated networking

**Goal:** event-loop guests (an epoll echo server, qjs `os.setReadHandler`
style code) run against sandboxed descriptors, and the host's async
runtime can park a Runtime whose guest is waiting on I/O.

**Scope:**
- **In-sandbox plumbing first**: `pipe2`, `eventfd2`, `O_NONBLOCK`
  via `fcntl`, `epoll_create1`/`epoll_ctl`/`epoll_pwait`, `ppoll`
  mapped onto the same poller core. These need no new caps (pipes/
  eventfds are guest-internal).
- **Network, mediated**: `socket`/`connect`/`bind`/`listen`/
  `accept4`/`sendto`/`recvfrom`/`shutdown` + minimal
  `get/setsockopt`. Enforcement happens at acquisition:
  `connect`/`bind` parse the guest sockaddr and check it against
  `Cap::Net{dial, listen}` (`NetTarget::Host/Cidr/Any` finally gets
  its enforcement); the connected fd carries send/recv rights.
  Actual traffic flows through a **`Dialer` trait** the embedder
  supplies (default: deny-all; a `HostDialer` feature does real
  sockets) — so "network" can be a mock, a proxy, or the real thing.
- **DNS is explicit, not accidental**: musl resolves via UDP:53,
  which would smuggle name resolution past host-name-based caps. A
  **`Resolver` hook** intercepts the resolv path (VFS-provided
  `/etc/resolv.conf` pointing at a virtual resolver address the
  `Dialer` routes to the embedder's resolver). Name-scoped
  `NetTarget::Host` checks happen on the *name*, pre-resolution.
- **Virtual `/dev` + `/proc` mounts** (VFS backends from M18):
  `/dev/urandom` (`Cap::Rng`-gated, host-entropy or seeded),
  `/dev/null`/`zero`, `/proc/self/maps` synthesized from the real
  layout, minimal `/proc/cpuinfo`.
- **Async bridge**: when every guest thread is blocked on I/O, the
  experimental `run_slice` returns a new `Slice::IoWait` carrying the
  host-pollable readiness set, so a tokio-style host parks the
  Runtime and resumes it on readiness — this is the piece that makes
  M12.4's async layer genuinely useful, and the likely trigger for
  graduating `experimental-async`.
- **Limits**: bytes-in/bytes-out counters and connection-count caps
  join `Limits`; all traffic shows up in the audit trail.

**Success criteria:** a guest epoll echo server serves traffic
through a mock `Dialer` in tests; `Cap::Net` scope denials (wrong
host/port) EPERM + audit correctly; a qjs script doing timed I/O
multiplexes with other runtimes on one tokio thread via
`Slice::IoWait`; DNS cannot bypass name-scoped caps.

---

## Sequencing rationale & sizing

Files → threads → signals → net. Files unblock the most real
workloads immediately and establish the fd-rights model everything
else reuses; threads are self-contained and unlock the runtimes'
richer builds; signals depend on the scheduler's delivery points;
networking is the largest new attack surface and deserves the most
mature capability machinery underneath it (and pairs with the async
work).

Rough sizes (single-developer): M18 ≈ 2–3 weeks (the confinement
tests are half the work), M19 ≈ 3–4 weeks (scheduler + JIT batch
integration + fixtures), M20 ≈ 1–2 weeks, M21 ≈ 3–4 weeks
(poller + dialer + async bridge). Each lands milestone-by-milestone
with its own bench/report doc, per house style.

## Standing risks

- **Fixture toolchain**: pthread/epoll fixtures need the riscv64
  musl cross toolchain in CI (local hosts don't have it) — same CI
  dependency as the existing `elfs/` rebuilds.
- **Scope creep via POSIX completionism**: the audit tracer stays the
  gatekeeper — implement what a real workload's trace shows, stub
  the rest loudly (`-ENOSYS` + audit event), document in
  `syscalls.md`.
- **JIT interaction**: batch-boundary preemption/delivery must be
  exercised under the JIT on both arches from day one (the
  conformance + differential harnesses extend to threaded fixtures);
  anything that only works on the interpreters doesn't count as
  landed.
- **Determinism claims**: once threads + timers exist, "deterministic
  by default" must be tested, not asserted — identical-interleaving
  tests run in CI on every engine.

---

## After this arc

Assurance/formal-verification, gas metering, and an optimizing
Cranelift JIT tier are planned in **`docs/roadmap-m22-m24.md`** —
each grounded in a probe already in-tree (`tests/gas_probe.rs`,
`tests/cap_properties.rs`, `lab/cranelift-draft/`).
