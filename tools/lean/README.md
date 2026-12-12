# Lean proofs

The guest memory map in `crates/risky-memory/src/regions.rs` is translated to
Lean 4 by [Aeneas](https://github.com/AeneasVerif/aeneas) and proved correct
in Lean. The Rust code is the code that ships; the Lean files in
`Risky/Regions/Types.lean` and `Funs.lean` are generated from it and checked
in, and CI fails if they no longer match a fresh translation.

## What is verified

`RegionTable` holds the mapped regions of a `ContigArena` window and makes
every decision about them. `ContigArena` keeps the bytes, a lookup hint, and
the native-engine pointers, and calls the table for each decision.

**Invariant** (`RegionTable.inv`): regions lie inside the window
`[base, limit)`, are sorted by start, and non-empty regions do not overlap;
and the window fits in a `usize`. Every constructor establishes it and every
method that returns a table preserves it (`Risky/Regions/Table.lean`). The
fields are private in Rust, so these functions are the only ones that build
or change a table.

Below, the permission of an address is the permission of the region
containing it, or none (`pa` in `Risky/Regions/Spec.lean`).

| Function | Theorem | Proved |
| --- | --- | --- |
| `check_access` (every guest load, store, and fetch) | `check_access_spec`, `RegionTable.check_access_spec` | Succeeds exactly when one region contains all of `[addr, addr + len)` and grants the wanted permission. On success, the offset is `addr - base` and the access ends inside the window, so indexing the bytes cannot go out of bounds. A denial reports the permission of the region containing `addr`, if any |
| `is_executable` | `is_executable_spec` | True exactly when one region contains the range and grants execute |
| `map` | `map_region_spec`, `RegionTable.map_spec` | Fails, changing nothing, if the range overflows, leaves the window, or overlaps a region. On success, exactly the bytes of the range get the new permission, every other address keeps its permission, and the generation changes |
| `protect` | `RegionTable.protect_spec` | Changes the permission of exactly one region whose bounds are `[addr, addr + len)` (the end modulo 2^64), or nothing |
| `protect_range` (`mprotect`, `munmap`) | `protect_range_regions_spec`, `RegionTable.protect_range_spec` | Fails, changing nothing, if the range overflows, contains an unmapped byte (reporting one), or the result would exceed `MAX_REGIONS`. On success, every byte of the range was mapped and now has the new permission, every other address keeps its permission, and the generation changes when the range is non-empty |
| `covered_offset` (`zero_range`) | `RegionTable.covered_offset_spec` | Succeeds only if every byte of the range is mapped, with an in-bounds offset |
| `window_offset` (host-side unchecked access) | `RegionTable.window_offset_spec` | The range lies inside the window |
| `windows` (the native-engine spans) | `scan_window_spec`, `RegionTable.windows_spec` | Every byte of the store span is mapped by a region granting read and write, and every byte of the load span by one granting read; both lie inside the window |
| `from_layout`, `replace` (snapshots) | `valid_layout_spec`, `RegionTable.from_layout_spec`, `replace_spec` | Accept only tables that satisfy the invariant |

Every theorem is total correctness: the function returns (no panic, no
arithmetic overflow, no out-of-bounds index, no allocation failure) and the
result satisfies the specification. Properties hold for all addresses,
lengths, permissions, window sizes, and any number of regions (below the
bound in the next section).

`Risky/Axioms.lean` lists the main theorems; each depends only on Lean's
standard axioms (`propext`, `Classical.choice`, `Quot.sound`). No proof uses
`sorry`, `native_decide`, or `bv_decide`, so the Lean compiler is not
trusted.

## Assumptions and what is trusted

- **Aeneas and Charon** translate the Rust (MIR) to Lean. They are not
  verified. Aeneas's models of the standard library (`Vec`, integer
  operations) are trusted as written.
- **Table size.** Aeneas models `Vec::push` and `Vec::insert` as failing when
  the length would exceed `usize::MAX`. `map` therefore assumes fewer than
  `usize::MAX` regions, and `protect_range` fewer than `usize::MAX / 3`
  (it may split regions). Rust's `Vec` panics well before either bound, at
  `isize::MAX` bytes.
- **Code shaped for Aeneas.** Two changes were needed for the translation:
  `scan_window` keeps its loop state in one `Scan` value updated by a helper
  (Aeneas could not find a loop invariant when several `Option`s changed in
  the loop), and `map_region` appends with `push` when inserting at the end,
  because Aeneas's model of `Vec::insert` rejects `index == len`, which Rust
  accepts.
- **The unverified glue** in `crates/risky-memory/src/arena.rs`: it converts
  results to `MemFault`, caches the last region index (only as a hint; the
  table checks it), indexes the bytes with the offsets the table returns,
  and computes the native-engine pointers from `windows`.
- **The native engines' own use of the spans**: that compiled code accesses
  inline only inside them.

Not covered: `SparsePages`, the bytes' contents, and the native engines.

## Running

```sh
bash scripts/lean-check.sh
```

It translates `regions.rs` again and compares (`scripts/lean-extract.sh
--check`), downloads the pinned Lean toolchain and the prebuilt Mathlib and
Aeneas libraries, builds the proofs, and checks their axioms. After the
downloads, the proofs build in about 35 seconds. The Assurance workflow runs
it on every change.

After changing `regions.rs`, run `bash scripts/lean-extract.sh` to
regenerate the Lean translation, then fix the proofs that no longer check.

Versions are pinned together: the Aeneas release in
`scripts/lean-extract.sh` (which bundles the matching Charon), the Aeneas
revision in `lakefile.lean`, and the Lean version in `lean-toolchain`. To
upgrade, change all three to a matching set.

## Layout

| File | Contents |
| --- | --- |
| `Risky/Regions/Types.lean`, `Funs.lean` | Generated by Aeneas; do not edit |
| `Risky/Regions/Spec.lean` | Specification: `wf`, `pa`, `mapped`, `accessible` |
| `Risky/Regions/Access.lean` | `find`, `check_access`, `is_executable` |
| `Risky/Regions/Map.lean` | `check_covered`, `map_region`, `push_merge`, `protect_range_regions` |
| `Risky/Regions/Table.lean` | `scan_window`, `valid_layout`, and the `RegionTable` methods |
| `Risky/Axioms.lean` | The main theorems and their axioms |

When the pilot was written, the nine bugs planted to test the Verus proofs
(a missing permission or bounds check, an unsorted insert, a missing overlap
check, merging runs that are not adjacent or regions with different
permissions, accepting an overlapping snapshot, an off-by-one in coverage,
and keeping the old permission inside a `protect_range`) each made the Lean
proofs fail.
