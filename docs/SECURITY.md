# risky security policy

This document codifies the threat model, what risky's in-process sandbox
does and does not protect against, the audited unsafe surface, known
weaknesses, and when to escalate to stronger isolation.

It is the operational companion to DESIGN-v1's "Threat Model" section.

## Threat model

**Primary:** untrusted guest, trusted host integrator.

The guest is assumed to be an actively adversarial RISC-V binary that may
try to:

- Read or write host memory outside its own guest address space.
- Branch to or execute host code.
- Escape via crafted ELF headers, malformed segments, or invalid syscall
  arguments.
- Exhaust host CPU, memory, file descriptors, or output bandwidth.
- Hang indefinitely or block the host on a syscall.
- Trigger interpreter bugs that produce incorrect architectural state in
  a way the embedder relies on (silent semantic corruption).

The host embedder is trusted to:

- Construct a `RuntimeConfig` with sensible limits for the workload.
- Choose an appropriate `SyscallHandler` (the default `LinuxLike`
  passes-through stdio; `Deny` denies everything).
- Not pass adversarial values through the embedding API.

## What risky M3 protects against

| Threat | Defense |
|---|---|
| Out-of-bounds memory read/write | Every guest access goes through `GuestMemory::check_access` → bounds + region perm. ContigArena rejects misaligned accesses. |
| Executing arbitrary host code | The interpreter dispatches on a fixed `Instr` enum. There is no path from guest data to a function pointer or jump-to-data. No JIT yet. |
| Permission violations (write to RX, exec from RW) | `check_access` enforces R/W/X bits per region. RVC fetch requires X. |
| Stack/heap unbounded growth | Guest stack is sized by `RuntimeConfig::stack_size`. Heap (`brk`) grows only within a pre-mapped region of bounded extent. `mmap` carves from a bounded mmap region. |
| Infinite loops | `Limits::instruction_limit` (default 1e9) checked every 256 retired instructions in the fast engine. Also `Limits::wall_deadline` if set. |
| Async cancellation | `CancelToken` checked at the same boundary; safe to call `cancel()` from any thread. |
| Syscall escape | Default `LinuxLike` allowlist is small (~25 syscalls). Unknown numbers return `-ENOSYS`. No host filesystem passthrough by default. No network. No ambient host fd inheritance. |
| Malformed ELF crashing the loader | `risky-elf` validates magic, class, endian, machine, type, all header offsets/sizes; rejects mismatches with a typed error rather than panicking. (Fuzzed in M3.) |
| Engine drift (ref vs fast giving different results) | Differential test runner covers all 109 upstream `riscv-tests` binaries plus local fixtures — both engines must produce the same `RunOutcome` and (for trap/limit outcomes) the same final CPU state. |
| Native code corruption | No JIT in M2/M3. When JIT lands in M5 the helper ABI and W^X invariants in DESIGN-v1 apply. |

## What risky M3 does **not** protect against

- **Side channels.** Timing, cache, branch-predictor side channels between
  the guest and the host process (or co-tenant guests in the same
  process). Mitigations are best-effort. **Do not run multiple
  mutually-distrustful guests in one host process.** Use one host process
  per trust boundary.
- **Spectre-class transient execution attacks** against the host. No
  hardening for these in v0; treat the host process as part of the
  guest's blast radius.
- **Malicious host embedder.** A host that passes bogus
  `RuntimeConfig` or wires up a custom `SyscallHandler` with host-fd
  passthrough can violate the rest of the model.
- **Denial of service against the host kernel** via guest-triggered
  syscall amplification beyond risky's per-call cost. (Limits cap *count*
  of syscalls; they do not cap downstream kernel work per call.)
- **Bit-identical output across hosts** (relevant for consensus / replay
  on a different machine). FP transcendentals follow libm; results may
  differ across libm versions. risky is not a consensus-grade VM (see
  DESIGN-v1 "Versioning scope").

## Audited unsafe surface

As of M3 the runtime crates contain **zero `unsafe`** blocks or functions
(verified by grep across `crates/`). The workspace's `rust` lint set
sets `unsafe_op_in_unsafe_fn = "deny"`, so any future `unsafe` block must
be explicit and reviewable.

When `unsafe` is added (the M5 JIT will need it for executable memory and
helper-ABI calls), each block must:

1. Live in a small audited module: memory views, executable memory, host
   syscalls, JIT emission.
2. Carry a `// SAFETY:` comment stating the invariant relied on and
   citing the caller that proves it.
3. Be exercised by either a unit test, a fuzzer, or the differential
   runner.

Third-party crates we currently depend on that *do* use `unsafe`:

- `libm` — pure-Rust libm fallback. Used for `sqrt`, `sqrtf`, `fma`,
  `fmaf`, `truncf`. Well-audited; soft-float style.
- `criterion` (dev-dep only, not in shipped binary). No exposure.
- `thiserror` (proc-macro derive; generated code is safe).
- All other dependencies are pure data parsing / utility crates without
  unsafe in our usage paths.

## Sandbox boundary checklist (per `Runtime`)

The defaults in `RuntimeConfig::default()` are deliberately
conservative. To deploy risky to evaluate untrusted code, audit:

- [ ] `mem_size` is bounded to what you can afford.
- [ ] `linux_stack = true` only if you want argv/envp/auxv setup; the
      argv/envp you pass become guest-visible.
- [ ] `limits.instruction_limit > 0` (default 1e9; tighten for short
      workloads).
- [ ] `limits.wall_deadline` set for any guest you don't trust to
      terminate.
- [ ] `limits.cancel` plumbed if you need external cancellation.
- [ ] `syscalls` is `Deny` or a minimal custom handler if your guest
      shouldn't print to host stdio. `LinuxLike` with default settings
      passes captured writes through to host stdout/stderr — turn off
      `passthrough_io` if that's wrong for your embedding.

## Reporting issues

For security-sensitive findings (sandbox escapes, host memory
corruption from guest input, panics reachable from guest data), use the
private security advisory channel on the project repo rather than a
public issue. For general bugs, file an issue.

## When to escalate to out-of-process isolation

Even with the in-process sandbox correctly configured, escalate to a
separate host process (one risky `Runtime` per OS process) when:

- You execute mutually-distrustful guests concurrently.
- You require strong side-channel resistance.
- You enable the M5 JIT before its hardening (W^X enforcement, fuzzed
  helper ABI, differential testing of generated code) is complete.
- You enable host fd / filesystem passthrough.

In-process isolation is fast and adequate for many embeddings; it is not
a replacement for OS-level process isolation against a sophisticated
attacker.
