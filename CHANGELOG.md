# Changelog

## Unreleased

### Fixed

- The on-disk baseline-JIT cache (`ModuleConfig::code_cache_dir`) could run
  code that jumps to unmapped or unrelated addresses. Cached blocks call
  helpers through absolute addresses, which differ between processes under
  address-space layout randomization, but a file written by one process was
  loaded by any other. The cache format (3) now records a fingerprint of
  the helper addresses, `risky_jit::helper_fingerprint`, and a file whose
  fingerprint differs is recompiled. In practice a cache is now reused only
  within the process that wrote it; recording relocations so files can be
  shared again is planned.

## 0.9.1 (2026-11-30)

Packaging release with no changes to the API or behavior.

- Each crate package now includes `LICENSE-MIT` and `LICENSE-APACHE`; the
  0.9.0 packages had no license files.
- The copyright holder is named: Amin Rezaei and the Risky contributors.
- crates.io descriptions, keywords, and categories for every crate.

## 0.9.0 (2026-11-29)

Initial beta release. Includes the RV64 reference and predecoded interpreters, ELF
loading, execution budgets, capability mediation, and optional Linux userspace and
baseline native compilation.
