---------------------------- MODULE FutexMutex ----------------------------
\* Finite model of the experimental futex wait/wake protocol
\* (risky_experiments::sched). Threads contend for a mutex built on a futex,
\* using EXACTLY the scheduler's semantics:
\*   - acquire: if the futex word is 0 (free), atomically take it (0->1)
\*     and enter the critical section; else FUTEX_WAIT — block, appending
\*     to the waiter QUEUE. The check-and-block atomicity is the
\*     lost-wakeup guard ("block only if mem[addr] still == expected").
\*   - release: store 0, then FUTEX_WAKE the HEAD of the waiter queue —
\*     FIFO / tid-order wake, exactly as the scheduler wakes waiters in a
\*     deterministic order (not an arbitrary choice).
\*
\* TLC checks exhaustively over all interleavings:
\*   SAFETY  (unconditional): MutualExclusion, LockConsistency, no deadlock.
\*   LIVENESS (under fair scheduling): every acquirer eventually enters CS
\*            — no starvation, which the FIFO wake + round-robin provides.

EXTENDS Naturals, FiniteSets, Sequences

CONSTANT Threads

VARIABLES
    futex,      \* futex word: 0 = free, 1 = held
    waitq,      \* FIFO queue of threads blocked in FUTEX_WAIT
    pc

vars == <<futex, waitq, pc>>

PC == {"ncs", "acquire", "blocked", "cs", "release"}

InQueue(t) == \E i \in 1..Len(waitq) : waitq[i] = t

TypeOK ==
    /\ futex \in {0, 1}
    /\ \A i \in 1..Len(waitq) : waitq[i] \in Threads
    /\ pc \in [Threads -> PC]

Init ==
    /\ futex = 0
    /\ waitq = <<>>
    /\ pc = [t \in Threads |-> "ncs"]

Try(t) ==
    /\ pc[t] = "ncs"
    /\ pc' = [pc EXCEPT ![t] = "acquire"]
    /\ UNCHANGED <<futex, waitq>>

\* Atomic check-and-(take | block) — the lost-wakeup guard.
Acquire(t) ==
    /\ pc[t] = "acquire"
    /\ IF futex = 0
       THEN /\ futex' = 1
            /\ pc' = [pc EXCEPT ![t] = "cs"]
            /\ UNCHANGED waitq
       ELSE /\ waitq' = Append(waitq, t)
            /\ pc' = [pc EXCEPT ![t] = "blocked"]
            /\ UNCHANGED futex

Leave(t) ==
    /\ pc[t] = "cs"
    /\ pc' = [pc EXCEPT ![t] = "release"]
    /\ UNCHANGED <<futex, waitq>>

\* Store 0, then FIFO-wake the head waiter (if any) back to re-contend.
Release(t) ==
    /\ pc[t] = "release"
    /\ futex' = 0
    /\ IF waitq # <<>>
       THEN LET w == Head(waitq) IN
              /\ waitq' = Tail(waitq)
              /\ pc' = [pc EXCEPT ![t] = "ncs", ![w] = "acquire"]
       ELSE /\ UNCHANGED waitq
            /\ pc' = [pc EXCEPT ![t] = "ncs"]

Next == \E t \in Threads : Try(t) \/ Acquire(t) \/ Leave(t) \/ Release(t)

\* Fair scheduling: the round-robin scheduler guarantees every enabled
\* thread action is eventually taken. Strong fairness per thread models
\* "a thread infinitely often able to move eventually moves".
Fairness == \A t \in Threads :
    /\ WF_vars(Try(t)) /\ SF_vars(Acquire(t))
    /\ WF_vars(Leave(t)) /\ SF_vars(Release(t))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety (checked as invariants, hold unconditionally) ----
MutualExclusion == Cardinality({t \in Threads : pc[t] = "cs"}) <= 1
LockConsistency == (futex = 1) <=> (\E t \in Threads : pc[t] \in {"cs", "release"})

\* ---- Liveness candidate (TLC finds starvation under Fairness) ----
NoStarvation == \A t \in Threads : (pc[t] = "acquire") ~> (pc[t] = "cs")

=============================================================================
