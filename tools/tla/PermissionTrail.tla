-------------------------- MODULE PermissionTrail --------------------------
EXTENDS Naturals, Sequences

CONSTANTS Ops, MaxCalls

VARIABLES phase, requested, policy, grants, trail, effects, pending
vars == <<phase, requested, policy, grants, trail, effects, pending>>

Init ==
    /\ phase = "unadmitted"
    /\ requested \in SUBSET Ops
    /\ policy \in SUBSET Ops
    /\ grants = {}
    /\ trail = <<>>
    /\ effects = <<>>
    /\ pending = 0

Admit ==
    /\ phase = "unadmitted"
    /\ phase' = "ready"
    /\ grants' = requested \cap policy
    /\ UNCHANGED <<requested, policy, trail, effects, pending>>

Decide(op) ==
    /\ phase = "ready"
    /\ Len(trail) < MaxCalls
    /\ trail' = Append(trail, [op |-> op, allow |-> op \in grants])
    /\ IF op \in grants
       THEN /\ phase' = "authorized"
            /\ pending' = Len(trail')
       ELSE /\ UNCHANGED <<phase, pending>>
    /\ UNCHANGED <<requested, policy, grants, effects>>

Finish ==
    /\ phase = "authorized"
    /\ phase' = "ready"
    /\ pending' = 0
    /\ effects' \in {effects, Append(effects, pending)}
    /\ UNCHANGED <<requested, policy, grants, trail>>

Next == Admit \/ (\E op \in Ops : Decide(op)) \/ Finish
Spec == Init /\ [][Next]_vars

GrantsStayWithinPolicy == grants \subseteq policy /\ grants \subseteq requested
DecisionsMatchGrants ==
    \A i \in 1..Len(trail) : trail[i].allow = (trail[i].op \in grants)
EffectsHaveAuthorization ==
    \A i \in 1..Len(effects) :
        /\ effects[i] \in 1..Len(trail)
        /\ trail[effects[i]].allow
        /\ trail[effects[i]].op \in policy
EffectsAreOrdered ==
    \A i \in 2..Len(effects) : effects[i - 1] < effects[i]

=============================================================================
