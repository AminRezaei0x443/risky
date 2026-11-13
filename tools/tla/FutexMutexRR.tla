--------------------------- MODULE FutexMutexRR ---------------------------
\* Experimental futex mutex under the round-robin scheduler. Same protocol as
\* FutexMutex, but a global `turn` selects which thread may move, in a
\* fixed rotation, skipping threads with no enabled action (blocked, or
\* whose turn hasn't come). This models sched.rs's round-robin run queue,
\* which prevents the barging that starves a woken waiter. With it, the
\* no-starvation liveness property that FAILS under arbitrary interleaving
\* HOLDS — pinpointing that liveness is a scheduler guarantee, not a
\* futex-protocol one.
EXTENDS Naturals, FiniteSets, Sequences

N == 2                      \* number of threads
Threads == 1..N

VARIABLES futex, waitq, pc, turn
vars == <<futex, waitq, pc, turn>>

PC == {"ncs", "acquire", "blocked", "cs", "release"}
TypeOK == /\ futex \in {0,1}
          /\ \A i \in 1..Len(waitq): waitq[i] \in Threads
          /\ pc \in [Threads -> PC]
          /\ turn \in Threads

Init == /\ futex = 0 /\ waitq = <<>>
        /\ pc = [t \in Threads |-> "ncs"] /\ turn = 1

nextTurn == (turn % N) + 1

\* A thread has work iff it is not blocked (blocked only advances via a
\* wake by some releaser, handled inside Release).
Enabled(t) == pc[t] \in {"ncs","acquire","cs","release"}

\* The turn-holder acts; then the turn advances. If the turn-holder has no
\* enabled action (it is blocked), the turn just advances (skip).
Step(t) ==
  /\ t = turn
  /\ turn' = nextTurn
  /\ IF pc[t] = "ncs" THEN pc' = [pc EXCEPT ![t]="acquire"] /\ UNCHANGED <<futex,waitq>>
     ELSE IF pc[t] = "acquire" THEN
            IF futex = 0 THEN futex'=1 /\ pc'=[pc EXCEPT ![t]="cs"] /\ UNCHANGED waitq
            ELSE waitq'=Append(waitq,t) /\ pc'=[pc EXCEPT ![t]="blocked"] /\ UNCHANGED futex
     ELSE IF pc[t] = "cs" THEN pc'=[pc EXCEPT ![t]="release"] /\ UNCHANGED <<futex,waitq>>
     ELSE IF pc[t] = "release" THEN
            futex'=0 /\
            (IF waitq # <<>>
             THEN LET w==Head(waitq) IN waitq'=Tail(waitq) /\ pc'=[pc EXCEPT ![t]="ncs", ![w]="acquire"]
             ELSE UNCHANGED waitq /\ pc'=[pc EXCEPT ![t]="ncs"])
     ELSE \* blocked: nothing to do, just yield the turn
            UNCHANGED <<futex,waitq,pc>>

Next == \E t \in Threads : Step(t)
Spec == Init /\ [][Next]_vars /\ \A t \in Threads : WF_vars(Step(t))

MutualExclusion == Cardinality({t \in Threads: pc[t]="cs"}) <= 1
NoStarvation == \A t \in Threads : (pc[t]="acquire") ~> (pc[t]="cs")
=============================================================================
