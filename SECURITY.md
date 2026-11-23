# Security and assurance

Risky runs an untrusted RISC-V guest inside a trusted host process. This
document states what the runtime enforces, what it relies on without checking,
what has been verified and how, and what is known to be missing. Risky 0.9.0 is
beta software. It has not been independently audited, and it is not an
end-to-end formally verified sandbox.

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
in their program headers. Only a page that two
segments share gets the union of their permissions. Test-runner mode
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
unlinking removes the entry itself, never a symlink's target.

These checks run in the host process just before each operation, so they are
not atomic with it. If another process renames or replaces a directory inside
the mount between the check and the operation, the guest can reach a file
outside the mount. Mount only directories that nothing untrusted can modify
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

The TLA+ models describe the protocols in the code but are not mechanically
linked to it. See [`tools/tla/README.md`](tools/tla/README.md).

### Tested against independent references

| Evidence | What it compares | Coverage |
| --- | --- | --- |
| riscv-tests (pinned) | Pass signals of physical-mode RV64 tests on all three engines | `rv64ui`, `um`, `ua`, `uc`, `uf`, `ud`; `ma_data` skipped because misaligned accesses trap |
| riscv-arch-test 3.10.0 against Sail RISC-V 0.16 | Full signature memory, word by word, on all three engines | I, M, A, C, F, D, and Zifencei: 1,183 tests, with an exact list of known deviations |
| Sail integer signature | 160 results of 20 RV64IM operations | Boundary and seeded random operands |
| FP flag vectors | Results and exception flags of individual instructions, with expected values from Sail | Division, conversions, FMA, and conversion bounds |
| Differential runner | Outcome, complete trap value, registers, PC, `instret`, `fcsr`, all guest memory, and captured output across engines | riscv-tests and local fixtures |
| Fuzzing | Seven targets with models, round trips, or a second implementation as oracles | See [`fuzz/README.md`](fuzz/README.md) for coverage of each target |
| Miri | Undefined behavior in unit tests | `risky-memory`, `risky-core`, and `risky-elf` |

### Defects found and fixed in the 0.9.0 cycle

The verification work above found these defects, which are now fixed and
covered by regression tests:

- **Permission bypasses:**
  - `..` segments in `openat` paths escaped a `Cap::File` scope.
  - Unreadable paths skipped the path check.
  - `unlinkat` and `newfstatat` were not checked at all.
  - `FileOps` were not enforced.
- **Host directory escapes:**
  - Creating through a dangling symlink wrote outside a writable mount.
  - `unlinkat` deleted symlink targets and the mount root.
- **Host memory safety and crashes:**
  - AArch64 JIT inline accesses near the end of a region read or wrote up to 7 bytes past it.
  - Guest-chosen lengths in `write`, `writev`, `mmap`, `munmap`, and `lseek` could panic the host.
  - Malformed ELF header tables panicked the parser.
- **Cross-instance writes:** after `instantiate_sparse_from`, an AArch64 JIT store from the template could write into memory the spawned instance shares.
- **Missing limits:**
  - `output_byte_limit` was never enforced.
  - The gateway ran capsules from any signer, with declared capabilities and no limits.
- **ISA and engine divergences:**
  - Fused `auipc`/`jalr` dropped a register write.
  - Several FP exception flags were wrong, and FNMADD/FNMSUB gave the wrong zero sign.
  - `c.mv x0` was rejected.
  - JIT misaligned accesses succeeded.
  - JIT counter reads and fault accounting were off.
  - Illegal-instruction trap values differed between engines.
- **Loader:**
  - Adjacent segments were merged into read-write-execute memory.
  - Oversized `p_filesz` was not rejected.

### Known deviations and open issues

- **Floating-point rounding modes are ignored.** Arithmetic always rounds to
  nearest-even and float-to-integer conversion always truncates. The
  exception-flag gaps in [`known-deviations.tsv`](tools/arch-test/known-deviations.tsv)
  also remain: missing UF and OF for tiny and overflowing FMA and double
  results, and spurious NX in some FMS and division cases. Fixing both needs a
  software floating-point implementation.
- **Self-modifying code:** `FENCE.I` does not invalidate predecoded or compiled
  code, so the predecoded interpreter and the JIT keep running the old
  instructions. Linux guests map code read-execute, so they can only modify
  code they have remapped as writable.
- **Not delivered to the guest:** AMO faults on the read half report a load
  fault. Writes to read-only CSRs are ignored instead of trapping. Traps are
  reported to the host, never to a guest handler. See
  [`docs/isa-profile.md`](docs/isa-profile.md).
- **Not bounded per guest:** host file descriptors opened through `HostDirFs`.
- **`AT_RANDOM` and `getrandom`:** deterministic, so stack canaries are
  predictable inside the guest.
- **Memory reuse:** recycled `mmap` memory is not zeroed, and `mprotect` has no
  effect.
- **Initial stack:** its size is not checked against argv and envp.
- **`HostDirFs` race:** the check-then-use race described above. Closing it
  needs `openat2` with `RESOLVE_BENEATH` or an equivalent primitive.

### What is not verified

- The JIT's correctness beyond differential testing and fuzzing; there is no
  proof that compiled blocks match the interpreter.
- The Linux syscall subset against real Linux behavior.
- Guest memory confinement for `SparsePages` and for configurations with many
  mappings, beyond tests and the TLA+ model.
- The Cranelift tiers, async execution, snapshots, and the image cache.

## Next steps

The verification plan
proceeds one boundary at a time:

1. **ISA milestone.** A single-hart interpreter with syscalls disabled,
   contiguous memory, and the profile in
   [`docs/isa-profile.md`](docs/isa-profile.md): implement rounding modes and
   the remaining flags, then prove that one reference step matches the Sail
   step for each supported instruction and preserves the memory invariant.
2. **Syscalls and permissions.** Give each supported syscall a contract for
   what the guest observes and what the host may do, compare the Linux subset
   with native RV64 Linux, and turn TLA+ traces into Rust tests.
3. **JIT.** Validate compiled blocks against the reference semantics with an
   SMT solver, starting with integer and checked memory operations, and model
   the code lifecycle (publish, link, invalidate, free) in TLA+.
4. **Fuzzing.** Add targets for syscall arguments, host directory paths,
   `SparsePages`, and image decoding, and run all targets continuously.

## Running the checks

```sh
bash scripts/check-tla.sh                       # TLA+ models
cargo kani -p risky-memory                      # also risky-elf, risky-runtime, risky-experiments
cargo +nightly miri test -p risky-memory --lib  # also risky-core, risky-elf
bash scripts/build-riscv-tests.sh && cargo test -p risky-runtime --features linux,jit --test upstream_riscv_tests --test differential
bash scripts/build-arch-tests.sh && RISKY_REQUIRE_ARCH_TEST=1 cargo test -p risky-runtime --features jit --test arch_test
SAIL_RISCV=/path/to/sail_riscv_sim bash scripts/check-sail-integer.sh
bash scripts/seed-fuzz.sh && cargo +nightly fuzz run <target> -- -max_total_time=60
```

CI runs all of these. The `Assurance` workflow runs TLC, Kani, Miri, and a
two-minute fuzz run per target.

### Recorded results

Recorded on 2026-11-23 on x86-64 Linux (AMD Ryzen 5 3600) with rustc 1.98.1,
on the working tree committed as `cf34db7`. These results describe that
revision and host only. The AArch64 JIT, differential, riscv-tests, and
copy-on-write isolation tests were run under qemu user mode during
development; CI repeats them on native arm runners.

| Check | Toolchain | Result |
| --- | --- | --- |
| Workspace tests with CI features | rustc 1.98.1 | 519 passed, 0 failed, 1 ignored |
| Kani harnesses | Kani 0.68.0, CBMC 6.11.0 | 8 of 8 verified (`risky-memory` 1, `risky-elf` 1, `risky-runtime` 3, `risky-experiments` 3) |
| Exhaustive page-permission test | rustc 1.98.1 | Pass |
| TLA+ models | TLA+ tools v1.8.0, OpenJDK 21 | All 10 configurations give their expected result |
| Miri | nightly-2026-08-21 | `risky-memory` 22, `risky-core` 17, and `risky-elf` 8 unit tests pass; no undefined behavior reported |
| riscv-tests | `riscv64-linux-gnu-gcc` | 109 of 109 on each engine, `ma_data` skipped |
| Differential runner | rustc 1.98.1 | 8 of 8 suites agree |
| riscv-arch-test 3.10.0 against Sail 0.16 | Sail RISC-V 0.16 | I 51/51, M 13/13, A 18/18, C 34/34, F 172/360, D 377/706, Zifencei 1/1 reference and 0/1 predecoded and JIT; every other result is a listed deviation |
| Sail integer signature | Sail RISC-V 0.16 | All engines match |
| Fuzzing, 60 s per target from the seed corpora | cargo-fuzz 0.13.2, nightly-2026-08-21 | No findings. Runs: `decode` 31.6M, `elf_parse` 2.7M, `module_from_elf` 1.6M, `elf_load` 35K, `arena_ops` 1.1M, `engine_diff` 17K, `capsule_decode` 1.2M |
