# Worklog — M18 → M22 (branch `milestones/m18-m22`)

Running log of the syscall/threading/IO/assurance arc. Newest entries
appended per work session. Per-milestone deep-dives (numbers, insights,
bottlenecks) live in `docs/bench/mNN-*.md`; this file is the timeline.

Format per entry: what shipped · numbers · bottlenecks hit · how
resolved/skipped.

Host: Linux x86_64, stable rustc, `cargo` at
`~/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin`. No riscv64
cross toolchain locally (guest fixtures are hand-built ELFs in tests,
per `crates/risky-runtime/tests/limits.rs`).

---

## Session start — 2026-07-22

- Merged `release/v0.1.0-rc1` → `main` (`--no-ff`, `a86c027`).
- README: added Performance section (real-runtime speedups, competitor
  comparison, cold-start/CoW numbers); status → v0.1.0, 249 tests.
- Branched `milestones/m18-m22` from the merge.

Milestone plan (from `docs/roadmap-m18-m21.md` + `-m22-m24.md`):
M18 files/VFS v2 → M19 threading → M20 signals/timers → M21 net/IO →
M22 assurance. Each lands sandbox-first with tests + a report doc.

## M18 — files & VFS v2 (done)

- `risky-syscall::vfs_v2`: MountTable + confined HostDirFs + FileRights;
  VirtualFs trait widened (default-Unsupported write/statat/readdir/
  unlinkat). Syscalls wired: write→VFS for real fds, newfstatat,
  getdents64, unlinkat.
- **Numbers**: 10 tests green (7 VFS-layer + 3 handler-end-to-end).
  Escape suite (dot-dot/targeted/deep/absolute/symlink-out) all denied.
- **Bottleneck**: openat2(RESOLVE_BENEATH) needs a libc dep risky-syscall
  doesn't carry → dependency-free lexical+canonicalize confinement
  instead; TOCTOU limit documented (host dir embedder-controlled).
- **Bottleneck**: no riscv toolchain → drove dispatch directly against
  ContigArena to exercise syscall wiring. Report: docs/bench/m18-files-vfs.md.
