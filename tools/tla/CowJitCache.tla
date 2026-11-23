---------------------------- MODULE CowJitCache ----------------------------
\* Copy-on-write page sharing between sparse-memory instances, together with
\* the one-entry page cache that native stores read (risky_memory::sparse).
\*
\* Each instance maps one guest page. The page points at a byte buffer that
\* may be shared with other instances. An instance's cache records a buffer
\* and whether native code may store to it without calling the helper. The
\* helper store copies a shared buffer first (Arc::make_mut) and refreshes
\* the cache. A refresh grants inline stores only when the buffer has a
\* single owner. Spawning a new instance shares the template's buffer.
\*
\* InvalidateSourceOnClone selects whether spawning also clears the
\* template's cache. Isolation requires that every instance reads back the
\* last value it wrote, whatever other instances do.

EXTENDS Naturals, FiniteSets

CONSTANTS Instances, Template, Buffers, Values, InvalidateSourceOnClone

ASSUME Template \in Instances

VARIABLES alive, buf, data, cacheBuf, cacheStore, view
vars == <<alive, buf, data, cacheBuf, cacheStore, view>>

NoBuf == 0
Owners(b) == {i \in alive : buf[i] = b}
InUse == {buf[i] : i \in alive}

Init ==
    /\ alive = {Template}
    /\ \E b \in Buffers :
        /\ buf = [i \in Instances |-> IF i = Template THEN b ELSE NoBuf]
        /\ data = [x \in Buffers |-> CHOOSE v \in Values : TRUE]
    /\ cacheBuf = [i \in Instances |-> NoBuf]
    /\ cacheStore = [i \in Instances |-> FALSE]
    /\ view = [i \in Instances |-> data[buf[Template]]]

\* A checked access through the helper refreshes the cache.
Refresh(i) ==
    /\ i \in alive
    /\ cacheBuf' = [cacheBuf EXCEPT ![i] = buf[i]]
    /\ cacheStore' = [cacheStore EXCEPT ![i] = (Cardinality(Owners(buf[i])) = 1)]
    /\ UNCHANGED <<alive, buf, data, view>>

\* A native store that the cache allows writes the cached buffer directly.
InlineStore(i, v) ==
    /\ i \in alive
    /\ cacheStore[i]
    /\ data' = [data EXCEPT ![cacheBuf[i]] = v]
    /\ view' = [view EXCEPT ![i] = v]
    /\ UNCHANGED <<alive, buf, cacheBuf, cacheStore>>

\* The helper store unshares the buffer if needed, writes, and refreshes.
HelperStore(i, v) ==
    /\ i \in alive
    /\ IF Cardinality(Owners(buf[i])) > 1
       THEN \E nb \in Buffers \ InUse :
              /\ buf' = [buf EXCEPT ![i] = nb]
              /\ data' = [data EXCEPT ![nb] = v]
              /\ cacheBuf' = [cacheBuf EXCEPT ![i] = nb]
       ELSE /\ data' = [data EXCEPT ![buf[i]] = v]
            /\ cacheBuf' = [cacheBuf EXCEPT ![i] = buf[i]]
            /\ UNCHANGED buf
    /\ cacheStore' = [cacheStore EXCEPT ![i] = TRUE]
    /\ view' = [view EXCEPT ![i] = v]
    /\ UNCHANGED alive

\* instantiate_sparse_from: the new instance shares the template's buffer
\* and starts with an empty cache.
Spawn(n) ==
    /\ Template \in alive
    /\ n \notin alive
    /\ alive' = alive \cup {n}
    /\ buf' = [buf EXCEPT ![n] = buf[Template]]
    /\ view' = [view EXCEPT ![n] = view[Template]]
    /\ cacheBuf' = [cacheBuf EXCEPT ![n] = NoBuf,
                                    ![Template] = IF InvalidateSourceOnClone
                                                  THEN NoBuf ELSE @]
    /\ cacheStore' = [cacheStore EXCEPT ![n] = FALSE,
                                        ![Template] = IF InvalidateSourceOnClone
                                                      THEN FALSE ELSE @]
    /\ UNCHANGED data

Next ==
    \/ \E i \in Instances : Refresh(i)
    \/ \E i \in Instances, v \in Values : InlineStore(i, v) \/ HelperStore(i, v)
    \/ \E n \in Instances : Spawn(n)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ alive \subseteq Instances
    /\ \A i \in alive : buf[i] \in Buffers
    /\ \A i \in Instances : cacheStore[i] => cacheBuf[i] \in Buffers

\* Every live instance observes exactly its own writes.
Isolation == \A i \in alive : data[buf[i]] = view[i]

\* An inline store can only target a buffer the instance owns alone.
InlineStoresAreExclusive ==
    \A i \in alive : cacheStore[i] => (cacheBuf[i] = buf[i] /\ Owners(buf[i]) = {i})

=============================================================================
