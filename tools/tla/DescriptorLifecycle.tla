------------------------- MODULE DescriptorLifecycle -------------------------
\* File descriptor authorization: open -> read/write -> close.
\*
\* Capabilities are checked when a file is opened. Later reads and writes
\* through the descriptor are checked only against the rights recorded at
\* open (risky_syscall::vfs_v2 records them per descriptor). The model asks
\* whether every host effect is still covered by the grant when descriptors
\* are closed and their numbers reused.
\*
\* ReuseFds selects Linux-style lowest-free allocation instead of Risky's
\* increasing counter. EnforceOpsAtOpen selects whether open compares the
\* requested access mode with the granted operations.

EXTENDS Naturals, FiniteSets

CONSTANTS Paths, Granted, GrantOps, FirstFd, MaxFd, ReuseFds, EnforceOpsAtOpen

Ops == {"read", "write"}
ASSUME Granted \subseteq Paths /\ GrantOps \subseteq Ops /\ FirstFd <= MaxFd

Fds == FirstFd..MaxFd
Closed == [path |-> "none", rights |-> {}]

VARIABLES table, nextFd, effects
vars == <<table, nextFd, effects>>

Init ==
    /\ table = [fd \in Fds |-> Closed]
    /\ nextFd = FirstFd
    /\ effects = {}

Free == {fd \in Fds : table[fd] = Closed}

Authorized(p, rights) ==
    /\ p \in Granted
    /\ EnforceOpsAtOpen => rights \subseteq GrantOps

Open(p, rights) ==
    /\ rights # {}
    /\ Authorized(p, rights)
    /\ IF ReuseFds
       THEN /\ Free # {}
            /\ LET fd == CHOOSE f \in Free : \A g \in Free : f <= g
               IN table' = [table EXCEPT ![fd] = [path |-> p, rights |-> rights]]
            /\ UNCHANGED nextFd
       ELSE /\ nextFd <= MaxFd
            /\ table' = [table EXCEPT ![nextFd] = [path |-> p, rights |-> rights]]
            /\ nextFd' = nextFd + 1
    /\ UNCHANGED effects

Use(fd, op) ==
    /\ op \in table[fd].rights
    /\ effects' = effects \cup {[path |-> table[fd].path, op |-> op]}
    /\ UNCHANGED <<table, nextFd>>

Close(fd) ==
    /\ table[fd] # Closed
    /\ table' = [table EXCEPT ![fd] = Closed]
    /\ UNCHANGED <<nextFd, effects>>

Next ==
    \/ \E p \in Paths, r \in SUBSET Ops : Open(p, r)
    \/ \E fd \in Fds, op \in Ops : Use(fd, op)
    \/ \E fd \in Fds : Close(fd)

Spec == Init /\ [][Next]_vars

\* Every host read or write targets a granted path with a granted operation.
EffectsAuthorized ==
    \A e \in effects : e.path \in Granted /\ e.op \in GrantOps

\* An open descriptor never refers to a file outside the grant.
OpenDescriptorsInScope ==
    \A fd \in Fds : table[fd] # Closed => table[fd].path \in Granted

=============================================================================
