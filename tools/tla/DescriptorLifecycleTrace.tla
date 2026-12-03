------------------------ MODULE DescriptorLifecycleTrace ------------------------
EXTENDS DescriptorLifecycle

VARIABLE step
LowestFree == CHOOSE f \in Free : \A g \in Free : f <= g

TInit == Init /\ step = [kind |-> "init"]

TOpen(p, r) ==
    /\ Free # {}
    /\ IF ENABLED Open(p, r)
       THEN Open(p, r) /\ step' = [kind |-> "open", path |-> p, rights |-> r, ok |-> TRUE, fd |-> LowestFree]
       ELSE UNCHANGED vars /\ step' = [kind |-> "open", path |-> p, rights |-> r, ok |-> FALSE, fd |-> 0]

TUse(fd, op) ==
    IF ENABLED Use(fd, op)
    THEN Use(fd, op) /\ step' = [kind |-> "use", fd |-> fd, op |-> op, ok |-> TRUE]
    ELSE UNCHANGED vars /\ step' = [kind |-> "use", fd |-> fd, op |-> op, ok |-> FALSE]

TClose(fd) ==
    IF ENABLED Close(fd)
    THEN Close(fd) /\ step' = [kind |-> "close", fd |-> fd, ok |-> TRUE]
    ELSE UNCHANGED vars /\ step' = [kind |-> "close", fd |-> fd, ok |-> FALSE]

TNext ==
    \/ \E p \in Paths, r \in SUBSET Ops \ {{}} : TOpen(p, r)
    \/ \E fd \in Fds, op \in Ops : TUse(fd, op)
    \/ \E fd \in Fds : TClose(fd)

TSpec == TInit /\ [][TNext]_<<vars, step>>
=============================================================================
