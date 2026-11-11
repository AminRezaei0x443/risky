# M26.5 — background compilation and persistent Cranelift regions

Captured 2026-07-25 on Linux x86_64. M26.4 proved a 46-block CPython region
profitable, but compiling it synchronously pauses the guest for about 25 ms.
M26.5 tests two ways to remove that pause:

1. compile the recorded region on a background thread while the baseline JIT
   continues running;
2. persist the relocation-free native bytes and reuse them in a later process.

Both remain opt-in:

```text
RISKY_REGION=1
RISKY_REGION_BACKGROUND=1
RISKY_REGION_BACKGROUND_CPU=3
RISKY_REGION_CACHE_DIR=/trusted/cache
```

## Design

### Background handoff

Region recording still executes on the runtime thread because it observes real
guest state. The resulting immutable `RecordedRegion` is sent to a named worker
that runs Cranelift and returns only `Vec<u8>` plus the exact maximum
instructions per iteration. `ExecMem` allocation/finalization stays on the
runtime thread.

The baseline JIT continues while compilation runs. Since a native linked chain
can return at an arbitrary block, the runtime single-steps at most one
head-to-head path when the worker finishes, reaches the compiled region head,
and hands off without changing architectural state or fuel semantics.

`RISKY_REGION_BACKGROUND_CPU` optionally pins the compiler away from the guest
execution CPU on Linux. Without pinning, the scheduler occasionally placed
Cranelift on the benchmark core; an initial 8-sample matrix made background
mode 1.2% slower. Pinning execution to CPU 2 and compilation to CPU 3 reverses
that result. The runtime does not guess an affinity policy for embedders.

### Persistent native region

Cranelift's emitted region is self-contained: internal control transfers are
PC-relative and it calls no process-address-dependent helpers. Consequently
risky can persist the native blob directly—no object linker, `dlopen`, or host
C compiler.

The cache key is SHA-256 over:

- an explicit risky/Cranelift native ABI version;
- the exact maximum region-path instruction cost;
- the complete recorded region graph and instructions.

The file repeats the key, instruction cost, native length, and a SHA-256 digest
of the native payload. Wrong ABI/key, truncation, oversize (>16 MiB), and
payload corruption are misses. Writes use a same-directory temporary file and
atomic rename.

This is native executable code and has the same trust boundary as risky's
existing OnDisk JIT cache: **the cache directory must be trusted and not
writable by an attacker**. The digest detects accidental corruption; it is not
an authenticity signature.

## Real CPython result

Workload: static RV64 CPython 3.12.3,
`print(sum(range(2_000_000)))`; identical output and 530,148,925 retired
instructions. Same binary for all modes, execution pinned to CPU 2, background
compiler pinned to CPU 3. Eight samples rotate mode order.

| mode | median execution | CV | paired vs sync cold | region setup on runtime thread |
|---|---:|---:|---:|---:|
| synchronous cold + write | 957.7 ms | 7.4%* | baseline | ~26 ms |
| background cold + write | 946.8 ms | 1.0% | **1.012x** | ~0.8 ms |
| persistent warm | 929.5 ms | 0.7% | **1.028x** | ~1.0 ms |

\* One synchronous sample was a 1177 ms host outlier. Its other seven samples
were 950–965 ms; paired medians are reported so the outlier does not create
the headline.

All eight background runs queued and installed exactly one compilation. All
eight warm runs reported one cache hit, zero Cranelift compilation, and the
same 31 region entries as synchronous mode. The file is 66,821 bytes:
66,733 bytes of native code plus an 88-byte validated header.

## Correctness and failure behavior

`region_limits.rs` now exercises five complete paths:

1. synchronous formation and exact fuel;
2. cold compile + persistent write;
3. second-runtime persistent hit with `compile_ns == 0`;
4. one-byte payload corruption treated as a miss and repaired;
5. background queue/ready/install/write with an exact 5,000,003-instruction
   stop.

The wider differential/ISA/full-workspace/clippy/rustdoc/cross-build gates are
green at sign-off: trace compiler 4/4, feature Runtime gates 32/32, release
workspace 305/305, clippy `-D warnings`, default + Cranelift rustdoc
`-D warnings`, and AArch64 workspace cross-check.

## Insights

1. **Persistence is more valuable than asynchronous compilation for a
   one-second workload.** It removes the whole compile cost; background mode
   still runs baseline code until the worker completes.
2. **A background compiler needs an explicit resource policy.** "Off-thread"
   can lose if it competes for the same physical core. Exposing optional
   affinity is more honest than assuming the OS scheduler will isolate it.
3. **Raw code blobs beat object files here.** Because regions deliberately
   avoid absolute helpers/relocations, the persistent format is tiny and loads
   in about a millisecond. Cranelift's object backend would add a linker and
   dynamic-loader dependency without improving this use case.
4. **The remaining warm cost is profiling + recording, not compilation.**
   A future module-level profile manifest could nominate and load known region
   graphs before executing 16 recording iterations, but that requires robust
   invalidation across guest self-modification and is deliberately not claimed
   here.

Raw samples: `docs/bench/data/m26-region-cache-2026-07-25.txt`.
