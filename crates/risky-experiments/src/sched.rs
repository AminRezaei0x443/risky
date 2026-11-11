//! M19 — deterministic green-thread scheduler.
//!
//! Guest threads (`clone`-spawned, pthread-shaped) are multiplexed on
//! **one host thread**, preempted at a fixed instruction quantum — the
//! same batch boundary the fast/JIT engines already use for limit
//! checks. Round-robin with a fixed quantum makes the schedule a pure
//! function of retired instructions ⇒ **fully deterministic and
//! replayable**, and the whole thing runs `!Sync` with no cross-thread
//! memory model to reason about.
//!
//! This module is the scheduler **protocol**, modeled independently of
//! CPU execution so it is exhaustively testable (and is the artifact
//! the M22 TLA+ spec mirrors). A thread's behavior is a script of
//! [`Action`]s; [`Scheduler::run`] interprets them against a shared
//! futex word-map, producing a deterministic trace. In the full runtime
//! each `Action` corresponds to a slice of real guest execution
//! (`Compute` = instructions retired between syscalls; `FutexWait` etc.
//! = the guest's `futex`/`clone`/`exit` syscalls). The coordination
//! logic — round-robin, futex wait/wake, deadlock detection, the global
//! instruction budget shared across threads — is identical either way.

use std::collections::VecDeque;

/// Guest thread id (the `clone`/`gettid` value; main thread is 1).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Tid(
    /// The raw thread id value.
    pub u32,
);

/// One step of a thread's behavior. In the real runtime these are the
/// boundaries between guest syscalls; here they are scripted so the
/// scheduler is testable in isolation.
#[derive(Clone, Debug)]
pub enum Action {
    /// Retire `n` guest instructions of pure computation.
    Compute(u64),
    /// `futex(addr, FUTEX_WAIT, val)` — block iff `mem[addr] == val`.
    FutexWait {
        /// Guest futex word address.
        addr: u64,
        /// Value the caller expects; blocks only if it still matches.
        val: u64,
    },
    /// `futex(addr, FUTEX_WAKE, count)` — wake up to `count` waiters on
    /// `addr`. First sets `mem[addr] = new` so a racing waiter sees the
    /// updated word (models the store-then-wake pattern).
    FutexWake {
        /// Guest futex word address.
        addr: u64,
        /// New value stored before waking (the store-then-wake pattern).
        new: u64,
        /// Maximum number of waiters to wake.
        count: u32,
    },
    /// `sched_yield` — go to the back of the run queue.
    Yield,
    /// Sleep for `ticks` scheduler ticks (nanosleep, instruction-clock).
    Sleep {
        /// Scheduler ticks to sleep before becoming runnable again.
        ticks: u64,
    },
    /// `clone` — spawn a child thread running `program`. The child's
    /// `CHILD_CLEARTID` futex word is `clear_tid` (woken on child exit).
    Spawn {
        /// The child thread's action script.
        program: Vec<Action>,
        /// Optional `CHILD_CLEARTID` futex word, zeroed+woken on exit.
        clear_tid: Option<u64>,
    },
    /// `exit` — this thread ends with `code`. Its `clear_tid` futex (if
    /// any) is zeroed and woken (models `pthread_join`).
    Exit {
        /// Thread exit code (the main thread's becomes the run outcome).
        code: i32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Runnable,
    Blocked { addr: u64 },
    Sleeping { until: u64 },
    Exited(i32),
}

struct Thread {
    tid: Tid,
    state: State,
    program: VecDeque<Action>,
    retired: u64,
    clear_tid: Option<u64>,
}

/// How a [`Scheduler::run`] terminated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// All threads exited. Carries the main thread's (tid 1) exit code.
    AllExited(i32),
    /// The global instruction budget was reached.
    BudgetExhausted,
    /// Every live thread is blocked on a futex and no timer is pending —
    /// a genuine deadlock, surfaced instead of hanging.
    Deadlock,
}

/// A single trace event, for determinism assertions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// Thread that produced the event.
    pub tid: Tid,
    /// What happened.
    pub kind: EventKind,
    /// Cumulative instructions retired across all threads at this point.
    pub global_retired: u64,
}

/// The kind of a scheduler [`Event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// Retired the carried number of instructions.
    Ran(u64),
    /// Blocked on the carried futex address.
    Blocked(u64),
    /// Woken on the carried futex address.
    Woke(u64),
    /// Slept for the carried number of ticks.
    Slept(u64),
    /// Spawned the carried child tid.
    Spawned(Tid),
    /// Called `sched_yield`.
    Yielded,
    /// Exited with the carried code.
    Exited(i32),
}

/// The deterministic green-thread scheduler.
pub struct Scheduler {
    threads: Vec<Thread>,
    /// Round-robin run queue of runnable tids (indices into `threads`).
    runq: VecDeque<usize>,
    /// Shared futex word map (`addr -> value`).
    mem: std::collections::BTreeMap<u64, u64>,
    /// Instructions per quantum before preemption.
    quantum: u64,
    /// Global budget across ALL threads (0 = unlimited). A plugin can't
    /// multiply its cycles by spawning threads — one budget per runtime.
    budget: u64,
    /// Cumulative instructions retired across all threads.
    global_retired: u64,
    /// Monotonic scheduler tick (advances when the run queue stalls on
    /// sleepers — the instruction-count clock).
    tick: u64,
    next_tid: u32,
    trace: Vec<Event>,
}

impl Scheduler {
    /// Build a scheduler whose main thread (tid 1) runs `main_program`.
    /// `quantum` instructions run before preemption; `budget` caps total
    /// retired across all threads (0 = unlimited).
    #[must_use]
    pub fn new(main_program: Vec<Action>, quantum: u64, budget: u64) -> Self {
        let main = Thread {
            tid: Tid(1),
            state: State::Runnable,
            program: main_program.into(),
            retired: 0,
            clear_tid: None,
        };
        let mut runq = VecDeque::new();
        runq.push_back(0);
        Self {
            threads: vec![main],
            runq,
            mem: std::collections::BTreeMap::new(),
            quantum,
            budget,
            global_retired: 0,
            tick: 0,
            next_tid: 2,
            trace: Vec::new(),
        }
    }

    /// Preset a futex word (e.g. a mutex initialized locked).
    pub fn set_word(&mut self, addr: u64, val: u64) {
        self.mem.insert(addr, val);
    }

    /// The recorded event trace (determinism + fairness assertions).
    #[must_use]
    pub fn trace(&self) -> &[Event] {
        &self.trace
    }

    /// Total instructions retired across all threads.
    #[must_use]
    pub fn global_retired(&self) -> u64 {
        self.global_retired
    }

    /// Per-thread retired counts, sorted by tid (audit attribution).
    #[must_use]
    pub fn per_thread_retired(&self) -> Vec<(Tid, u64)> {
        let mut v: Vec<_> = self.threads.iter().map(|t| (t.tid, t.retired)).collect();
        v.sort_by_key(|(t, _)| *t);
        v
    }

    fn record(&mut self, tid: Tid, kind: EventKind) {
        self.trace.push(Event {
            tid,
            kind,
            global_retired: self.global_retired,
        });
    }

    fn idx_of(&self, tid: Tid) -> usize {
        self.threads.iter().position(|t| t.tid == tid).unwrap()
    }

    /// Wake up to `count` threads blocked on `addr`. Returns how many
    /// were woken. Woken threads go to the back of the run queue in tid
    /// order (deterministic).
    fn wake(&mut self, addr: u64, count: u32) -> u32 {
        let mut woken = 0u32;
        let mut to_wake: Vec<usize> = self
            .threads
            .iter()
            .enumerate()
            .filter(|(_, t)| t.state == State::Blocked { addr })
            .map(|(i, _)| i)
            .collect();
        to_wake.sort_by_key(|&i| self.threads[i].tid);
        for i in to_wake {
            if woken >= count {
                break;
            }
            self.threads[i].state = State::Runnable;
            self.runq.push_back(i);
            let tid = self.threads[i].tid;
            self.record(tid, EventKind::Woke(addr));
            woken += 1;
        }
        woken
    }

    /// Run to completion (or budget/deadlock). Deterministic.
    pub fn run(&mut self) -> Outcome {
        loop {
            // Pick the next runnable thread.
            let Some(cur) = self.runq.pop_front() else {
                // No runnable thread. If any are sleeping, advance the
                // clock to the earliest wakeup. Otherwise it's a
                // deadlock (all blocked) or everyone exited.
                let earliest = self
                    .threads
                    .iter()
                    .filter_map(|t| match t.state {
                        State::Sleeping { until } => Some(until),
                        _ => None,
                    })
                    .min();
                if let Some(until) = earliest {
                    self.tick = self.tick.max(until);
                    // Wake all sleepers due by now.
                    for i in 0..self.threads.len() {
                        if let State::Sleeping { until } = self.threads[i].state {
                            if until <= self.tick {
                                self.threads[i].state = State::Runnable;
                                self.runq.push_back(i);
                            }
                        }
                    }
                    continue;
                }
                // Nobody runnable, nobody sleeping.
                if self
                    .threads
                    .iter()
                    .all(|t| matches!(t.state, State::Exited(_)))
                {
                    let code = self.threads[self.idx_of(Tid(1))]
                        .state
                        .exit_code()
                        .unwrap_or(0);
                    return Outcome::AllExited(code);
                }
                return Outcome::Deadlock;
            };

            if !matches!(self.threads[cur].state, State::Runnable) {
                continue; // stale run-queue entry (already blocked/exited)
            }

            // Run one quantum of this thread's action stream.
            let mut used = 0u64;
            loop {
                if self.budget != 0 && self.global_retired >= self.budget {
                    return Outcome::BudgetExhausted;
                }
                let Some(action) = self.threads[cur].program.front().cloned() else {
                    // Program ran out with no explicit Exit — treat as exit(0).
                    self.threads[cur].state = State::Exited(0);
                    let tid = self.threads[cur].tid;
                    self.handle_exit(cur, 0);
                    self.record(tid, EventKind::Exited(0));
                    break;
                };
                match action {
                    Action::Compute(n) => {
                        self.threads[cur].program.pop_front();
                        // Clamp to the remaining budget so accounting is exact.
                        let n = if self.budget != 0 {
                            n.min(self.budget - self.global_retired)
                        } else {
                            n
                        };
                        self.threads[cur].retired += n;
                        self.global_retired += n;
                        used += n;
                        let tid = self.threads[cur].tid;
                        self.record(tid, EventKind::Ran(n));
                        if used >= self.quantum {
                            // Preempt: back of the queue.
                            self.runq.push_back(cur);
                            break;
                        }
                    }
                    Action::Yield => {
                        self.threads[cur].program.pop_front();
                        let tid = self.threads[cur].tid;
                        self.record(tid, EventKind::Yielded);
                        self.runq.push_back(cur);
                        break;
                    }
                    Action::FutexWait { addr, val } => {
                        self.threads[cur].program.pop_front();
                        let cur_val = self.mem.get(&addr).copied().unwrap_or(0);
                        if cur_val == val {
                            // Condition holds → block.
                            self.threads[cur].state = State::Blocked { addr };
                            let tid = self.threads[cur].tid;
                            self.record(tid, EventKind::Blocked(addr));
                            break;
                        }
                        // else: value already changed → don't block (no
                        // lost wakeup); fall through to next action.
                    }
                    Action::FutexWake { addr, new, count } => {
                        self.threads[cur].program.pop_front();
                        self.mem.insert(addr, new);
                        self.wake(addr, count);
                        // waker keeps running within its quantum
                    }
                    Action::Sleep { ticks } => {
                        self.threads[cur].program.pop_front();
                        let until = self.tick + ticks;
                        self.threads[cur].state = State::Sleeping { until };
                        let tid = self.threads[cur].tid;
                        self.record(tid, EventKind::Slept(ticks));
                        break;
                    }
                    Action::Spawn { program, clear_tid } => {
                        self.threads[cur].program.pop_front();
                        let tid = Tid(self.next_tid);
                        self.next_tid += 1;
                        let child = Thread {
                            tid,
                            state: State::Runnable,
                            program: program.into(),
                            retired: 0,
                            clear_tid,
                        };
                        let cidx = self.threads.len();
                        self.threads.push(child);
                        self.runq.push_back(cidx);
                        let parent = self.threads[cur].tid;
                        self.record(parent, EventKind::Spawned(tid));
                    }
                    Action::Exit { code } => {
                        self.threads[cur].program.pop_front();
                        self.threads[cur].state = State::Exited(code);
                        let tid = self.threads[cur].tid;
                        self.handle_exit(cur, code);
                        self.record(tid, EventKind::Exited(code));
                        break;
                    }
                }
            }
        }
    }

    /// On thread exit, zero + wake its CHILD_CLEARTID futex (pthread_join).
    fn handle_exit(&mut self, idx: usize, _code: i32) {
        if let Some(addr) = self.threads[idx].clear_tid {
            self.mem.insert(addr, 0);
            self.wake(addr, u32::MAX);
        }
    }
}

impl State {
    fn exit_code(&self) -> Option<i32> {
        match self {
            State::Exited(c) => Some(*c),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tids(events: &[Event]) -> Vec<u32> {
        events.iter().map(|e| e.tid.0).collect()
    }

    #[test]
    fn single_thread_runs_to_exit() {
        let mut s = Scheduler::new(vec![Action::Compute(100), Action::Exit { code: 7 }], 256, 0);
        assert_eq!(s.run(), Outcome::AllExited(7));
        assert_eq!(s.global_retired(), 100);
    }

    #[test]
    fn round_robin_is_fair_and_deterministic() {
        // Main spawns two children that each compute in small chunks;
        // with a 10-instruction quantum they interleave round-robin.
        let child = || {
            vec![
                Action::Compute(10),
                Action::Compute(10),
                Action::Compute(10),
                Action::Exit { code: 0 },
            ]
        };
        let prog = vec![
            Action::Spawn {
                program: child(),
                clear_tid: None,
            },
            Action::Spawn {
                program: child(),
                clear_tid: None,
            },
            Action::Compute(10),
            Action::Compute(10),
            Action::Compute(10),
            Action::Exit { code: 0 },
        ];
        let run = || {
            let mut s = Scheduler::new(prog.clone(), 10, 0);
            let out = s.run();
            (out, tids(s.trace()), s.per_thread_retired())
        };
        let (o1, t1, r1) = run();
        let (_o2, t2, r2) = run();
        assert_eq!(o1, Outcome::AllExited(0));
        // Determinism: identical trace + per-thread retirement across runs.
        assert_eq!(t1, t2, "interleaving must be identical across runs");
        assert_eq!(r1, r2);
        // Fairness: all three threads did equal work (30 each).
        assert_eq!(r1, vec![(Tid(1), 30), (Tid(2), 30), (Tid(3), 30)]);
        // The interleaving actually alternated (not thread 1 to completion).
        assert!(
            t1.windows(2).any(|w| w[0] != w[1]),
            "threads must interleave"
        );
    }

    #[test]
    fn futex_wait_wake_no_lost_wakeup() {
        // Child waits on addr=0x10 for val=1; main flips it to 0 and wakes.
        let child = vec![
            Action::FutexWait { addr: 0x10, val: 1 },
            Action::Compute(5),
            Action::Exit { code: 0 },
        ];
        let main = vec![
            Action::Spawn {
                program: child,
                clear_tid: None,
            },
            Action::Yield, // let child block first
            Action::FutexWake {
                addr: 0x10,
                new: 0,
                count: 1,
            }, // store 0, wake
            Action::Compute(5),
            Action::Exit { code: 0 },
        ];
        let mut s = Scheduler::new(main, 256, 0);
        s.set_word(0x10, 1); // condition holds → child will block
        assert_eq!(s.run(), Outcome::AllExited(0));
        // The child must have blocked then woken then finished.
        let kinds: Vec<_> = s
            .trace()
            .iter()
            .map(|e| (e.tid.0, e.kind.clone()))
            .collect();
        assert!(kinds.contains(&(2, EventKind::Blocked(0x10))));
        assert!(kinds.contains(&(2, EventKind::Woke(0x10))));
        assert!(kinds.contains(&(2, EventKind::Exited(0))));
    }

    #[test]
    fn futex_wait_value_already_changed_does_not_block() {
        // If the futex word no longer equals the expected value, WAIT is
        // a no-op — the classic lost-wakeup guard.
        let main = vec![
            Action::FutexWait { addr: 0x20, val: 1 }, // mem[0x20]=0 != 1 → no block
            Action::Exit { code: 3 },
        ];
        let mut s = Scheduler::new(main, 256, 0);
        // no set_word → mem[0x20] defaults to 0
        assert_eq!(s.run(), Outcome::AllExited(3));
        assert!(
            !s.trace()
                .iter()
                .any(|e| matches!(e.kind, EventKind::Blocked(_)))
        );
    }

    #[test]
    fn all_blocked_is_deadlock_not_hang() {
        // Two threads each wait on a futex nobody wakes.
        let child = vec![
            Action::FutexWait { addr: 0x30, val: 1 },
            Action::Exit { code: 0 },
        ];
        let main = vec![
            Action::Spawn {
                program: child,
                clear_tid: None,
            },
            Action::FutexWait { addr: 0x30, val: 1 },
            Action::Exit { code: 0 },
        ];
        let mut s = Scheduler::new(main, 256, 0);
        s.set_word(0x30, 1);
        assert_eq!(s.run(), Outcome::Deadlock);
    }

    #[test]
    fn global_budget_shared_across_threads() {
        // Two threads that would each retire 1000; a 500 global budget
        // must bind across BOTH, not per-thread.
        let child = vec![Action::Compute(1000), Action::Exit { code: 0 }];
        let main = vec![
            Action::Spawn {
                program: child,
                clear_tid: None,
            },
            Action::Compute(1000),
            Action::Exit { code: 0 },
        ];
        let mut s = Scheduler::new(main, 100, 500);
        assert_eq!(s.run(), Outcome::BudgetExhausted);
        assert_eq!(
            s.global_retired(),
            500,
            "budget binds across all threads, exact"
        );
    }

    #[test]
    fn join_via_clear_tid_futex_wakes_waiter() {
        // Main spawns a child with clear_tid=0x40 and waits on it
        // (pthread_join). Child exits → clear_tid zeroed + woken.
        let child = vec![Action::Compute(5), Action::Exit { code: 0 }];
        let main = vec![
            Action::Spawn {
                program: child,
                clear_tid: Some(0x40),
            },
            Action::Yield,
            // join: wait while the tid word is still non-zero.
            Action::FutexWait { addr: 0x40, val: 1 },
            Action::Compute(1),
            Action::Exit { code: 0 },
        ];
        let mut s = Scheduler::new(main, 3, 0);
        s.set_word(0x40, 1); // child "tid" written by clone
        assert_eq!(s.run(), Outcome::AllExited(0));
        // main must have woken on the clear_tid futex after child exit.
        assert!(
            s.trace()
                .iter()
                .any(|e| e.tid == Tid(1) && e.kind == EventKind::Woke(0x40))
        );
    }

    #[test]
    fn sleep_advances_the_instruction_clock() {
        let main = vec![
            Action::Sleep { ticks: 50 },
            Action::Compute(1),
            Action::Exit { code: 0 },
        ];
        let mut s = Scheduler::new(main, 256, 0);
        // Single thread sleeping then no runnable → clock advances to
        // wake it rather than deadlocking.
        assert_eq!(s.run(), Outcome::AllExited(0));
    }
}
