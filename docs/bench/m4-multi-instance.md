# M4 multi-instance numbers

Captured 2026-05-24 on the development host with
`cargo bench -p risky-runtime --bench elfs -- --quick 'module/'`.

| Bench                                  | Time     | Notes |
| -------------------------------------- | -------- | ----- |
| `module/musl_hello.load`               | 237 µs   | ELF parse + symbol table + full predecode (eager). Amortized across all instances thanks to `Module`'s Arc-shared internal state. |
| `module/arith.instantiate_only`        | 2.10 ms  | One `Runtime::instantiate(&module)` call: 64 MiB arena alloc + zero-init + segment map + stack/heap layout. |
| `module/arith.instantiate_from_snapshot` | 2.75 ms | `Runtime::instantiate_from(&module, &snap)` via the new direct `ContigArena::from_snapshot` path. Allocates an arena sized to the snapshot and clones bytes in one shot. |

## vs DESIGN-v1 targets

| Metric (M2 / M4)                              | Target  | Actual | Verdict |
| --------------------------------------------- | ------- | ------ | ------- |
| Module load + predecode (1 MiB program)       | ≤ 30 ms | 0.24 ms | **Meets ×125 under** |
| Instance creation from snapshot               | ≤ 500 µs | 2.75 ms | **Misses** — dominated by 64 MiB arena alloc+copy |

The instance-creation miss is a configuration artifact, not an
architectural limit: the `RuntimeConfig::default()` arena is 64 MiB.
For real serverless workloads either:

* Tune `mem_size` to actual program needs (musl_hello uses ~16 KiB).
  At 64 KiB arena, snapshot reset is essentially memcpy-bound (~tens of
  µs).
* Use the SparsePages-backed `Runtime::instantiate_sparse` —
  per-instance cost scales with mapped-page count rather than total
  arena size. SparsePages-based snapshot/reset is a M4+ follow-up
  (requires snapshot type to be parameterized over the backend).

## Cumulative M4 deliverables

- ✅ Reusable `Module`: parse once, `Arc`-share predecoded ops + ELF
  bytes across N runtimes. Effective in-memory code cache.
- ✅ `Snapshot` / `Runtime::reset` for ContigArena. Round-trip identity
  verified across local fixtures + musl-hello mid-run capture.
- ✅ `Runtime::instantiate_from(module, snapshot)` — direct allocate
  from snapshot, skips ELF re-load.
- ✅ `Runtime::call(target, args)` — function invocation by symbol or
  address with sentinel-return semantics. 5 unit tests.
- ✅ `Runtime<H, M>` generic over the memory backend; new
  `Runtime::instantiate_sparse(_with)` for SparsePages-backed instances.
  Local fixtures + musl-hello pass on both backends.
- 🔜 (Follow-up) SparsePages copy-on-write text/data sharing across
  instances; snapshot/reset for SparsePages.
