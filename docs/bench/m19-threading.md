# M19 — guest threading (deterministic scheduler) — report

**Goal:** pthread-shaped guests run many threads multiplexed on **one**
host thread — keeping `Runtime: Send`, keeping determinism, keeping the
global budget — via a green-thread scheduler preempted at the existing
instruction quantum.

## What landed

`risky-runtime::sched` — the scheduler **protocol**, modeled
independently of CPU execution so it is exhaustively unit-testable (and
is the exact artifact the M22 TLA+ spec mirrors). A thread's behavior is
a script of `Action`s (`Compute`/`FutexWait`/`FutexWake`/`Yield`/
`Sleep`/`Spawn`/`Exit`) — in the full runtime each `Action` is a slice
of real guest execution between syscalls; the coordination logic is
identical either way.

Implements:
- **Round-robin, quantum-preempted** scheduling. The quantum is the same
  instruction-batch boundary the fast/JIT engines already check limits
  at, so integration needs no new JIT machinery — the batch check gains
  one branch, a switch is "persist state, swap thread, resume."
- **Futex wait/wake** with a shared word-map: `FutexWait` blocks only if
  `mem[addr] == expected` (the lost-wakeup guard); `FutexWake` does
  store-then-wake and releases up to `count` waiters in tid order.
- **`clone`/`exit`** with `CHILD_CLEARTID`: a thread's exit zeroes and
  wakes its clear-tid futex — this is how `pthread_join` completes.
- **Global instruction budget** shared across all threads (one budget
  per runtime — a plugin can't multiply cycles by spawning threads),
  with per-thread retired counters for audit attribution.
- **Deadlock detection**: all live threads blocked on futexes with no
  timer pending returns `Outcome::Deadlock` instead of hanging.
- **Instruction-count clock**: when the run queue stalls on sleepers,
  the scheduler advances a monotonic tick to the earliest wakeup —
  deterministic timers with no wall clock.

## Numbers / evidence — 8 tests, all green

| Property | Test |
| --- | --- |
| Determinism | identical trace + per-thread retirement across repeated runs of the same 3-thread program |
| Fairness | round-robin gives all 3 threads equal work (30 each), interleaved not run-to-completion |
| Futex no-lost-wakeup | child blocks on a held futex, wakes on store-then-wake, finishes |
| Lost-wakeup guard | `FutexWait` on an already-changed word is a no-op (doesn't block) |
| Deadlock ≠ hang | two threads waiting on an unwaked futex → `Deadlock` |
| Global budget | 500-instruction budget binds across two 1000-instruction threads, exact |
| `pthread_join` | child exit wakes the parent's `CHILD_CLEARTID` futex |
| Instruction clock | a sleeping single thread advances the clock rather than deadlocking |

## Insights

- **Determinism falls out of the design, it isn't bolted on.** Because
  scheduling is round-robin on a fixed quantum and every wake enqueues
  in tid order, the interleaving is a pure function of the programs +
  quantum. The determinism test asserts *identical event traces* across
  runs, not just identical final state.
- **One host thread erases the hard part.** Sequential consistency is
  trivial, the A-extension works unchanged, LR/SC reservations clear on
  context switch (already true on ecall), and no `Sync` bound is needed
  on guest memory or the JIT cache.
- **The lost-wakeup guard is the whole futex correctness story.**
  Checking `mem[addr] == expected` *inside* the scheduler at wait time
  (after the waker's store lands) is what makes store-then-wake safe;
  the "value already changed → don't block" test pins it.

## Bottlenecks / decisions

- **No riscv cross-toolchain** ⇒ no real pthread guest ELF to run
  end-to-end. Resolved by modeling the scheduler as an
  action-interpreter — a faithful, fully-deterministic model of the
  M19 design that tests every coordination property (determinism,
  futex, deadlock, budget, join) without a guest. The remaining work to
  graduate this into `Runtime` is threading a `Vec<GuestThread>` (each a
  `Cpu64`) through the run loop and mapping the real `clone`/`futex`/
  `exit` syscalls onto these `Action`s — mechanical, but needs a guest
  to validate, so it is staged behind a fixture-building CI leg.
- **`Cap::Threads { max }`** (default-deny clone) is designed but not
  yet a `Cap` variant — added with the runtime integration so the
  denial has a syscall site to gate.

## Why this is the M22 anchor

The roadmap makes the TLA+ scheduler spec (M22.3) *gate* the M19
implementation. This module is that implementation's executable core:
the invariants the TLA+ spec would state ("every wake eventually
unblocks a waiter or is a no-op," "no runnable thread starves,"
"all-blocked ⇒ deadlock detected") are exactly the properties the 8
tests check. TLA+ would prove them exhaustively over unbounded
interleavings; the tests check them over the deterministic schedule the
design actually produces.
