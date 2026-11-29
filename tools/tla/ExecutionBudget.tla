------------------------- MODULE ExecutionBudget ----------------------------
EXTENDS Naturals

CONSTANTS Limit, MaxSlice

VARIABLES phase, spent, reserved, cancelled, stopReason
vars == <<phase, spent, reserved, cancelled, stopReason>>

Init ==
    /\ phase = "checkpoint"
    /\ spent = 0
    /\ reserved = 0
    /\ cancelled = FALSE
    /\ stopReason = "none"

Cancel ==
    /\ ~cancelled
    /\ phase # "stopped"
    /\ cancelled' = TRUE
    /\ UNCHANGED <<phase, spent, reserved, stopReason>>

Dispatch(n) ==
    /\ phase = "checkpoint"
    /\ ~cancelled
    /\ n \in 1..MaxSlice
    /\ spent + n <= Limit
    /\ phase' = "running"
    /\ reserved' = n
    /\ UNCHANGED <<spent, cancelled, stopReason>>

Complete ==
    /\ phase = "running"
    /\ phase' = "checkpoint"
    /\ spent' = spent + reserved
    /\ reserved' = 0
    /\ UNCHANGED <<cancelled, stopReason>>

Stop ==
    /\ phase = "checkpoint"
    /\ cancelled \/ spent = Limit
    /\ phase' = "stopped"
    /\ stopReason' = IF cancelled THEN "cancelled" ELSE "budget"
    /\ UNCHANGED <<spent, reserved, cancelled>>

Next == Cancel \/ (\E n \in 1..MaxSlice : Dispatch(n)) \/ Complete \/ Stop
Spec == Init /\ [][Next]_vars /\ WF_vars(Complete) /\ WF_vars(Stop)

WithinBudget == spent + reserved <= Limit
UsageNeverDecreases == [][spent' >= spent]_vars
NoDispatchAfterCancel == [][cancelled => ~(phase = "checkpoint" /\ phase' = "running")]_vars
CancellationEventuallyStops == cancelled ~> (phase = "stopped" /\ stopReason = "cancelled")

=============================================================================
