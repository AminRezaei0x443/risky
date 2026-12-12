# Security and assurance

Risky runs an untrusted RISC-V guest inside a trusted host process. This
document describes what the runtime enforces, what it trusts without checking,
how much of that is verified, what is known to be missing, and what comes next.
Risky 0.10 is beta software. It has not been independently audited, and it is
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

`mmap`, `mprotect`, and `munmap` change these permissions at run time, and
every engine observes the change, including code the JIT compiled before it.
Once any pre-decoded code is no longer executable, the predecoded
interpreter and the JIT fetch through memory, as the reference interpreter
does, until it is executable again. Memory that `mmap` hands out again, or
that `madvise(MADV_DONTNEED)` discards, reads as zero.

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
checks as the interpreter, and fall back to helper calls otherwise. Persisted
native code records what it depends on and is recompiled when that differs:
the on-disk JIT cache records the module hash, the ABI version, the data
layout (`risky_jit::layout_fingerprint`), and the absolute helper addresses
(`risky_jit::helper_fingerprint`), so in practice a cache file is reused
only by the process that wrote it. AOT images and the Cranelift region cache
record the layout as well. Only trusted code should write JIT caches or AOT
images: these checks detect corruption and mismatches, but they do not stop
an attacker who can replace both the code and its metadata. The Cranelift
tiers are experimental and x86-64 only.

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

- The parts of the JIT that translation validation does not cover: memory
  fault paths, the AArch64 backend's machine code, and the direct emitters,
  which compile the blocks the x86-64 IR backend does not. These are
  checked by differential testing and fuzzing only.
- The reference interpreter against Sail for F, D, CSRs, and `LR`/`SC`, and
  multiplication and division beyond the bounded operands (see the table
  below). riscv-arch-test and riscv-tests cover them by testing.
- Guest memory confinement for `SparsePages`, beyond tests and the TLA+
  model. (`ContigArena`'s memory map is proved in Lean; see the table below.)
- The Cranelift tiers, async execution, snapshots, and the image cache.

## Verification status

### Proved or model-checked

These are checks of bounded models, not proofs of the whole runtime. Each
states what it covers.

| Claim | Method | Bounds and assumptions |
| --- | --- | --- |
| `ContigArena`'s memory map: the region table stays inside the window, sorted, and disjoint; a guest access succeeds exactly when one mapped region contains it with the needed permission, at an offset inside the allocation; `map` and `protect_range` (`mprotect`, `munmap`) give exactly the bytes of their range the new permission and change nothing on error; every table change changes `perm_generation`; every byte of the native-engine load and store spans is mapped with the permission its span promises; and none of these functions panics or overflows | Lean 4 proofs (19 main theorems, `tools/lean/`) about `crates/risky-memory/src/regions.rs` as translated by Aeneas | All addresses, lengths, permissions, and window sizes, for tables of fewer than `usize::MAX / 3` regions. Trusts Aeneas and Charon (the translation), Aeneas's models of `Vec` and integer operations, Lean's kernel, and the unverified wrapper in `arena.rs` that indexes the bytes and computes the native pointers from the proved results. See [`tools/lean/README.md`](tools/lean/README.md) |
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
6. **Implementation proofs.** `ContigArena`'s memory map is proved in Lean
   about its Rust code, translated by Aeneas (see
   [`tools/lean/README.md`](tools/lean/README.md)). Next: `SparsePages`,
   and that the decoder and interpreter cannot panic on any guest input.

## Running the checks

```sh
bash scripts/check-tla.sh                       # TLA+ models
bash scripts/tla-traces.sh --check && cargo test -p risky-runtime --features linux --test tla_traces
bash scripts/linux-diff.sh                      # system calls against RV64 Linux under QEMU
bash scripts/lean-check.sh                      # Lean proofs (ContigArena memory map)
cargo kani -p risky-elf                         # also risky-runtime, risky-experiments
bash scripts/sail-equiv.sh --check && bash scripts/sail-equiv.sh --kani -j 6   # interpreter against Sail
bash scripts/jit-validate.sh                    # JIT IR path and x86-64 backend, block by block, with Z3
cargo test -p risky-sail-equiv --release        # the same checks on random inputs
cargo +nightly miri test -p risky-memory --all-features --lib  # also risky-core, risky-elf
bash scripts/build-riscv-tests.sh && cargo test -p risky-runtime --features linux,jit --test upstream_riscv_tests --test differential
bash scripts/build-arch-tests.sh && RISKY_REQUIRE_ARCH_TEST=1 cargo test -p risky-runtime --features jit --test arch_test
SAIL_RISCV=/path/to/sail_riscv_sim bash scripts/check-sail-integer.sh
bash scripts/seed-fuzz.sh && cargo +nightly fuzz run <target> -- -max_total_time=60
cargo test -p risky-runtime --features linux,cranelift   # experimental Cranelift tiers
```

The CI workflow runs the conformance, arch-test, Sail, differential, and
Linux comparison checks and the Cranelift tier tests. The `Assurance`
workflow runs TLC, the TLA+ trace check, the Lean proofs, Kani (including
the Sail proofs), JIT validation, Miri, and a two-minute fuzz run per target,
and ClusterFuzzLite fuzzes every target nightly.

### Recorded results

Recorded on 2026-12-03 for the 0.10.0 release, on x86-64 Linux (AMD Ryzen 5
3600) with rustc 1.98.1. They describe that revision and host only. CI
repeats the conformance and differential checks on every change, on x86-64
and on native AArch64 runners.

| Check | Toolchain | Result |
| --- | --- | --- |
| Workspace tests with CI features (`--features risky-runtime/linux,risky-runtime/jit`) | rustc 1.98.1 | 591 passed, 0 failed, 1 ignored |
| Cranelift tier tests (`-p risky-runtime --features linux,cranelift`) | rustc 1.98.1 | 184 passed, 0 failed, 1 ignored |
| Kani harnesses | Kani 0.68.0, CBMC 6.11.0 | 8 of 8 verified (`risky-memory` 1, `risky-elf` 1, `risky-runtime` 3, `risky-experiments` 3) |
| Interpreter against Sail (`scripts/sail-equiv.sh --kani`) | Kani 0.68.0, CBMC 6.11.0, Isla `e9b5d94`, Z3 4.12.6 | 278 of 278 verified by CI on the released interpreter (8 shards, about an hour each); `generated.rs` regenerates identically from the pinned model. The random-input test (`cargo test -p risky-sail-equiv --release`) passes |
| JIT validation (`scripts/jit-validate.sh`) | Z3 4.12.6 | Every block equivalent: 40,000 random blocks, and all 96,086 lowered blocks of the committed guest ELFs; 317,340 x86-64 paths in the 64,993 blocks the x86-64 IR backend compiles |
| TLA+ models | TLA+ tools v1.8.0, OpenJDK 21 | All 12 configurations give their expected result |
| TLA+ trace replay | rustc 1.98.1 | Traces match the model; every step replays with the model's outcome |
| System calls against RV64 Linux 6.12 (`scripts/linux-diff.sh`) | QEMU 8.2.2 | 118 cases: 110 match Linux, 8 known deviations |
| Exhaustive page-permission test | rustc 1.98.1 | Pass |
| Miri (`--all-features --lib`) | nightly-2026-08-21 | `risky-memory` 27, `risky-core` 34, and `risky-elf` 10 unit tests pass (the exhaustive page-permission test is skipped under Miri and runs natively); no undefined behavior reported |
| riscv-tests | `riscv64-linux-gnu-gcc` | 109 of 109 on each engine, `ma_data` skipped; also on the AArch64 JIT under qemu-user 8.2.2 |
| Differential runner | rustc 1.98.1 | 8 of 8 suites agree, on x86-64 and on AArch64 under qemu-user |
| riscv-arch-test 3.10.0 against Sail 0.16 | Sail RISC-V 0.16 | I 51/51, M 13/13, A 18/18, C 34/34, F 360/360, D 706/706, Zifencei 1/1 reference and 0/1 predecoded and JIT (the one listed deviation); the same on the AArch64 JIT under qemu-user |
| Sail integer signature | Sail RISC-V 0.16 | All engines match |
| AArch64 JIT unit tests (`risky-jit`, `risky-jit-validate`) | qemu-user 8.2.2 | All pass |
| Fuzzing, 60 s per target from the local corpora | cargo-fuzz 0.13.2, nightly-2026-08-21 | No crashes. Executions: `decode` 30.2M, `jit_cache` 5.7M, `elf_parse` 2.6M, `capsule_decode` 2.3M, `arena_ops` 2.0M, `module_from_elf` 1.4M, `risky_image` 0.27M, `hostdir_paths` 58K, `elf_load` 37K, `syscall_args` 30K, `sparse_ops` 21K, `engine_diff` 17K. The three bugs found during 0.10 development are fixed (see [`fuzz/README.md`](fuzz/README.md#findings)) |
