# Security and assurance

Risky runs an untrusted RISC-V guest inside a trusted host process. This
document describes what the runtime enforces, what it trusts without checking,
how much of that is verified, what is known to be missing, and what comes next.
Risky 0.9 is beta software. It has not been independently audited, and it is
not an end-to-end formally verified sandbox. A defect in Risky can expose the
host process, so run hostile code inside an additional operating-system
sandbox, such as a separate process with seccomp or a microVM.

## Reporting vulnerabilities

Email security@invariant.sh to report a sandbox escape, host memory
corruption, a guest-triggered host crash or hang, or a permission check that
can be bypassed. Include the revision, enabled features, host architecture,
runtime configuration, and a minimal reproducer. Report other correctness
issues through the issue tracker.

## Trust boundary

**Untrusted:** guest code and everything it controls: instructions, register
and memory contents, syscall arguments, and paths. Capsule files and ELF images
are untrusted input until they are verified.

**Trusted, not checked by Risky:**

- The host application and its runtime configuration: capabilities, limits,
  mounts, and the syscall handler.
- Custom `SyscallHandler`, `VirtualFs`, and `Mediator` implementations. They run
  with the host process's full permissions.
- Host directories mounted with `HostDirFs`, and every process that can modify
  them while a guest runs.
- Native code caches and AOT images, and whoever can write them.
- Capsule signing keys and the trusted signer set.
- The Rust compiler, the dependencies in `Cargo.lock`, the operating system,
  and the CPU.

## What the runtime enforces

### Memory

Guest memory is a separate address space with its own map. A guest load,
store, or instruction fetch succeeds only if the whole access lies inside one
mapped region with the needed permission and is aligned (data accesses to
their size, instructions to 2 bytes). Otherwise the run ends with a trap. A
rejected store changes nothing. ELF segments are mapped with the permissions
in their program headers; only a page that two segments share gets the union
of their permissions. Test-runner mode
(`RunMode::TestRunner`) is the exception: it maps every segment readable,
writable, and executable, because riscv-tests' bare-metal environment assumes
it.

Copy-on-write instances (`SparsePages`, `Runtime::instantiate_sparse_from`)
share page buffers until one side writes. A write by one instance never
becomes visible to another.

### Limits

`Limits` bounds instructions, syscalls, bytes written to standard output and
error, and wall-clock time, and accepts a cancellation token. Instruction,
wall-clock, and cancellation limits are checked at engine checkpoints. The
reference interpreter checks after every instruction. The predecoded
interpreter checks every 256 instructions, and the JIT at block exits, so both
can run past an instruction limit before stopping. A write that would exceed
the output limit is not executed. Wall-clock deadlines and cancellation cannot
interrupt a host callback that blocks. Guest memory size does not bound every
host allocation: parsed metadata, code caches, and logs are allocated by the
host.

### Permissions

`RuntimeConfig::caps` starts empty. Before each guest syscall, the mediator
checks that a capability of the required kind was granted
(`syscall_required_cap`). For `openat`, `unlinkat`, and `newfstatat` with a
path, the runtime also checks the path against `Cap::File` grants:

- The path is normalized first. `.` and `..` segments and repeated slashes are
  resolved as text, so `/data/x/../secret` is checked as `/data/secret`.
- One grant must match the path and include every operation the call needs:
  read or write for `openat`, depending on its access mode (`O_CREAT`,
  `O_TRUNC`, and `O_APPEND` also need write); write for `unlinkat`; stat for
  `newfstatat`.
- A path that cannot be read as UTF-8, or that is relative to a directory
  descriptor, is denied, because its target cannot be determined.

A denied call returns `-EPERM` to the guest, or ends the run when
`RuntimeConfig::halt_on_cap_deny` is set. Reads and writes on an open
descriptor are not checked again; the descriptor keeps the access mode it was
opened with.

Other capability scopes are not enforced per operation. `Cap::Mem` ranges,
`Cap::Net` targets, the `Cap::Spawn` allowlist, `Cap::Time` resolution, and
`Cap::Rng` sources are only compared with a manifest at admission. Calls such
as `faccessat`, `readlinkat`, and `statx` are not path-checked; `LinuxLike` does
not service them, and a custom handler that does must confine them itself.

### Host directories

`HostDirFs` exposes one host directory to the guest, read-only unless created
with `.writable(true)`. A guest path cannot name anything outside that
directory: `..` cannot climb above it, a symlink is followed only if its target
is inside it, a file is created only when no entry of that name exists, and
unlinking removes the entry itself, never a symlink's target. A guest can hold
at most 256 open files per mount by default (`max_open_files`).

On Linux 5.6 and later the kernel enforces this: every lookup is
`openat2(2)` relative to a descriptor for the mount root with
`RESOLVE_BENEATH`, and files are then used through descriptors, so no
concurrent change to the tree can lead a lookup outside the mount. Only
relative symlinks are followed in this mode; absolute ones are refused.

Elsewhere, or where a seccomp filter blocks `openat2`, `HostDirFs` falls back
to checking each path in the host process just before the operation. Those
checks are not atomic with it: if another process renames or replaces a
directory inside the mount between the check and the operation, the guest can
reach a file outside the mount. `HostDirFs::kernel_confined` says which mode is
in use; without it, mount only directories that nothing untrusted can modify
while the guest runs.

### Signed capsules and the gateway

A capsule signature proves that a trusted key signed the package. It says
nothing about whether the tool behaves well. `risky-gateway` refuses capsules
from signers that are not in its trusted set unless trusting any signer is
turned on explicitly for development. It intersects each capsule's declared
capabilities with a host policy that by default allows only instruction
budgets, coarse time, and randomness. Every tool call runs in a fresh runtime
with default instruction, syscall, and wall-clock limits.

Audit hash chains detect edits inside a chain. Detecting truncation or a
complete rewrite needs a separately trusted copy of the head hash.

### Native code

The baseline JIT runs guest code as host machine code in the host process.
Its inline memory accesses apply the same bounds, alignment, and permission
checks as the interpreter, and fall back to helper calls otherwise. Only
trusted code should write JIT caches or AOT images: their hashes and ABI checks
detect corruption, but they do not stop an attacker who can replace both the
code and its metadata. The Cranelift tiers are experimental and x86-64 only.

### Side channels

Execution in the same process gives no protection against timing, cache, or
speculative-execution side channels. Use operating-system isolation when the
threat model includes them.

## Known limitations

- **Self-modifying code:** `FENCE.I` does not invalidate predecoded or compiled
  code, so the predecoded interpreter and the JIT keep running the old
  instructions. Guests that generate code at run time, such as language
  runtimes with their own JIT, need the reference interpreter.
- **Not delivered to the guest:** AMO faults on the read half report a load
  fault. Writes to read-only CSRs are ignored instead of trapping. Traps are
  reported to the host, never to a guest handler. See
  [`docs/isa-profile.md`](docs/isa-profile.md).
- **Randomness is zeros by default:** `getrandom` and `AT_RANDOM` come from
  `LinuxLike::entropy`, which is `Zeros` unless the embedder installs
  `OsEntropy` or `Seeded`, so by default stack canaries and hash seeds inside
  the guest are predictable. This keeps runs reproducible; it does not affect
  the host.
- **Memory layout:** `mmap` and `munmap` enforce permissions only within the
  mmap region, and address space is reclaimed only in LIFO order. Parts of
  the brk heap and mmap region that have not been handed out are readable and
  writable from the start. `MAP_FIXED` and file mappings are not supported.
- **`HostDirFs` without `openat2`:** the check-then-use race described above.

Not yet verified:

- The JIT's correctness beyond differential testing and fuzzing; there is no
  proof that compiled blocks match the interpreter.
- Guest memory confinement for `SparsePages` and for configurations with many
  mappings, beyond tests and the TLA+ model.
- The Cranelift tiers, async execution, snapshots, and the image cache.

## Verification status

### Proved or model-checked

These are checks of bounded models, not proofs of the whole runtime. Each
states what it covers.

| Claim | Method | Bounds and assumptions |
| --- | --- | --- |
| A `ContigArena` access succeeds exactly when it lies in one mapped region with the needed permission, and returns the right offset | Kani (`checked_access_respects_mapping`) | One mapping in a 16-byte arena at a symbolic base; all widths and permissions |
| ELF segment-end rounding matches exact arithmetic or reports overflow | Kani (`aligned_end_matches_wide_arithmetic`) | All `u64` inputs and power-of-two alignments |
| Per-page permission merging gives each page exactly the union of the segments covering it | Exhaustive test (`page_permissions_match_the_per_address_union`) | Every list of 1 to 3 ranges with endpoints 0..=4 and every permission set |
| Capability range and file-operation coverage are sound | Kani, 3 harnesses in `risky-runtime` | All inputs |
| Experimental signal-set operations | Kani, 3 harnesses in `risky-experiments` | All inputs |
| Copy-on-write instances observe only their own writes, including through the native store cache | TLA+ `CowJitCache` | 3 instances, 3 page buffers, 2 values |
| Every host file effect is covered by a grant with the right operation, with or without descriptor reuse | TLA+ `DescriptorLifecycle` | 2 paths, 3 descriptors |
| Grants stay within policy, and every effect follows an allowing decision | TLA+ `PermissionTrail` | 3 operations, 3 calls |
| Budgets never exceed the limit; cancellation stops dispatch and eventually the run | TLA+ `ExecutionBudget` | Limit 5, slices of at most 2 |
| Futex mutual exclusion; no starvation under round-robin scheduling | TLA+ `FutexMutex`, `FutexMutexRR` | 2 to 3 threads |
| Native code runs only installed, mapped blocks of the runtime's own module, including after CPU state is copied between runtimes; links point at installed successors | TLA+ `CodeLifecycle` (and `CodeLifecycle_stale_ibc`, which finds the bug fixed in 0.10) | 2 modules, 2 runtimes racing to compile, 2 blocks |
| The JIT's IR for a block (after lowering, CSE, and DCE) has the guest block's effect on registers, memory, next PC, and memory accesses, for all inputs; the x86-64 code the IR backend emits has the IR block's effect on every path, including the link budget | Translation validation with Z3 (`risky-jit-validate`): one proof per block | Random blocks and every block start in the committed guest ELFs; executions without memory faults. See [`tools/jit-validation/README.md`](tools/jit-validation/README.md) |
| One reference-interpreter step agrees with the Sail RISC-V model's `execute`: for each input exactly one Sail path holds, and Risky's registers, next PC, memory accesses, and trap match it | Kani, 278 harnesses in `risky-sail-equiv` generated from Isla traces of the model | RV64I, M, the AMOs, and integer C, each with three register patterns; all immediates, register values, instruction addresses, and memory contents, except that the 33 proofs of `MULH*`, division, and remainder bound the arithmetic operands to 8-bit and boundary values. Accesses are to RAM, with no PMP or address translation. Trusts Isla, the generator, and one rewrite of the model. See [`tools/sail-equiv/README.md`](tools/sail-equiv/README.md) |

The TLA+ models describe the protocols in the code but are not mechanically
linked to it. See [`tools/tla/README.md`](tools/tla/README.md).

### Tested against independent references

| Evidence | What it compares | Coverage |
| --- | --- | --- |
| riscv-tests (pinned) | Pass signals of physical-mode RV64 tests on all three engines | `rv64ui`, `um`, `ua`, `uc`, `uf`, `ud`; `ma_data` skipped because misaligned accesses trap |
| riscv-arch-test 3.10.0 against Sail RISC-V 0.16 | Full signature memory, word by word, on all three engines | I, M, A, C, F, D, and Zifencei: 1,183 tests. All match except `FENCE.I` on the predecoded interpreter and the JIT, the one entry in an exact list of known deviations |
| Sail integer signature | 160 results of 20 RV64IM operations | Boundary and seeded random operands |
| FP flag vectors | Results and exception flags of individual instructions, with expected values from Sail | Division, conversions, FMA, and conversion bounds |
| Host FPU oracle | Results and exception flags of every rounding F and D operation against x86 SSE and FMA3 in four rounding modes | Random operands weighted toward subnormals, range edges, and exact cases; RMM is checked by riscv-arch-test only |
| Differential runner | Outcome, complete trap value, registers, PC, `instret`, `fcsr`, all guest memory, and captured output across engines | riscv-tests and local fixtures |
| RV64 Linux 6.12 under QEMU | Results of 118 system call cases, run as PID 1 on a real kernel and under `LinuxLike` | Every handled call; 110 cases match and 8 documented deviations are checked exactly. See [docs/syscalls.md](docs/syscalls.md) |
| TLA+ trace replay | 600 random `DescriptorLifecycle` behaviors, refused attempts included, performed as real calls | Outcomes, assigned descriptors, and host file effects |
| Fuzzing | Twelve targets with models, round trips, or a second implementation as oracles, run for two minutes each on every pull request and for an hour each night with ClusterFuzzLite | See [`fuzz/README.md`](fuzz/README.md) for coverage of each target |
| Miri | Undefined behavior in unit tests | `risky-memory`, `risky-core`, and `risky-elf` |

## Roadmap

Assurance work proceeds one boundary at a time:

1. **ISA milestone.** One reference step is proved to match the Sail step
   for the integer instructions (see
   [`tools/sail-equiv/README.md`](tools/sail-equiv/README.md)). Next: F and
   D, CSRs, and `LR`/`SC`, and that a step preserves the memory invariant.
2. **Syscalls and permissions.** Extend the Linux comparison to error paths
   that need more setup (`MAP_FIXED`, file mappings, terminals), and replay
   the `PermissionTrail` and `ExecutionBudget` models against the code as
   `DescriptorLifecycle` is.
3. **JIT.** The IR path (lowering, CSE, DCE) and the x86-64 IR backend's
   machine code are validated block by block with Z3, and the code lifecycle
   is modeled in TLA+ (see
   [`tools/jit-validation/README.md`](tools/jit-validation/README.md)).
   Next: the AArch64 backend's machine code, the direct emitters, and fault
   paths.
4. **Fuzzing.** Fuzz the snapshot, AOT image, and capsule-gateway inputs,
   and track corpus coverage of each target over time.
5. **Hardening.** Bound memory and file use per guest beyond file
   descriptors (disk usage, staged buffers), and give `HostDirFs` a
   confinement primitive on hosts without `openat2`.

## Running the checks

```sh
bash scripts/check-tla.sh                       # TLA+ models
bash scripts/tla-traces.sh --check && cargo test -p risky-runtime --features linux --test tla_traces
bash scripts/linux-diff.sh                      # system calls against RV64 Linux under QEMU
cargo kani -p risky-memory                      # also risky-elf, risky-runtime, risky-experiments
bash scripts/sail-equiv.sh --check && bash scripts/sail-equiv.sh --kani -j 6   # interpreter against Sail
bash scripts/jit-validate.sh                    # JIT IR path and x86-64 backend, block by block, with Z3
cargo test -p risky-sail-equiv --release        # the same checks on random inputs
cargo +nightly miri test -p risky-memory --lib  # also risky-core, risky-elf
bash scripts/build-riscv-tests.sh && cargo test -p risky-runtime --features linux,jit --test upstream_riscv_tests --test differential
bash scripts/build-arch-tests.sh && RISKY_REQUIRE_ARCH_TEST=1 cargo test -p risky-runtime --features jit --test arch_test
SAIL_RISCV=/path/to/sail_riscv_sim bash scripts/check-sail-integer.sh
bash scripts/seed-fuzz.sh && cargo +nightly fuzz run <target> -- -max_total_time=60
```

The CI workflow runs the conformance, arch-test, Sail, and differential
checks, and the `Assurance` workflow runs TLC, Kani (including the Sail
proofs), Miri, and a two-minute fuzz run per target.

### Recorded results

Recorded on 2026-11-30 on x86-64 Linux (AMD Ryzen 5 3600) with rustc 1.98.1.
Rows marked † were last rerun on 2026-11-23 at `cf34db7`, and no later change
touched what they check. They describe that revision and host only. The
AArch64 JIT, riscv-tests, and riscv-arch-test were also run under qemu user
mode on 2026-11-30; CI repeats them on native arm runners.

| Check | Toolchain | Result |
| --- | --- | --- |
| Workspace tests with CI features (`--features risky-runtime/linux,risky-runtime/jit`) | rustc 1.98.1 | 513 passed, 0 failed, 1 ignored |
| Kani harnesses † | Kani 0.68.0, CBMC 6.11.0 | 8 of 8 verified (`risky-memory` 1, `risky-elf` 1, `risky-runtime` 3, `risky-experiments` 3) |
| JIT validation (`scripts/jit-validate.sh`) | Z3 4.12.6 | Every block equivalent: 40,000 random blocks, and all 96,086 lowered blocks of the committed guest ELFs; 317,340 x86-64 paths |
| Interpreter against Sail (`scripts/sail-equiv.sh --kani`) | Kani 0.68.0, CBMC 6.11.0, Isla `e9b5d94`, Z3 4.12.6 | 278 of 278 verified, one to seven minutes each, under 7 GB of memory each; `generated.rs` regenerates identically from the pinned model |
| Exhaustive page-permission test † | rustc 1.98.1 | Pass |
| TLA+ models | TLA+ tools v1.8.0, OpenJDK 21 | All 12 configurations give their expected result |
| Miri | nightly-2026-08-21 | `risky-memory` 22, `risky-core` 31, and `risky-elf` 8 unit tests pass; no undefined behavior reported |
| riscv-tests | `riscv64-linux-gnu-gcc` | 109 of 109 on each engine, `ma_data` skipped |
| Differential runner | rustc 1.98.1 | 8 of 8 suites agree |
| riscv-arch-test 3.10.0 against Sail 0.16 | Sail RISC-V 0.16 | I 51/51, M 13/13, A 18/18, C 34/34, F 360/360, D 706/706, Zifencei 1/1 reference and 0/1 predecoded and JIT (the one listed deviation) |
| Sail integer signature † | Sail RISC-V 0.16 | All engines match |
| Fuzzing, from the seed corpora | cargo-fuzz 0.13.2, nightly-2026-08-21 | Runs on 2026-11-30: `decode` 30.5M and `engine_diff` 17.5K in 60 s; `arena_ops` 1.2M, `jit_cache` 6.9M, `risky_image` 0.36M, `sparse_ops` 0.1M, `syscall_args` 0.1M, and `hostdir_paths` 0.12M in 45 to 180 s. The three bugs `jit_cache`, `risky_image`, and `syscall_args` found are fixed (see [`fuzz/README.md`](fuzz/README.md#findings)); the runs after the fixes found nothing. Runs at `cf34db7` (†): `elf_parse` 2.7M, `module_from_elf` 1.6M, `elf_load` 35K, `capsule_decode` 1.2M |
