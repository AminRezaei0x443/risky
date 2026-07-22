---- MODULE FutexMutex_TTrace_1784715008 ----
EXTENDS Sequences, TLCExt, FutexMutex, Toolbox, Naturals, TLC, FutexMutex_TEConstants

_expression ==
    LET FutexMutex_TEExpression == INSTANCE FutexMutex_TEExpression
    IN FutexMutex_TEExpression!expression
----

_trace ==
    LET FutexMutex_TETrace == INSTANCE FutexMutex_TETrace
    IN FutexMutex_TETrace!trace
----

_prop ==
    ~(([]<>(
            pc = ((t1 :> "acquire" @@ t2 :> "cs"))
            /\
            waiters = ({})
            /\
            futex = (1)
    ))/\([]<>(
            pc = ((t1 :> "acquire" @@ t2 :> "release"))
            /\
            waiters = ({})
            /\
            futex = (1)
    )))
----

_init ==
    /\ waiters = _TETrace[1].waiters
    /\ pc = _TETrace[1].pc
    /\ futex = _TETrace[1].futex
----

_next ==
    /\ \E i,j \in DOMAIN _TETrace:
        /\ \/ /\ j = i + 1
              /\ i = TLCGet("level")
           \/ /\ i = _TTraceLassoEnd
              /\ j = _TTraceLassoStart
        /\ waiters  = _TETrace[i].waiters
        /\ waiters' = _TETrace[j].waiters
        /\ pc  = _TETrace[i].pc
        /\ pc' = _TETrace[j].pc
        /\ futex  = _TETrace[i].futex
        /\ futex' = _TETrace[j].futex

\* Uncomment the ASSUME below to write the states of the error trace
\* to the given file in Json format. Note that you can pass any tuple
\* to `JsonSerialize`. For example, a sub-sequence of _TETrace.
    \* ASSUME
    \*     LET J == INSTANCE Json
    \*         IN J!JsonSerialize("FutexMutex_TTrace_1784715008.json", _TETrace)


_view ==
    <<waiters, pc, futex, IF TLCGet("level") = _TTraceLassoEnd + 1 THEN _TTraceLassoStart ELSE TLCGet("level")>>
=============================================================================

 Note that you can extract this module `FutexMutex_TEExpression`
  to a dedicated file to reuse `expression` (the module in the 
  dedicated `FutexMutex_TEExpression.tla` file takes precedence 
  over the module `FutexMutex_TEExpression` below).

---- MODULE FutexMutex_TEExpression ----
EXTENDS Sequences, TLCExt, FutexMutex, Toolbox, Naturals, TLC, FutexMutex_TEConstants

expression == 
    [
        \* To hide variables of the `FutexMutex` spec from the error trace,
        \* remove the variables below.  The trace will be written in the order
        \* of the fields of this record.
        waiters |-> waiters
        ,pc |-> pc
        ,futex |-> futex
        
        \* Put additional constant-, state-, and action-level expressions here:
        \* ,_stateNumber |-> _TEPosition
        \* ,_waitersUnchanged |-> waiters = waiters'
        
        \* Format the `waiters` variable as Json value.
        \* ,_waitersJson |->
        \*     LET J == INSTANCE Json
        \*     IN J!ToJson(waiters)
        
        \* Lastly, you may build expressions over arbitrary sets of states by
        \* leveraging the _TETrace operator.  For example, this is how to
        \* count the number of times a spec variable changed up to the current
        \* state in the trace.
        \* ,_waitersModCount |->
        \*     LET F[s \in DOMAIN _TETrace] ==
        \*         IF s = 1 THEN 0
        \*         ELSE IF _TETrace[s].waiters # _TETrace[s-1].waiters
        \*             THEN 1 + F[s-1] ELSE F[s-1]
        \*     IN F[_TEPosition - 1]
    ]

=============================================================================



Parsing and semantic processing can take forever if the trace below is long.
 In this case, it is advised to uncomment the module below to deserialize the
 trace from a generated binary file.

\*
\*---- MODULE FutexMutex_TETrace ----
\*EXTENDS IOUtils, FutexMutex, TLC, FutexMutex_TEConstants
\*
\*trace == IODeserialize("FutexMutex_TTrace_1784715008.bin", TRUE)
\*
\*=============================================================================
\*

---- MODULE FutexMutex_TETrace ----
EXTENDS FutexMutex, TLC, FutexMutex_TEConstants

trace == 
    <<
    ([pc |-> (t1 :> "ncs" @@ t2 :> "ncs"),waiters |-> {},futex |-> 0]),
    ([pc |-> (t1 :> "acquire" @@ t2 :> "ncs"),waiters |-> {},futex |-> 0]),
    ([pc |-> (t1 :> "acquire" @@ t2 :> "acquire"),waiters |-> {},futex |-> 0]),
    ([pc |-> (t1 :> "acquire" @@ t2 :> "cs"),waiters |-> {},futex |-> 1]),
    ([pc |-> (t1 :> "acquire" @@ t2 :> "release"),waiters |-> {},futex |-> 1]),
    ([pc |-> (t1 :> "blocked" @@ t2 :> "release"),waiters |-> {t1},futex |-> 1]),
    ([pc |-> (t1 :> "acquire" @@ t2 :> "ncs"),waiters |-> {},futex |-> 0]),
    ([pc |-> (t1 :> "acquire" @@ t2 :> "acquire"),waiters |-> {},futex |-> 0]),
    ([pc |-> (t1 :> "acquire" @@ t2 :> "cs"),waiters |-> {},futex |-> 1])
    >>
----


=============================================================================

---- MODULE FutexMutex_TEConstants ----
EXTENDS FutexMutex

CONSTANTS t1, t2, _TTraceLassoStart, _TTraceLassoEnd

=============================================================================

---- CONFIG FutexMutex_TTrace_1784715008 ----
CONSTANTS
    Threads = { t1 , t2 }
    t1 = t1
    t2 = t2
_TTraceLassoStart = 5
_TTraceLassoEnd = 9

PROPERTY
    _prop

CHECK_DEADLOCK
    \* CHECK_DEADLOCK off because of PROPERTY or INVARIANT above.
    FALSE

INIT
    _init

NEXT
    _next

VIEW
    _view

CONSTANT
    _TETrace <- _trace

ALIAS
    _expression
=============================================================================
\* Generated on Wed Jul 22 12:10:08 CEST 2026