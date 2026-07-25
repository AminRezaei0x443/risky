# risky security policy

This document codifies the threat model, what risky's in-process sandbox
does and does not protect against, the audited unsafe surface, known
weaknesses, and when to escalate to stronger isolation.

Current as of v0.1.0 (JIT on x86_64/AArch64, capability sandbox,
OnDisk code cache, CoW multi-instance). It is the operational companion
to DESIGN-v1's "Threat Model" section.

## Threat model

**Primary:** untrusted guest, trusted host integrator.

The guest is assumed to be an actively adversarial RISC-V binary that may
try to:

- Read or write host memory outside its own guest address space.
- Branch to or execute host code, including JIT-emitted code.
- Escape via crafted ELF headers, malformed segments, malformed `.risky`
  images, or invalid syscall arguments.
- Reach host resources (files, network, entropy, clocks, subprocesses)
  it was not granted.
- Exhaust host CPU, memory, file descriptors, or output bandwidth.
- Hang indefinitely or block the host on a syscall.
- Trigger interpreter/JIT bugs that produce incorrect architectural
  state in a way the embedder relies on (silent semantic corruption).

The host embedder is trusted to:

- Construct a `RuntimeConfig` with sensible limits for the workload.
- Grant capabilities (`Caps`) appropriate to the plugin's job — the
  default is `Caps::empty()`, deny-everything.
- Choose an appropriate `SyscallHandler` (the default `LinuxLike`
  passes-through stdio; `Deny` denies everything).
- Point native-code caches (OnDisk JIT, hybrid AOT images, or experimental
  `RISKY_REGION_CACHE_DIR`) at directories only trusted code can write
  (see below).
- Not pass adversarial values through the embedding API.

## What risky v0.1 protects against

| Threat | Defense |
|---|---|
| Out-of-bounds memory read/write | Every guest access — interpreted or JIT'd — goes through bounds + region/page permission checks. The JIT's inline fast paths check the same perms (region cache on ContigArena, page-walk cache on SparsePages) and fall back to checked helpers on any miss. |
| Executing arbitrary host code | Interpreters dispatch on a fixed `Instr` enum; there is no path from guest data to a host function pointer. The JIT emits code only from decoded instructions, never from guest bytes; indirect jumps resolve through the block cache, not raw guest addresses. |
| JIT code-page corruption | W^X discipline: code pages are written under W, then flipped to RX (`mprotect` on Linux; Apple Silicon per-thread protocol on macOS). No page is ever writable and executable simultaneously. |
| Wrong JIT output | The JIT is conformance-tested independently (18/18 upstream groups on the JIT engine itself) and differentially tested against both interpreters, in debug and release, on both backends. FP follows IEEE 754 exact-bit semantics incl. canonical NaN. |
| Permission violations (write to RX, exec from RW) | R/W/X bits enforced per region/page in all engines. RVC fetch requires X. CoW-shared pages additionally never advertise W to the JIT store path (M17.4). |
| Unauthorized host I/O | Capability sandbox, **default-deny** (M13): boundary-crossing syscalls (`openat`, socket family, `clock_gettime`, `getrandom`, `clone`/`execve`) require an explicit `Cap` grant; `openat` is path-scoped against the granted patterns. Denial = `-EPERM` (or a hard `RunOutcome::Halted` abort with `halt_on_cap_deny`). Every check fires the audit hook. |
| Over-privileged plugins | `Manifest` validation at instantiate: required caps are checked against grants by kind **and scope** (path coverage, range containment, ops subsets); mismatches fail before the guest runs. |
| Stack/heap unbounded growth | Guest stack sized by `RuntimeConfig::stack_size`; `brk` and `mmap` are bounded within pre-sized regions. Guest OOM surfaces as NULL/`-ENOMEM` to the guest, never as host allocation growth beyond `mem_size`. |
| Infinite loops | `Limits::instruction_limit` (cumulative across calls since M12.7), checked every 256 retired instructions in fast/JIT engines. Hybrid AOT pre-charges each complete block and returns `STOP_FUEL` without overshoot or retry livelock. `Limits::wall_deadline`; `CancelToken` safe to fire from any thread. |
| Syscall escape | `LinuxLike` allowlist is small; unknown numbers return `-ENOSYS`. No host filesystem passthrough by default (VFS-routed `openat`). No network. No ambient host fd inheritance. The `SyscallAudit` tracer / `risky run --audit` enumerate exactly what a plugin touches. |
| Malformed ELF / `.risky` / hybrid-AOT input | `risky-elf` validates magic, class, endian, machine, type, and all header offsets/sizes with typed errors (fuzzed in M3). `.risky` images are magic- and version-checked. Hybrid AOT validates framing, bounded sizes/ranges, payload SHA-256, exact ELF SHA-256, native ABI, unique aligned PCs, and then copies code into one W^X mapping. An explicitly configured invalid image fails module construction. |
| Engine drift | Differential runner covers the upstream conformance corpus + local fixtures across ref/fast/JIT — same `RunOutcome`, same final CPU state. |
| Stale/foreign JIT cache blocks | OnDisk cache entries are keyed by module SHA-256 + JIT version + host arch + host OS + cache ABI + memory backend; any mismatch is a miss. Experimental Cranelift-region blobs are keyed by native ABI + complete region graph and include a payload SHA-256. Hybrid AOT images additionally require the exact ELF SHA-256 and current AOT ABI before W^X installation. Helper addresses are re-materialized for the current process on load (baseline cache reuse is same-process in v0.1). |

## What risky v0.1 does **not** protect against

- **A writable native-code cache directory or AOT artifact.** The baseline
  OnDisk, hybrid AOT, and experimental Cranelift-region formats are keyed and
  corruption-checked but **not signed**. Anything that can write them can inject
  native code that risky will map executable.
  Treat the cache dir with the same trust as the risky binary itself
  (they are opt-in via `ModuleConfig::with_ondisk_cache_dir`,
  `ModuleConfig::with_aot_image`, or `RISKY_REGION_CACHE_DIR`; don't point
  any of them at guest- or tenant-writable storage). SHA-256 detects
  corruption and mismatches; it does not authenticate a malicious writer.
- **Side channels.** Timing, cache, branch-predictor side channels
  between the guest and the host process (or co-tenant guests in the
  same process). `Cap::Time { resolution }` exists to coarsen guest
  clocks, but mitigations are best-effort. **Do not run multiple
  mutually-distrustful guests in one host process.**
- **Spectre-class transient execution attacks** against the host. No
  hardening in v0.1; treat the host process as part of the guest's
  blast radius.
- **Malicious host embedder.** A host that grants
  `Caps::permissive_legacy()`, wires a passthrough `SyscallHandler`,
  or scribbles via `Runtime::mem()` is outside the model.
- **Denial of service against the host kernel** via syscall
  amplification beyond risky's per-call cost (limits cap the *count*
  of syscalls, not downstream kernel work per call).
- **Bit-identical output across hosts** (consensus/replay). FP
  transcendentals follow libm; results may differ across libm
  versions. risky is not a consensus-grade VM.

## Audited unsafe surface

`unsafe` is concentrated where the JIT meets host memory, and is
banned from growing silently (`unsafe_op_in_unsafe_fn = "deny"`
workspace-wide):

- `risky-jit/src/execmem.rs` — mmap/mprotect of code pages, the W^X
  flip, and the call into emitted code.
- `risky-jit/src/helpers.rs` — the JIT↔runtime helper ABI: raw-pointer
  reads/writes of CPU/memory state passed from emitted code. Function
  addresses cross as `*const () as usize`.
- `risky-jit/src/{codegen,x86_64,aarch64}.rs` — patching emitted
  buffers and pool entries.
- `risky-runtime/src/jit.rs` — reloading OnDisk cache blocks into
  executable mappings.
- `risky-runtime/src/aot.rs` — validating module-keyed AOT artifacts,
  copying them into a shared W^X mapping, and calling the native AOT ABI.
- `risky-memory/src/arena.rs` — the region-cache raw-pointer fast path
  the JIT reads through.

Every emitted-code path is exercised by the conformance corpus × the
differential runner in CI; the helper ABI is additionally covered by
the JIT unit tests. Third-party `unsafe` we rely on: `libm`
(pure-Rust math), `sha2` (asm feature, cache keying), `criterion`
(dev-only), proc-macro derives (`thiserror`, `serde`).

## Sandbox boundary checklist (per `Runtime`)

To deploy risky against untrusted code, audit:

- [ ] `caps` — start from `Caps::empty()` (the default) and grant the
      minimum. `permissive_legacy()` is a migration aid, not a
      production configuration.
- [ ] `halt_on_cap_deny(true)` if a capability violation should kill
      the plugin rather than surface `-EPERM`.
- [ ] `manifest` declared by the plugin and validated — fail fast
      beats mid-run denials.
- [ ] `mem_size` bounded to what you can afford.
- [ ] `limits.instruction_limit > 0` (tighten for short workloads);
      `limits.wall_deadline` set for any guest you don't trust to
      terminate; `limits.cancel` plumbed if you need external stop.
- [ ] A `Tracer` attached if you need an audit trail
      (`on_syscall(nr, args)` + `on_cap_check` give you every
      boundary crossing with arguments).
- [ ] `syscalls` is `Deny` or a minimal custom handler if your guest
      shouldn't print to host stdio; `LinuxLike` passes writes through
      to host stdout/stderr by default.
- [ ] Native-code cache dirs and AOT artifacts (if enabled) writable only
      by trusted code.
- [ ] argv/envp you pass become guest-visible — no secrets.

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
- You enable host fd / filesystem passthrough.
- Your workload demands defense-in-depth beyond a single memory-safe
  process boundary.

In-process isolation is fast and adequate for many embeddings; it is not
a replacement for OS-level process isolation against a sophisticated
attacker.
