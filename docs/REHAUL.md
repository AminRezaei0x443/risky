# rc-0.8-rehaul: a small runtime foundation

This branch starts from `origin/rc-0.8` (`ca81b01`). Its first milestone is a
runtime with explicit build boundaries, preserved execution behavior, and tests
that exercise each supported profile independently. Package versions remain
unchanged during the branch work; these API and default changes require a release
note and version decision before publication.

## Product direction

Risky should make reusable tools practical to trust: run compatible code with
clear permissions and compute budgets, retain evidence of what happened, and let
individuals or teams personalize and share those tools. JavaScript and Python
would run through compatible guest runtimes; native programs must target the
supported RISC-V environment.

The intended product layers are:

1. A dependable execution engine with checked guest memory and an explicit host
   boundary.
2. Usable file and network permissions, temporary workspaces, and bounded compute.
3. Reproducible tool packages, artifact identity/signatures, and execution receipts.
4. Team sharing, reusable customization, and easy local/cloud deployment.
5. Context, LLM/subagent host calls, safe skill execution, and eventually discovery
   through a marketplace.

These are staged goals, not a claim that all are implemented. Signatures establish
artifact identity; they do not establish that code is benign. Skills expressed as
instructions also need orchestration policy: sandboxing their executable tools
alone does not constrain everything an agent can do.

## Architecture implemented on this branch

```text
Guest ELF
  -> risky-elf (loader; Linux initial stack only with linux)
  -> risky-memory (contiguous; sparse optional)
  -> risky-core (CPU, reference + fast interpreter, host-call ABI)
  -> risky-runtime (instance, limits, capabilities, tracing, host dispatch)
       + linux: risky-syscall adapter + VFS
       + jit: risky-jit native dispatch
       + optional snapshot / typed / audit / image-cache APIs

Separate: capsule / gateway / CLI
Separate experiments: scheduler / signals / netpoll / consensus gas
Separate workspace: external emulator comparison dependencies
```

The default runtime's normal dependency graph contains the three small internal
crates, `thiserror` (and its proc-macro dependencies), and `libm`. It does not pull
in `risky-jit`, `risky-syscall`, `libc`, `sha2`, `serde`, `postcard`, or Cranelift.
`scripts/check-minimal.sh` guards that boundary. Criterion remains a development
dependency; normal dependencies and test dependencies are different measurements.
No binary-size or throughput improvement is claimed without a new measurement.

Concrete changes:

- Moved `SyscallHandler`, `SyscallContext`, `SyscallOutcome`, `AllocError`, and the
  deny-all handler into `risky_core::host`; kept syscall-crate re-exports.
- Made native JIT state in the CPU conditional. Minimal builds contain neither
  its code caches nor dispatch path. `Engine::Jit` remains source-compatible and
  falls back to `Fast` when native compilation is unavailable.
- Made Linux process setup and its handler optional. With no `linux` feature,
  `Runtime` defaults to `Deny` and does not build a Linux stack. A request for
  Linux stack setup without the feature returns an error.
- Split shared loading/layout, Linux constructors, baseline native dispatch, and
  experimental trace compilation into separate modules. Both memory constructors
  use the same layout setup and configure custom handlers consistently.
- Added checked arena/stack geometry and a loader page-size validation.
- Gated sparse memory, runtime snapshots, typed calls, audit/replay, and `.risky`
  serialization. Existing capability checks and generic tracer hooks remain in
  the default runtime.
- Moved unrelated scheduler, signals, netpoll, and consensus-gas modules to the
  unpublished `risky-experiments` crate, preserving their tests.
- Moved ckb-vm/libriscv comparison tools and their native dependencies to
  `lab/runtime-comparisons`, outside the main workspace dependency resolution.
- Selected `risky-runtime` as the sole default workspace member. Product crates
  explicitly enable the runtime features they use.

The optional baseline JIT still includes persistent code-cache support and its
internal sparse-memory helpers. Low-level contiguous arena snapshot helpers also
remain in the memory crate; the optional `snapshot` feature gates runtime-level
snapshot APIs. This is an incremental separation, not a rewrite of every backend.

## Migration from rc-0.8

| Previous usage | New requirement |
| --- | --- |
| Default Linux handler and Linux process stack | Enable `linux` |
| Native baseline JIT automatically linked | Enable `jit` |
| `SparsePages` directly from risky-memory | Enable that crate's `sparse` feature |
| Sparse runtime constructors | Runtime `sparse`; default Linux constructors also need `linux` |
| `Snapshot`, `snapshot`, `reset`, `instantiate_from` | `snapshot` (implies `linux`) |
| Sparse template spawning | `sparse,snapshot` |
| Typed calls / `declare_calls!` | `typed` |
| Audit records / chains | `audit` |
| `record` / `replay` | `audit,linux` |
| `Module::from_risky` / `to_risky` | `image-cache` |
| `risky_runtime::{sched,signals,netpoll,gas}` | `risky_experiments::{sched,signals,netpoll,gas}` |
| Default workspace build includes CLI | Select `-p risky-cli`; enable its `jit` feature for native execution |
| `compare`, `runtime_showdown`, `cpython_libriscv` targets | Use the comparison workspace manifest |

To preserve the former mainstream embedding surface, enable
`linux,jit,sparse,snapshot,typed,audit,image-cache`. Cranelift remains separate.
For a custom bare guest, use no features and provide a `SyscallHandler` via
`instantiate_with` or `RuntimeBuilder::build_with`. Custom operation IDs still
share the existing ECALL number space: recognized Linux numbers are capability
gated, while the handler is responsible for policy on custom operations.

## Release qualification

Supported profiles are the minimal interpreter, the Linux interpreter, and the
Linux baseline JIT on its native host architectures. Optional embedding features
must compile independently as well as together. Experimental compilation is
checked separately; it is not evidence of experimental runtime correctness.

Commands:

```sh
bash scripts/check-minimal.sh
cargo test --locked -p risky-runtime --no-default-features --features linux,sparse,snapshot,audit,typed,image-cache
cargo test --locked --workspace --features risky-runtime/linux,risky-runtime/jit,risky-runtime/sparse,risky-runtime/snapshot,risky-runtime/audit,risky-runtime/typed,risky-runtime/image-cache,risky-runtime/experimental-async
cargo test --locked --workspace --all-features --no-run
cargo check --locked --manifest-path lab/runtime-comparisons/Cargo.toml --all-targets
```

The minimal integration suite builds its own guest ELF and checks arithmetic and
host calls across available engines, budget exhaustion and repeated runs,
cancellation/deadline handling, memory faults, capability rejection, instance
independence, optional environment rejection, and invalid layout handling. A
sparse/Linux regression checks custom handler layout configuration.

For actual CPython execution (requires the RISC-V cross compiler, host Python
3.12, and build tools):

```sh
bash elfs/cpython/build.sh
RISKY_REQUIRE_GUESTS=1 cargo test --locked -p risky-runtime --release --no-default-features --features linux --test cpython_m25 -- --test-threads=1
RISKY_REQUIRE_GUESTS=1 cargo test --locked -p risky-runtime --release --no-default-features --features linux,jit --test cpython_m25 -- --test-threads=1
```

The dedicated CI job builds this fixture and makes its absence a failure. Other
historical real-runtime and upstream-conformance tests can still skip when their
external fixtures are absent; a passing workspace suite does not certify those
fixtures ran. Native ARM/macOS execution is delegated to CI; local verification
for this change is Linux x86_64.

### Local validation for this change

Verified on Linux x86_64:

- Minimal dependency guard, core/memory/ELF tests, and nine minimal integration tests passed.
- Each optional runtime feature compiled independently.
- Linux interpreter profile and supported workspace tests passed.
- CPython's two real guest tests passed in both release interpreter and baseline
  JIT builds, with missing fixtures treated as errors.
- All-feature workspace test targets compiled; minimal rustdoc passed with
  warnings denied; the ELF benchmark compiled.
- Fuzz targets, the isolated comparison workspace, and the existing AOT lab compiled.

These are correctness/build checks, not a new performance benchmark or an
independent security audit. External guest suites other than CPython were not
rebuilt for this validation.

### Known experimental failure

`cargo test -p risky-runtime --features cranelift --test region_limits` fails
`alternating_loop_forms_region_and_stops_on_exact_fuel` during background region
compilation. Both the original `rc-0.8` snapshot and this branch retired
5,001,245 instructions against an expected 5,000,003 in that test. This failure
predates the split. Keep the test and treat exact experimental fuel as unresolved;
do not use `--all-features` runtime tests as the supported release qualification.

Limits retain their existing checkpoint semantics. In particular, baseline JIT
blocks/chains can exceed an instruction threshold before returning to a check,
and a wall deadline cannot preempt a blocking host callback. A deterministic,
instruction-exact execution contract needs separate work and explicit tests.

## Next releases: grow only after each gate passes

| Stage | Deliverable | Gate before expansion |
| --- | --- | --- |
| Foundation: this branch | Minimal engine, explicit optional adapters, independent CI, migration notes | Supported profiles green; actual guest smoke tests; inspect dependency boundary |
| Permission release | Small builder API for read mounts, writable scratch space, network rules, memory/CPU/output budgets | Adversarial path and network tests; all host operations mediated; documented host-call cancellation behavior |
| Tool package release | Versioned package format, declared requirements, artifact digests/signatures, bounded execution receipts | Tamper/replay tests, canonical formats, secret-redaction rules, signing-key ownership |
| Sharing release | Reusable personal/team tool configuration, local registry and simple deployment | Reproducible installations, revocation/update behavior, authenticated access |
| Agent release | Explicit context handles and brokered LLM/subagent operations; executable skill bundles | Delegated permissions cannot expand authority; budgets propagate; receipts include child work |
| Discovery release | Marketplace and broader cloud operation | Package review/update lifecycle, abuse controls, operational isolation and quotas |

Existing capsule/gateway code is reusable groundwork, but each product stage
needs a review against its own gate. Start with one small compiled tool and one
Python tool end to end. Establish cold-start, throughput, memory, and parallel
instance measurements before promising scale. Do not expand Linux compatibility
until a concrete tool needs it. Keep experimental accelerators optional until
their correctness and performance justify supporting them.
