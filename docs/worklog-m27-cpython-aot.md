# M27 — practical hybrid CPython AOT worklog

## Isolation

- Branch: `milestones/m27-cpython-aot`
- Worktree: `/root/invariant/risky-m27-cpython-aot`
- Base: M26 tip `635fa20`
- The M26 and original milestone worktrees remain untouched.

## M27.1 — static coverage audit

- Added structured `STT_FUNC` rows to the zero-dependency ELF parser.
- Added a reusable AOT audit over Module's real predecoded executable image.
- Audited static RV64GC CPython 3.12.3:
  - 7,469 unique non-empty functions;
  - 7,062 (94.55%) fully supported;
  - 899,512 / 905,511 instructions (99.34%) supported;
  - 13,196 indirect sites that require native target dispatch or fallback.
- Full report: `docs/bench/m27-cpython-aot-coverage.md`.

## M27.2 — whole-function compiler

- Added a multi-entry `AotFunction` lowering to the existing Cranelift trace
  module. All guest xregs remain SSA values across a complete function CFG.
- Preserved checked ContigArena memory windows and precise partial-state side
  exits.
- Added exact per-block fuel admission and the distinct `STOP_FUEL` runtime
  outcome.
- Initial Cranelift `br_table` verification failed because frontend SSA
  live-ins were not retroactively attached to jump-table `BlockCall`s.
  Replaced it with a balanced direct-branch PC tree (O(log blocks)).
- Unit tests cover secondary entry PCs, external-target fallback, and exact
  fuel state.
- Commit: `49f3664`.

## M27.3 — artifact and runtime

- Added versioned `.risky-aot` artifacts keyed by payload SHA-256, exact ELF
  SHA-256, and native ABI.
- Artifact validation bounds total payload, per-function code, PC span,
  ranges, alignment, and duplicate entries. Explicit invalid artifacts fail
  `Module::from_elf`.
- Installed all selected code into one module-shared W^X mapping.
- Runtime dispatch is AOT-first, then trace (if separately enabled), then the
  linked baseline JIT. Syscalls, checked-memory misses, unknown PCs, and
  unsupported functions all preserve the existing fallback semantics.
- Replaced an early per-entry `HashMap` with an O(1) dense halfword table.
- Made entry/retirement telemetry opt-in (`RISKY_AOT_STATS`) after discovering
  that unconditional relaxed atomics measurably distorted runs with tens of
  millions of entries.
- A new symbolized freestanding RV64 fixture proves artifact persistence,
  baseline/AOT final-state equality, and no-overshoot limit termination.
- Commit: `c21faaa`.

## M27.4 — real CPython policy and measurements

- The first all-eligible scale test compiled 7,012 / 7,469 functions with
  zero Cranelift failures, but produced a 305 MiB image and over-selected
  tiny helpers.
- Swept minimum static function sizes from 0 through 512 on real CPython.
  A minimum of 256 instructions was the best balanced policy across startup
  and compute.
- Final ABI-v2 image:
  - 566 functions; 106,916 entry PCs; 358,272 static guest instructions;
  - 153,854,849 native bytes / 154,208,636 artifact bytes;
  - 55.665s compiler time, 56.63s wall, 611,784 KiB peak RSS;
  - ~1.01s median validate/install/load.
- Five-sample pinned-core CPython execution improved on every workload:
  **1.44x startup, 1.17x fib, 1.17x sum, 1.24x sort, 1.17x string/hash**.
  Every pair retired identical instructions and produced identical output.
- Cold first-invocation total remains slower; sharing the Module amortizes
  the AOT load after roughly 3–5 runs.
- A real 10,000,000-instruction CPython limit exposed and then verified the
  `STOP_FUEL` fix: final AOT stopped at 9,999,992 with no overshoot/livelock.
- Full synthesis and diagrams:
  `docs/bench/m27-cpython-hybrid-aot.md`.

## Final verification — 2026-07-25

- `cargo test --workspace --release`: **305 passed, 0 failed** across 60
  test/doc-test groups.
- `cargo test -p risky-jit --features cranelift --release`: **52 passed,
  0 failed**, including differential, trace, multi-entry AOT, checked-memory,
  and exact-fuel coverage.
- `cargo test -p risky-runtime --features cranelift --release`: **205 passed,
  0 failed**, including real CPython, QuickJS, MicroPython, upstream RISC-V,
  hybrid artifact persistence, and cross-engine differential tests.
- Default workspace and Cranelift all-target clippy pass with `-D warnings`.
- Workspace rustdoc with Cranelift passes with `RUSTDOCFLAGS=-Dwarnings`.
- Strict clippy identified one useful trust-boundary improvement during the
  close-out: `AotArtifact` now deserializes through an inert data-only wire
  type. Native bytes cannot become executable until checksum, ABI, exact
  module hash, range, entry, and size validation succeeds.
