---------------------------- MODULE CodeLifecycle ----------------------------
(***************************************************************************)
(* The life of natively compiled blocks: compilation, publication in a     *)
(* module's block cache, linking, dispatch, indirect-branch caching, CPU   *)
(* state copies, and freeing.                                              *)
(*                                                                         *)
(* Code (risky-runtime):                                                   *)
(*   jit.rs  JitBlockCache::get_or_compile: look up under the read lock;   *)
(*           compile with no lock held; under the write lock recheck and   *)
(*           install_entry, which points each new link-pool word at an     *)
(*           installed target or records a PendingLink (keeping the        *)
(*           source alive), and patches pending links to the new block.    *)
(*   runtime/accelerated.rs  run_jit, dispatch_jit: jit_local keeps an     *)
(*           Arc for every block the runtime dispatched; dispatch refills  *)
(*           the cpu.ibc row for the dispatched pc. Native code follows    *)
(*           patched link-pool words and, for indirect jumps, cpu.ibc rows *)
(*           whose tag matches, without returning to the runtime.          *)
(*   runtime/linux.rs  snapshot, instantiate_from, reset, and cpu_mut copy *)
(*           the whole Cpu64, cpu.ibc included.                            *)
(*   ExecMem is unmapped when the last Arc<JitEntry> drops. A runtime      *)
(*   holds its module's cache (Arc<JitBlockCache>), which never evicts.    *)
(*                                                                         *)
(* An entry is identified by the module, the guest pc, and the runtime     *)
(* that compiled it (two runtimes may race to compile one block; the       *)
(* loser's copy is dropped). Each block has one link site, to Succ[pc].    *)
(*                                                                         *)
(* ClearIbcOnRun models the fix in run_jit (Cpu64::clear_ibc). Without it, *)
(* a copied CPU carries entry points into another module's code, which    *)
(* may since have been freed.                                              *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Modules, Runtimes, PCs, ClearIbcOnRun,
          NONE,  \* model value: no entry, module, or block
          EXIT   \* model value: a link-pool word that returns to the runtime

\* Each block's link site targets another block.
Succ == [pc \in PCs |-> CHOOSE q \in PCs : q # pc]


Entries == Modules \X PCs \X Runtimes
Mod(e) == e[1]
Pc(e) == e[2]

VARIABLES
    modAlive,   \* the Module object exists
    cache,      \* cache[m][pc]: the published entry, or NONE
    pending,    \* pending[m]: set of source entries whose link is unpatched
    pool,       \* pool[e]: the link-pool word of entry e (an entry or EXIT)
    mapped,     \* entries whose executable memory is mapped
    rtMod,      \* rtMod[r]: the module a live runtime runs, or NONE
    local,      \* local[r]: jit_local keepalives
    ibc,        \* ibc[r][pc]: the cached entry point for pc, or NONE
    compiled,   \* compiled[r]: an entry compiled but not yet installed
    running,    \* running[r]: the entry whose native code r executes
    inRun,      \* inRun[r]: r is inside run_jit (its CPU cannot be copied)
    born,       \* runtimes created so far (each at most once, to bound the model)
    snap        \* {} or {the ibc of a saved CPU state (a snapshot)}

vars == <<modAlive, cache, pending, pool, mapped, rtMod, local, ibc, compiled,
          running, inRun, born, snap>>

EmptyIbc == [pc \in PCs |-> NONE]

\* The cache of m exists while the Module or a runtime of it does.
CacheAlive(m) == modAlive[m] \/ \E r \in Runtimes : rtMod[r] = m

Referenced(e) ==
    \/ CacheAlive(Mod(e)) /\ cache[Mod(e)][Pc(e)] = e
    \/ CacheAlive(Mod(e)) /\ e \in pending[Mod(e)]
    \/ \E r \in Runtimes : e \in local[r] \/ compiled[r] = e

Init ==
    /\ modAlive = [m \in Modules |-> TRUE]
    /\ cache = [m \in Modules |-> [pc \in PCs |-> NONE]]
    /\ pending = [m \in Modules |-> {}]
    /\ pool = [e \in Entries |-> EXIT]
    /\ mapped = {}
    /\ rtMod = [r \in Runtimes |-> NONE]
    /\ local = [r \in Runtimes |-> {}]
    /\ ibc = [r \in Runtimes |-> EmptyIbc]
    /\ compiled = [r \in Runtimes |-> NONE]
    /\ running = [r \in Runtimes |-> NONE]
    /\ inRun = [r \in Runtimes |-> FALSE]
    /\ born = {}
    /\ snap = {}

Idle(r) == rtMod[r] # NONE /\ running[r] = NONE /\ compiled[r] = NONE

\* Runtime::instantiate: a new CPU has empty caches.
Instantiate(r, m) ==
    /\ r \notin born /\ modAlive[m]
    /\ born' = born \cup {r}
    /\ rtMod' = [rtMod EXCEPT ![r] = m]
    /\ ibc' = [ibc EXCEPT ![r] = EmptyIbc]
    /\ inRun' = [inRun EXCEPT ![r] = FALSE]
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, local, compiled,
                   running, snap>>

\* Runtime::snapshot.
Snapshot(r) ==
    /\ Idle(r) /\ ~inRun[r]
    /\ snap' = {ibc[r]}
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, local, ibc,
                   compiled, running, inRun, born>>

\* instantiate_from, reset, or cpu_mut: the runtime takes a saved CPU.
Restore(r) ==
    /\ Idle(r) /\ ~inRun[r]
    /\ \E saved \in snap : ibc' = [ibc EXCEPT ![r] = saved]
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, local,
                   compiled, running, inRun, born, snap>>

\* run_jit begins, clearing the indirect-branch caches with the fix.
StartRun(r) ==
    /\ Idle(r) /\ ~inRun[r]
    /\ inRun' = [inRun EXCEPT ![r] = TRUE]
    /\ ibc' = IF ClearIbcOnRun THEN [ibc EXCEPT ![r] = EmptyIbc] ELSE ibc
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, local,
                   compiled, running, born, snap>>

\* run_jit returns.
EndRun(r) ==
    /\ Idle(r) /\ inRun[r]
    /\ inRun' = [inRun EXCEPT ![r] = FALSE]
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, local, ibc,
                   compiled, running, born, snap>>

\* dispatch_jit for pc, finding the block in jit_local or the cache.
Dispatch(r, pc) ==
    LET m == rtMod[r]
        held == {e \in local[r] : Pc(e) = pc}
        e == IF held # {} THEN CHOOSE x \in held : TRUE ELSE cache[m][pc]
    IN /\ Idle(r) /\ inRun[r] /\ e # NONE
       /\ local' = [local EXCEPT ![r] = @ \cup {e}]
       /\ ibc' = [ibc EXCEPT ![r][pc] = e]
       /\ running' = [running EXCEPT ![r] = e]
       /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, compiled,
                      inRun, born, snap>>

\* get_or_compile slow path: compile with no lock held.
Compile(r, pc) ==
    LET m == rtMod[r]
        e == <<m, pc, r>>
    IN /\ Idle(r) /\ inRun[r] /\ cache[m][pc] = NONE
       /\ ~\E x \in local[r] : Pc(x) = pc
       /\ e \notin mapped
       /\ compiled' = [compiled EXCEPT ![r] = e]
       /\ mapped' = mapped \cup {e}
       /\ pool' = [pool EXCEPT ![e] = EXIT]
       /\ UNCHANGED <<modAlive, cache, pending, rtMod, local, ibc, running,
                      inRun, born, snap>>

\* get_or_compile under the write lock: drop our copy if another thread
\* installed one, otherwise install_entry. Then dispatch it.
Install(r) ==
    LET e == compiled[r]
        m == Mod(e)
        pc == Pc(e)
        t == cache[m][Succ[pc]]
        incoming == {s \in pending[m] : Succ[Pc(s)] = pc}
        winner == IF cache[m][pc] # NONE THEN cache[m][pc] ELSE e
    IN /\ e # NONE /\ running[r] = NONE
       /\ IF cache[m][pc] # NONE
            THEN UNCHANGED <<cache, pending, pool>>
            ELSE
              /\ cache' = [cache EXCEPT ![m][pc] = e]
              /\ pool' = [x \in Entries |->
                            IF x = e /\ t # NONE THEN t
                            ELSE IF x \in incoming THEN e
                            ELSE pool[x]]
              /\ pending' = [pending EXCEPT ![m] =
                               (@ \ incoming)
                               \cup (IF t = NONE THEN {e} ELSE {})]
       /\ compiled' = [compiled EXCEPT ![r] = NONE]
       /\ local' = [local EXCEPT ![r] = @ \cup {winner}]
       /\ ibc' = [ibc EXCEPT ![r][pc] = winner]
       /\ running' = [running EXCEPT ![r] = winner]
       /\ UNCHANGED <<modAlive, mapped, rtMod, inRun, born, snap>>

\* Native code follows a patched link-pool word.
FollowLink(r) ==
    /\ running[r] # NONE /\ pool[running[r]] # EXIT
    /\ running' = [running EXCEPT ![r] = pool[running[r]]]
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, local, ibc,
                   compiled, inRun, born, snap>>

\* Native code jumps indirectly to pc through a matching cpu.ibc row.
IndirectJump(r, pc) ==
    /\ running[r] # NONE /\ ibc[r][pc] # NONE
    /\ running' = [running EXCEPT ![r] = ibc[r][pc]]
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, local, ibc,
                   compiled, inRun, born, snap>>

\* Native code returns to the runtime (an unpatched exit, a miss, or the
\* link budget).
ReturnToRuntime(r) ==
    /\ running[r] # NONE
    /\ running' = [running EXCEPT ![r] = NONE]
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, rtMod, local, ibc,
                   compiled, inRun, born, snap>>

\* The runtime is dropped, with its jit_local keepalives.
DropRuntime(r) ==
    /\ Idle(r) /\ ~inRun[r]
    /\ rtMod' = [rtMod EXCEPT ![r] = NONE]
    /\ local' = [local EXCEPT ![r] = {}]
    /\ UNCHANGED <<modAlive, cache, pending, pool, mapped, ibc, compiled,
                   running, inRun, born, snap>>

DropModule(m) ==
    /\ modAlive[m]
    /\ modAlive' = [modAlive EXCEPT ![m] = FALSE]
    /\ UNCHANGED <<cache, pending, pool, mapped, rtMod, local, ibc, compiled,
                   running, inRun, born, snap>>

\* The last Arc<JitEntry> drops and ExecMem unmaps the code.
Free(e) ==
    /\ e \in mapped /\ ~Referenced(e)
    /\ mapped' = mapped \ {e}
    /\ UNCHANGED <<modAlive, cache, pending, pool, rtMod, local, ibc, compiled,
                   running, inRun, born, snap>>

Next ==
    \/ \E r \in Runtimes, m \in Modules : Instantiate(r, m)
    \/ \E r \in Runtimes : Snapshot(r) \/ Restore(r) \/ StartRun(r) \/ EndRun(r)
                          \/ Install(r) \/ FollowLink(r) \/ ReturnToRuntime(r)
                          \/ DropRuntime(r)
    \/ \E r \in Runtimes, pc \in PCs :
          Dispatch(r, pc) \/ Compile(r, pc) \/ IndirectJump(r, pc)
    \/ \E m \in Modules : DropModule(m)
    \/ \E e \in Entries : Free(e)

Spec == Init /\ [][Next]_vars

(***************************************************************************)
(* Properties.                                                             *)
(***************************************************************************)

\* Native code only ever runs mapped code, compiled for the runtime's own
\* module and the block the guest is at.
RunsOwnLiveCode ==
    \A r \in Runtimes :
        running[r] # NONE =>
            /\ running[r] \in mapped
            /\ Mod(running[r]) = rtMod[r]

\* Only installed blocks run (a losing compile is never executed).
RunsInstalledCode ==
    \A r \in Runtimes :
        running[r] # NONE => cache[rtMod[r]][Pc(running[r])] = running[r]

\* A block that anything still holds links to the installed block for its
\* successor in the same module, which is mapped, or returns to the
\* runtime. (Unreferenced blocks are unreachable and freed in any order.)
LinksAreSound ==
    \A e \in mapped :
        Referenced(e) /\ pool[e] # EXIT =>
            /\ pool[e] \in mapped
            /\ Mod(pool[e]) = Mod(e)
            /\ cache[Mod(e)][Succ[Pc(e)]] = pool[e]

\* A link is either patched or pending once its block is installed, and
\* stays pending only while its target is not installed.
LinksResolve ==
    \A m \in Modules : CacheAlive(m) =>
        \A pc \in PCs :
            LET e == cache[m][pc] IN
            e # NONE =>
                \/ pool[e] # EXIT
                \/ (e \in pending[m] /\ cache[m][Succ[pc]] = NONE)

Symmetry == Permutations(Modules) \cup Permutations(Runtimes)

TypeOK ==
    /\ mapped \subseteq Entries
    /\ \A r \in Runtimes : local[r] \subseteq Entries
=============================================================================
