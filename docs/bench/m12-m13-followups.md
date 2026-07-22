# M12 / M13 follow-ups — report

Closing the banked M12 follow-ups and wiring real M13 capability enforcement.
Worked on the `feat/roadmap-m11-m17` branch; each substage is its own commit.

## M12 — embedding API follow-ups

| Item | Status | Notes |
| --- | --- | --- |
| M12.10 — syscall args in `on_syscall` | ✅ done | `Tracer::on_syscall(nr, &[u64; 6])`; prerequisite for arg-level cap gating. Test asserts `write(fd=1,len=17)` reaches the hook. |
| M12.11 — halt-return on hooks | ✅ done (2026-07-20) | `CapDecision::Halt` aborts the run before the gated syscall executes → `RunOutcome::Halted(reason)` (PC rests on the ecall). `RuntimeConfig::halt_on_cap_deny` escalates any denial; custom `Mediator`s can return `Halt` directly. Maps through `CallResult`/`TypedCallResult`; the `on_syscall` signature was untouched. `tests/halt.rs` covers ref/fast/jit + audit. |
| M12.12 — const-generic zero-cost tracer | ⏸ intentionally not done | Roadmap says "defer unless profiling shows the `Option<Arc>` branch moves the needle." It doesn't (one predictable branch per event, only at syscall/compile sites). Documenting the decision rather than adding a `Runtime<…, T: Tracer>` generic that ripples through every signature. |
| M12.13 — debug/breakpoint + GDB RSP | ⏸ deferred | A real GDB stub is its own milestone. Minimal `ebreak`→callback is a reasonable smaller slice; not started this pass. |
| M12.14 — `#[risky::call]` proc-macro | ⏸ deferred | `declare_calls!` already delivers the substance; the proc-macro is a ~50-line ergonomic shim needing a new `syn`/`quote` crate. Low value vs cost. |
| M12.15 — pluggable memory backends | ⏸ deferred | Roadmap: "don't build until a workload demands it." Type-erasing `Runtime<H, M>` is a large refactor with no current driver. |

## M13 — fine-grained capability sandbox (enforcement)

Before this pass only `host_alloc` (`Cap::Mem`) was gated. Now:

| Item | Status | Notes |
| --- | --- | --- |
| M13.5 — capability-gated syscalls | ✅ done | `CapCheck::Syscall{nr,args}` + `syscall_required_cap` (openat→File, socket/connect/…→Net, clock_gettime→Time, getrandom→Rng, clone/execve→Spawn). Deny → guest sees `-EPERM`; `on_cap_check` audits. Unified the 3 Userspace syscall sites through one gated `run_syscall` helper. |
| M13.7 — path-scoped checks | ✅ done | `PathPattern::matches` (Exact/Prefix/Glob) + `Caps::allows_file_path`; the gate reads the guest `openat` path and denies out-of-scope opens. `Cap::File{paths:["/tmp/safe/*"]}` opens there but EPERMs on `/etc/passwd` — the M13 success criterion. |
| M13.6 — default-deny flip | ✅ done | `RuntimeConfig` default caps flipped to `Caps::empty()`. Secure-by-default. Conformance/bench/ABI tests migrated to `permissive_legacy` (the documented path); conformance/hello/musl unaffected (ungated syscalls). |
| M13.8 — scope subsumption | ✅ done (2026-07-20) | `Manifest::validate` now checks kind **and scope**: File path coverage (`PathPattern::covers` — prefix/exact/glob-literal, conservative) + ops subsets, Mem range containment, Net dial/listen coverage, Spawn hash allowlists, Time resolution, Rng source kind, Cycles budgets. Scope misses fail with `ManifestError::OutOfScope{detail}`. TOML/ELF manifest *sidecar* stays deferred (needs a `toml` dep + concrete use case). |

### Success criteria status (M13)

- ✅ A plugin granted only `Cap::Mem` + `Cap::Cycles` cannot `openat` (gets `-EPERM` from the mediator) — and the denial logs through `on_cap_check`.
- ✅ `Cap::File{paths:["/tmp/safe/*"]}` opens under that prefix, EPERMs on `/etc/passwd` (M13.7).
- ✅ Migration: conformance + bench fixtures opt into `permissive_legacy`; new callers use the restrictive default.
- ⏳ Audit trail "with timestamp + reason" — `on_cap_check` fires with the reason; timestamps are the embedder's tracer to add.

## What's genuinely left

Both previously-flagged items — **M13.8 scope subsumption** and **M12.11
hard-halt** — landed on 2026-07-20 (see above). The remaining M12 banks
(GDB stub, `#[risky::call]` proc-macro, pluggable memory backends, TOML
manifest sidecar) stay deliberately deferred per the roadmap's own
"defer until a driver" guidance.
