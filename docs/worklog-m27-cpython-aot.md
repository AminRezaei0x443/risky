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
