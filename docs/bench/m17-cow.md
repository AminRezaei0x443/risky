# M17 — SparsePages copy-on-write + many-instance scaling — report

**Goal:** a host running 100s of instances of the same module shares the
unmodified-pages memory cost; first write to a shared page copies it.

## What landed (M17.1)

- `Page.data`: `Box<[u8;4096]>` → `Arc<[u8;4096]>`. Cloning a `SparsePages`
  shares every page buffer copy-on-write — no page bytes copied.
- `cow_clone()`: shares all pages with the source; fresh (empty) JIT page-host
  cache. The first write to a shared page copies just that page via
  `Arc::make_mut`; if the buffer relocates, the JIT page cache is invalidated.
- Accounting: `resident_pages()`, `shared_pages()` (pages still CoW-shared).
- Tests: CoW isolation (a write in one clone leaves base + siblings untouched
  and drops that page from the shared count); **1000 `cow_clone`s of one
  16-page image share all 16 buffers** — the "1000 instances ≈ one image"
  success criterion, demonstrated at the memory layer.

## Correctness vs the JIT (important)

CoW is correct **on x86_64 for all engines**: SparsePages memory ops route
through the write path / helper (the M10.6b inline page-walk fast path is
aarch64-only), and the helper re-reads `jit_page_host` after each write, so a
CoW relocation is picked up. The write path also explicitly invalidates the
cache when `make_mut` relocates a page.

**AArch64 caveat (fixed in M17.4 — see status below):** the inline *store* fast path
writes directly to the cached `jit_page_host` without consulting the Arc
refcount, so it would write through a still-shared page and corrupt siblings.
Before enabling CoW on aarch64, the inline-store cache must only ever hold
uniquely-owned pages (force the helper — which does `make_mut` — for shared
pages). The inline *load* path is fine (reads don't mutate).

## Honest status

- ✅ Memory-layer CoW + accounting + many-instance sharing test.
- ✅ Runtime integration (M17.3, 2026-07-20):
  `Runtime::instantiate_sparse_from(module, &template)` spawns via
  `cow_clone` — no `load_into` re-run, no page bytes copied. CPU/layout/
  LinuxLike state clone from the template; JIT caches are Module-shared
  so spawns pay zero cold-start compiles. `tests/cow_runtime.rs`:
  share-and-isolate, 100-spawns-one-image, run-to-completion across
  ref/fast/jit.
- ✅ Inline-store CoW-safety (M17.4, 2026-07-20):
  `refresh_jit_page_cache` never advertises W for a shared page, so the
  aarch64 inline store falls to the helper (which `make_mut`s and
  re-caches with W once unique). Arch-independent, self-healing, no
  codegen change; unit-tested through share/write/drop transitions.
- ✅ CoW write-fault latency (M17.4 bench, x86_64): **~1.5 µs** per
  first-write 4 KiB fault (`cow/write_fault_4k`) vs ~24 ns for an
  unshared write — well under the < 10 µs target. `cow_clone` of a
  1 MiB / 256-page image: ~4.9 µs.

Remaining from the roadmap's original M17 scope: `Module::stats()`
page-lifecycle diagnostics, JIT-cache eviction policy for many
short-lived instances, and a `many_plugin` throughput bench.
