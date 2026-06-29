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

**AArch64 caveat (documented, not yet handled):** the inline *store* fast path
writes directly to the cached `jit_page_host` without consulting the Arc
refcount, so it would write through a still-shared page and corrupt siblings.
Before enabling CoW on aarch64, the inline-store cache must only ever hold
uniquely-owned pages (force the helper — which does `make_mut` — for shared
pages). The inline *load* path is fine (reads don't mutate).

## Honest status

- ✅ Memory-layer CoW + accounting + many-instance sharing test.
- ⏳ Runtime integration: wire `Runtime::instantiate_sparse_from` (snapshot as
  CoW seed) to `cow_clone` a template instead of re-running `load_into` per
  instance — so spawning N instances actually shares the image at the Runtime
  level. The primitive is ready; this is the application glue.
- ⏳ aarch64 inline-store CoW-safety (above).
- ⏳ CoW write-fault latency (<10 µs/page target) — `make_mut` of 4 KiB is a
  memcpy (~sub-µs); not separately benched yet.
