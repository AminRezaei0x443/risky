# Verus proofs

[Verus](https://verus-lang.github.io/verus/guide/) checks specifications
written next to the Rust code against that code, with the Z3 SMT solver. The
specifications and proofs are erased in a normal build: `cargo build` and
the released crates compile only the executable code.

## What is verified

### Guest memory map (`crates/risky-memory/src/regions.rs`)

`RegionTable` holds the mapped regions of a `ContigArena` window and makes
every decision about them. `ContigArena` keeps the bytes, a lookup hint, and
the native-engine pointers, and calls the table for each decision.

**Invariant.** For every `RegionTable` value: regions lie inside the window
`[base, limit)`, are sorted by start, and non-empty regions do not overlap.
It is a Verus type invariant: the fields are private, every constructor and
method is verified to establish or preserve it, so no code outside the
module can build or produce an invalid table.

Below, the permission of an address is the permission of the region
containing it, or none if no region does (the spec function `pa`).

| Operation | Proved |
| --- | --- |
| `check_access` (every guest load, store, and fetch) | Succeeds exactly when one region contains all of `[addr, addr + len)` and grants the wanted permission. On success, the offset is `addr - base` and the access ends inside the window, so indexing the bytes cannot go out of bounds. A denial reports the permission of the region containing `addr`, if any |
| `is_executable` | True exactly when one region contains the range and grants execute |
| `map` | Fails if the range overflows, leaves the window, or overlaps a region, and then changes nothing. On success, the bytes of the range get the new permission and every other address keeps its permission |
| `protect` | Changes the permission of exactly one region whose bounds are `[addr, addr + len)` (with the end computed modulo 2^64, as the code does), or nothing |
| `protect_range` (`mprotect`, `munmap`) | Fails, changing nothing, if the range overflows, contains an unmapped byte (reporting one), or the result would exceed `MAX_REGIONS`. On success, every byte of the range has the new permission and every other address keeps its permission. Splitting and merging regions never changes any other address |
| `covered_offset` (`zero_range`) | Succeeds only if every byte of the range is mapped, with an in-bounds offset |
| `window_offset` (host-side unchecked access) | The range lies inside the window |
| `windows` (the native-engine spans) | Every byte of the store span is mapped with read and write, and every byte of the load span with read; both lie inside the window, so the host pointers computed from them point into the allocation |
| `from_layout`, `replace` (snapshots) | Accept only tables that satisfy the invariant for the window |
| Generation | `map`, `protect`, `protect_range`, and `replace` change the generation whenever they change the table, and leave it unchanged when they fail. Native engines use it to notice permission changes |

Properties hold for all addresses, lengths, permissions, window sizes, and
any number of regions. The Kani harness this replaces covered one region in a
16-byte window.

### What is trusted

- Verus, Z3, and `vstd`'s specifications of the standard library (`Vec`).
- The unverified glue in `crates/risky-memory/src/arena.rs`: it converts
  results to `MemFault`, caches the last region index (only as a hint; the
  table checks it), indexes the bytes with the offsets the table returns,
  and computes the native-engine pointers from `windows`.
- The native engines' own use of the spans: that compiled code accesses
  inline only inside them.

Not covered: `SparsePages`, the bytes' contents (the table is about
permissions), and the native engines.

## Running

```sh
bash scripts/verus.sh
```

It downloads the pinned Verus release (SHA-256 checked) into
`.local/toolchains`, installs the Rust toolchain that release needs, and
verifies every crate that sets `[package.metadata.verus] verify = true`. It
takes about 25 seconds. The Assurance workflow runs it on every change.

To upgrade Verus, change the version, checksum, and toolchain in
`scripts/verus.sh` and the `vstd` version in the root `Cargo.toml` together.

## Writing proofs

Keep the verified code free of what Verus supports only partly or not at
all (`Cell`, raw pointers, function pointers), and keep that code in
`verus!` blocks with a thin unverified wrapper around it, as `ContigArena`
does. Each specification should state a property callers rely on; a test
that plants a bug should make verification fail. When the pilot was written,
nine planted bugs (a missing permission or bounds check, an unsorted insert,
a missing overlap check, merging runs that are not adjacent or regions with
different permissions, accepting an overlapping snapshot, an off-by-one in
coverage, and keeping the old permission inside a `protect_range`) each made
verification fail.
