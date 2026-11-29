# TLA+ models

These are finite models of protocols in Risky where the order of steps
matters: scheduling, permission decisions, execution budgets, memory
sharing between instances, and descriptor lifecycles. TLC explores every
reachable state within each configuration's bounds.

The models describe intended behavior. They are written by hand from the
Rust code and are not mechanically linked to it, so a passing model shows
that the protocol is sound within its bounds, not that the code implements
it. Each model names the code it describes so the two can be compared during
review. Where a model found a defect, a Rust regression test covers the fix.

## Running

```sh
bash scripts/check-tla.sh
```

The script downloads the pinned `tla2tools.jar` (TLA+ v1.8.0, checked by
SHA-256) to `tools/` if it is missing, runs every configuration, and fails if
any result differs from the expected one listed below. Set `TLA2TOOLS` to use
another copy of the jar. Java 11 or later is required.

## Models

| Configuration | Code | Checks | Bounds | Expected |
| --- | --- | --- | --- | --- |
| `FutexMutex` | `risky_experiments::sched` futex wait and wake | Mutual exclusion, lock consistency, no deadlock | 3 threads | Pass |
| `FutexMutex_live` | Same, with fair scheduling | No thread waits forever to acquire the lock | 2 threads | `NoStarvation` violated: under arbitrary interleaving a releasing thread can retake the lock before the woken waiter runs |
| `FutexMutexRR` | Same, under the round-robin run queue | No starvation | 2 threads | Pass: the scheduler, not the futex protocol, provides fairness |
| `PermissionTrail` | Manifest admission, mediator decisions, audit records | Grants stay within policy and the request; every recorded decision matches the grants; every host effect follows an allowing decision; effects keep decision order | 3 operations, 3 calls | Pass |
| `ExecutionBudget` | Engine checkpoints, instruction budget, cancellation | Usage never exceeds the limit or decreases; no dispatch after cancellation; cancellation eventually stops the run | Limit 5, slices of at most 2 | Pass |
| `CowJitCache` | `SparsePages::cow_clone` and the native-code page cache | Every instance reads back its own writes; inline native stores only target a page the instance owns alone | 3 instances, 3 page buffers, 2 values | Pass |
| `CowJitCache_unfixed` | Same, without clearing the template's cache on clone | Same | Same | `InlineStoresAreExclusive` violated: the template keeps a cached write permission for a page that is now shared, and an AArch64 inline store writes into the spawned instance's memory |
| `DescriptorLifecycle` | `openat`, `read`/`write`, `close`, with lowest-free descriptor reuse | Every host read or write targets a granted path with a granted operation | 2 paths, descriptors 3 to 5 | Pass |
| `DescriptorLifecycle_monotonic` | Same, with Risky's increasing descriptor counter | Same | Same | Pass |
| `DescriptorLifecycle_unchecked_ops` | Same, without comparing the access mode with granted operations at open | Same | Same | `EffectsAuthorized` violated: a read-only grant can open a file for writing |

## Candidates

These protocols in the repository would benefit from a model. Each entry
names the property worth checking.

- **Native code lifecycle** (`risky-jit`, `risky-runtime` block cache and
  linking): a block is never executed after it is invalidated or freed;
  linked blocks are unlinked before their target is replaced; execution
  returns to the dispatcher often enough for budget and cancellation checks.
- **Memory mapping changes** (`mmap`, `munmap`, `mprotect` in
  `risky-syscall`, with both memory backends): native-code page caches and
  predecoded regions never outlive the mapping or permissions they were
  derived from. `CowJitCache` covers only the clone case.
- **Snapshots and restore** (`snapshot` feature): restoring a snapshot
  produces exactly the saved memory and descriptor state, and caches built
  before the restore are discarded.
- **Cooperative async execution** (`experimental-async`): `run_slice` and
  cancellation preserve the same budget properties as `ExecutionBudget`
  across suspension points.
- **Audit hash chains** (`audit` feature): appending preserves the chain,
  and any deletion, reordering, or truncation is detected given a trusted
  head commitment.
- **Capsule admission** (`risky-capsule`, `risky-gateway`): a tool call runs
  only after signature verification and policy evaluation succeed, and each
  call gets a fresh runtime with no state from earlier calls.

Model traces that reveal a defect should become Rust regression tests, as
`CowJitCache_unfixed` and `DescriptorLifecycle_unchecked_ops` did.
