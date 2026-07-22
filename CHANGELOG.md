# Changelog

All notable changes to this project will be documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/),
and this project adheres to [Semantic Versioning](https://semver.org/)
(pre-1.0: breaking changes bump the minor version).

## [0.1.0] — 2026-07-20 (release candidate)

First tagged release. Everything below is new in the sense that no
prior version was published; the headline capabilities:

### Execution

- Full RV64GC (I/M/A/F/D/C + Zicsr + MRET/SRET/WFI) userspace
  emulation; 18/18 upstream `riscv-tests` conformance groups green
  across all engines, plus a cross-engine differential runner and
  IEEE-754 exact-bit FP conformance (canonical NaN semantics).
- Three engines: reference interpreter (conformance oracle),
  predecoded fast interpreter, native baseline JIT for **x86_64 and
  AArch64** (region-cache inline memory fast paths, IR pipeline with
  CSE/DCE/load-forwarding, W^X code pages, block linking).
- OnDisk code cache keyed by module hash + JIT version + host
  arch/OS + cache ABI; warm loads skip recompilation (same-process).
- `.risky` pre-laid-out module format (`Module::to_risky` /
  `from_risky`) — version-tagged, ~1× ELF size.

### Sandboxing

- Capability system, **default-deny**: `Cap::{Mem, File, Net, Spawn,
  Time, Rng, Cycles}` with path-pattern scoping for `openat`
  (exact/prefix/glob), syscall gating at the shared dispatch site,
  and `Caps::permissive_legacy()` as the migration escape hatch.
- Plugin `Manifest` validation at instantiate — kind **and scope**
  subsumption (path coverage, range containment, ops subsets,
  budget comparisons); unsatisfied manifests fail fast.
- Soft-deny (`-EPERM`) by default; `halt_on_cap_deny` escalates any
  denial to a hard `RunOutcome::Halted` abort before the syscall
  executes. Custom `Mediator` implementations can return
  `CapDecision::Halt` directly.
- Resource limits (instructions, syscalls, output bytes, wall
  deadline, cancellation), cumulative across calls, with
  `reset_limits` / `limit_state` for embedder budget control.
- Full audit trail: `Tracer::{on_syscall(nr, args), on_cap_check,
  on_block_compile, on_jit_dispatch, on_limit}`; `SyscallAudit`
  tracer + `risky run --audit` discover a plugin's syscall surface.

### Embedding

- `Runtime::builder()` fluent construction; `Module` is
  `Send + Sync` with a shared JIT block cache; `Runtime` is `Send`.
- Typed guest calls: `Runtime::typed_call` + `declare_calls!` macro
  (integers, bools, `&[u8]`/`&str` buffer marshalling through
  host-driven mmap with LIFO reclaim).
- Snapshots (`snapshot`/`reset`/`instantiate_from`) and, for
  SparsePages, **copy-on-write spawning**
  (`instantiate_sparse_from`): N instances of one image cost ~one
  image until they diverge (~5 µs spawn, ~1.5 µs first-write page
  fault, CoW-safe with the JIT store path on every arch).
- Experimental cooperative-async run loop (`experimental-async`
  feature): `run_slice` / `run_async` / `call_async`,
  runtime-agnostic (no tokio dependency).

### Validated real workloads

- **MicroPython** (unix minimal, 138 KiB) and **QuickJS**
  (quickjs-ng `qjs`, 1.18 MiB) cross-compiled to static RV64 run
  correctly under all three engines; JIT executes MicroPython at
  ~412 MIPS and QuickJS at ~641 MIPS on one x86_64 core (fib
  workloads, fresh 2026-07-20 release-build numbers). Zero ENOSYS failures, zero capability denials under
  the audited syscall surface.

[0.1.0]: https://github.com/AminRezaei0x443/risky/releases/tag/v0.1.0
