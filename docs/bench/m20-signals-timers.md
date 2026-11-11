# M20 — signals & virtual timers — report

**Goal:** the minimal signal machinery real runtimes use — handler
bookkeeping, self-directed delivery, and virtual timers — without a full
POSIX implementation.

## What landed

`risky-runtime::signals` — a pure state machine (like M19's scheduler)
so delivery logic is exhaustively testable. Delivery decisions are made
at *batch boundaries* (the same site the scheduler preempts and the
engines check limits), so a `SignalState` step is exactly what the run
loop consults once per batch.

- **`SignalState`**: per-process handler table + per-thread blocked mask
  + pending set. `sigaction` / `set_mask` / `block` / `unblock` /
  `raise` / `next_delivery` / `sigreturn`.
- **Delivery ordering**: lowest-numbered deliverable pending signal
  first (Linux orders standard signals by number); a blocked signal
  stays pending.
- **Handler masking + sigreturn**: delivering a handler blocks its mask
  *plus the signal itself* and stacks the prior mask; `sigreturn`
  restores it.
- **Uncatchable signals**: `SIGKILL`/`SIGSTOP` can't be caught, ignored,
  or blocked (Linux semantics).
- **`VirtualTimer`**: driven by the instruction-count clock (not wall
  time) — `arm(now, delay, interval)` fires `SIGALRM` at the deadline,
  re-arming if periodic. Deterministic timers for replayable runs.
- **Fault→SIGSEGV opt-in**: with a `SIGSEGV` handler installed a guest
  fault can become a delivery; without one it requests terminate — the
  safe default (no silent guest-side fault swallowing).

## Numbers / evidence — 9 tests, all green

| Property | Test |
| --- | --- |
| Blocking | blocked signal stays pending; unblock delivers it |
| Ignore | `SIG_IGN` drops the signal, never pends |
| Default fatal | pending default-action signal → `Terminate(sig)` |
| Ordering | SIGINT (2) delivered before SIGSEGV (11) |
| Handler mask + sigreturn | handler blocks its mask + itself; sigreturn restores → previously-blocked signal then delivers |
| Uncatchable | SIGKILL/SIGSTOP can't be caught/ignored/blocked |
| Virtual timer | fires at the instruction-clock deadline; one-shot vs periodic re-arm |
| Timer → SIGALRM → handler | end-to-end timer-driven delivery |
| Fault→SIGSEGV | opt-in delivery with handler; terminate without |

## Insights

- **Delivery at the batch boundary makes signals free on the hot path.**
  The run loop already stops every quantum for limit/scheduler checks;
  consulting `next_delivery()` there adds one masked-bitset test. No
  per-instruction signal checking.
- **Instruction-count timers keep determinism.** `VirtualTimer` fires on
  the same monotonic tick the M19 scheduler advances, so a timer-driven
  guest is bit-replayable — the property the M23 consensus mode needs.
- **The safe default is "terminate, not swallow."** Fault→signal
  conversion is opt-in *and* requires an installed handler; a guest that
  faults without handling it still dies loudly (`Trapped`), so the host
  never silently continues past a fault.

## Bottlenecks / decisions

- **No guest to raise real signals** (no toolchain) → the state machine
  is driven directly, which tests every delivery/masking/timer rule.
  Wiring into `Runtime` is: consult `next_delivery()` at the batch
  boundary, on `Ok` push a minimal signal frame + redirect PC to
  `handler_pc`, map `rt_sigreturn` → `sigreturn()`. Mechanical, but the
  frame layout wants a guest to validate, so it stages behind the same
  fixture CI leg as M19.
- **Self-directed only**: `kill`/`tkill`/`tgkill` to own pid/tids — by
  design there is no external process, so cross-process signalling is
  out of scope (documented, not a gap).
