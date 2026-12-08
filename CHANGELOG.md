# Changelog

## Unreleased

### Verification

- `ContigArena`'s memory map is verified with Verus. The region table and
  every decision made with it (access checks, `map`, `protect`,
  `protect_range`, coverage for `zero_range`, `is_executable`, snapshot
  validation, and the native-engine load and store spans) moved into a new
  module whose specifications are proved against the code: the table stays
  well formed for every value, an access succeeds exactly when one mapped
  region contains it with the required permission, `protect_range` gives
  exactly the bytes of its range the new permission, every table change
  changes `perm_generation`, and every byte of the native spans has the
  permission its span promises. This replaces the Kani harness, which
  covered one region in a 16-byte window. See
  [tools/verus/README.md](tools/verus/README.md).
- `risky-memory` depends on `vstd`, Verus's library. Its specifications and
  proofs are erased in a normal build; the executable code is unchanged in
  behavior and performance (interpreter benchmarks within 3% of 0.10.0).
- The Assurance workflow runs the Verus proofs (`scripts/verus.sh`).

## 0.10.0 (2026-12-03)

Assurance release. Floating point follows every RISC-V rounding mode with
exact exception flags; guest memory permissions, randomness, and host file
access are hardened; system calls are compared with real Linux; the
reference interpreter is proved against the Sail model; and the JIT's IR
path and x86-64 code are validated block by block. It fixes a use-after-free
reachable by moving CPU state between runtimes, and changes the API (see
[Breaking API changes](#breaking-api-changes)).

### Floating point

- Every rounding mode is implemented: static `rm` values RNE, RTZ, RDN, RUP,
  and RMM, and the dynamic mode, which reads `frm`. Float-to-integer
  conversions round as `rm` selects instead of always truncating.
- Exception flags follow IEEE 754 exactly, with tininess detected after
  rounding. This fixes missing UF and OF for FMA and double-precision results
  and spurious NX in FMA, division, and square root.
- A reserved static `rm` (5 or 6) is an illegal instruction, and so is the
  dynamic mode with `frm` set to 5, 6, or 7.
- riscv-arch-test F and D suites now match Sail on every engine; the 561
  floating-point entries are gone from the known-deviation list.
- Rounding uses `rustc_apfloat` (LLVM's `APFloat`, Apache-2.0 WITH
  LLVM-exception), with a fast path for round-to-nearest-even. `risky-core` no
  longer depends on `libm`. FP-heavy guests run about 10 to 20% slower than
  in 0.9.1.
- The floating-point helper takes the rounding mode in its operation tag, so
  the on-disk JIT cache ignores files from earlier versions and recompiles
  their blocks; they would otherwise round every operation to nearest even.
  (The cache ABI is 4 in this release; see Hardening.)

### Hardening

- `mmap` applies its `prot`, and memory it hands out again reads as zero.
  `munmap` makes the unmapped range inaccessible, `mprotect` changes
  permissions anywhere in guest memory, and `madvise(MADV_DONTNEED)` zeroes.
  Code the JIT compiled before such a change observes it, for data accesses
  and for execution: once any pre-decoded code is no longer executable, the
  fast interpreter and the JIT fetch through memory, as the reference
  interpreter does, until it is executable again. A `munmap` whose
  permission change the memory rejects returns `ENOMEM` and changes
  nothing.
- Persisted native code is tied to the data layout it was compiled
  against. `risky_jit::layout_fingerprint` hashes the sizes and field
  offsets generated code uses. The on-disk JIT cache (format 4, ABI 4), AOT
  images (ABI v3, checked on load and on `install`, however the artifact was
  restored), and the experimental Cranelift region cache (key v3) record it
  and reject or miss code compiled against another layout. This release
  moves `ContigArena`'s native-access fields, so caches and images from
  earlier versions are recompiled instead of reading the wrong fields.
- `getrandom` and `AT_RANDOM` take their bytes from `LinuxLike::entropy`:
  `Zeros` (the default, reproducible), `OsEntropy`, or `Seeded`.
- The loader checks that argv, envp, and auxv fit in the stack and returns
  `LoadError::StackTooSmall` instead of writing below it.
- `HostDirFs` resolves every path with `openat2(RESOLVE_BENEATH)` on Linux
  5.6 and later, closing the check-then-use race with other host processes.
  In that mode absolute symbolic links are refused. It also limits open files
  per mount (`max_open_files`, default 256).

### Fuzzing

- New targets: `sparse_ops`, `syscall_args`, `hostdir_paths`, `jit_cache`,
  and `risky_image`; `arena_ops` covers `protect_range` and `zero_range`.
  ClusterFuzzLite runs every target nightly.
- Fixed: a corrupt JIT cache file could make the host allocate hundreds of
  gigabytes; `.risky` images are checked against their ELF's segments; `mmap`
  always zeroes and always applies `prot`.

### System calls

- Every handled call has a written contract ([docs/syscalls.md](docs/syscalls.md)),
  compared in CI with a real RV64 Linux kernel booted under QEMU: 110 of 118
  probe cases match and 8 deviations are documented.
- Behavior now matching Linux: descriptors are the lowest free number;
  `getdents64` lists `.` and `..`; `readv` reads (it returned `EAGAIN`) and
  `writev` works on files; reading a directory is `EISDIR` and using a
  descriptor against its access mode `EBADF`; `lseek` to a negative offset,
  `munmap` of length 0, unknown `madvise` advice, unknown clocks, and wrong
  sigset or robust-list sizes are `EINVAL`; `FUTEX_WAKE` returns 0; `mmap`
  ignores unknown `prot` bits and `mprotect` accepts `PROT_SEM`.
- `DescriptorLifecycle` TLA+ behaviors are replayed against the runtime.
- Fixed: file `readv` and `writev` went on to the next buffer after
  transferring only the first 1 MiB of a larger one, so the returned count
  described other bytes than those transferred; they now stop there.
  `getdents64` started over with `.` and `..` when called again after the
  end of a directory; it now returns 0 until the descriptor is rewound.

### Verification

- Kani proves that the reference interpreter matches the Sail RISC-V model
  for 278 instruction forms covering RV64I, M, the AMOs, and the integer C
  instructions. Proofs range over all immediates, register values,
  instruction addresses, and memory contents; `MULH*`, division, and
  remainder are proved for operands bounded to 8-bit and boundary values.
  The specifications are generated from Isla's symbolic traces of the model;
  see
  [tools/sail-equiv/README.md](tools/sail-equiv/README.md) for the scope and
  assumptions. The new `risky-sail-equiv` crate is not published.

### JIT

- Fixed: a runtime could jump into native code compiled for another module.
  `Cpu64::ibc` caches native entry points for indirect jumps, and snapshots,
  `instantiate_from`, `reset`, `instantiate_sparse_from`, and `cpu_mut`
  copied it with the rest of the CPU state. A snapshot restored into a
  runtime of a different module, or of the same program loaded again after
  the original module was dropped, ran the old module's code or jumped into
  freed memory. `run_jit` now clears both caches when it starts
  (`Cpu64::clear_ibc`). The new `CodeLifecycle` TLA+ model finds the
  problem without the fix and checks publication, linking, dispatch, and
  freeing with it.
- The IR path is validated block by block with Z3 (the new, unpublished
  `risky-jit-validate` crate). For every block, the IR after lowering, after
  CSE, and after DCE has the guest block's effect on registers, memory, next
  PC, and memory accesses. On every path, the x86-64 code the IR backend
  emits has the IR block's effect, including the link budget. Blocks come
  from random generation and from every block start in the committed guest
  ELFs. See [tools/jit-validation/README.md](tools/jit-validation/README.md).
- `risky_jit::lower::terminator_spec` is the block-terminator mapping both
  backends use, now shared.

### Breaking API changes

- `risky_core::Instr`: the 36 floating-point variants that round have a new
  `rm` field, and `Instr::rounding_mode` returns it.
- `risky_jit::helpers`: `FOP_RM_SHIFT` and `fop_rm` carry the rounding mode in
  the `op_id` of `jit_fp_step`.
- `SyscallHandler::host_alloc` and `host_free` take the guest memory, and
  `SyscallHandler::at_random` is new.
- `GuestMemory` has four new provided methods: `protect_range`,
  `zero_range`, `perm_generation`, and `is_executable`. `Predecoded` has
  `executable_in`.
- `LoadOptions::at_random` is new, and `LoadError::StackTooSmall` is a new
  variant.

### Fixed

- The on-disk baseline-JIT cache (`ModuleConfig::code_cache_dir`) could run
  code that jumps to unmapped or unrelated addresses. Cached blocks call
  helpers through absolute addresses, which differ between processes under
  address-space layout randomization, but a file written by one process was
  loaded by any other. The cache header now records a fingerprint of
  the helper addresses, `risky_jit::helper_fingerprint`, and a file whose
  fingerprint differs is recompiled. In practice a cache is now reused only
  within the process that wrote it; recording relocations so files can be
  shared again is planned.

## 0.9.1 (2026-11-30)

Packaging release with no changes to the API or behavior.

- Each crate package now includes `LICENSE-MIT` and `LICENSE-APACHE`; the
  0.9.0 packages had no license files.
- The copyright holder is named: Amin Rezaei and the Risky contributors.
- crates.io descriptions, keywords, and categories for every crate.

## 0.9.0 (2026-11-29)

Initial beta release. Includes the RV64 reference and predecoded interpreters, ELF
loading, execution budgets, capability mediation, and optional Linux userspace and
baseline native compilation.
