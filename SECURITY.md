# Security and assurance

Risky executes an untrusted RISC-V guest inside a trusted host process. The host
application, configured adapters, native-code artifacts, compiler, and operating
system are part of the trust boundary. Risky is not an independently audited or
end-to-end formally verified sandbox.

## Configuration

The minimal runtime uses contiguous guest memory and a deny-all host-call handler.
Enabling `linux` provides supported userspace syscalls and an empty filesystem by
default. Capabilities start empty. The CLI deliberately uses permissive grants for
trusted local execution; it is not an example of restrictive host policy.

Configure instruction, syscall, output, and wall-clock limits for untrusted
workloads. Checks occur at engine checkpoints. Native block chains can exceed an
instruction threshold before returning to the dispatcher. Wall deadlines and
cancellation cannot interrupt a blocking host callback. Guest memory capacity does
not bound every host allocation, including parsing metadata, code caches, and logs.

## Permission enforcement

The runtime mediates host allocations and guest syscalls. The default mediator
checks recognized operations by capability kind, and the runtime adds path checks
for `openat`. Declared scopes also participate in manifest admission checks.

These mechanisms do not enforce every field of every capability on every operation.
For example, `Cap::Mem` ranges are not checked on each guest memory access, and a
file capability's operation flags do not replace a read-only filesystem backend.
Memory backends enforce their own mapped bounds and permissions. Custom syscall
handlers and filesystem/network adapters must enforce their resource contracts.

`HostDirFs` mounts are read-only unless explicitly made writable. Path resolution
uses canonicalization followed by access, rather than an atomic operating-system
confinement primitive. Mount only host-controlled trees that untrusted actors
cannot concurrently replace. A custom adapter can introduce additional host I/O,
blocking behavior, or ambient authority.

## Native execution and artifacts

Only trusted code should write native JIT caches or AOT images. Hashes and ABI
checks detect corruption or mismatches; they do not authenticate an attacker who
can replace both native code and its metadata.

Capsule signatures establish integrity relative to trusted signing keys. They do
not establish benign tool behavior. Audit hash chains require a separately trusted
head commitment to detect a complete rewrite or truncation; recording a run does
not prove that all possible behaviors have been explored.

Cranelift compilation remains experimental. Its background-region exact-fuel test
has a known overshoot failure. Native floating-point paths also have limitations
around rounding modes and malformed NaN-boxed operands. Do not infer universal
ISA equivalence from workload or differential tests.

## Isolation limits

In-process execution does not provide resistance to timing, cache, or speculative
execution side channels. Use operating-system isolation and resource limits when
the threat model requires stronger separation. A separate process alone is not a
proof of side-channel resistance.

## Verification evidence

The source includes unit, property, differential, and external conformance tests.
The differential runner compares outcomes and selected CPU state; it is not an
exhaustive equivalence proof and does not compare every guest memory byte.

CI builds riscv-tests at a pinned revision and runs the physical-mode `rv64ui`,
`rv64um`, `rv64ua`, `rv64uc`, `rv64uf`, and `rv64ud` tests on the reference,
predecoded, and JIT engines. `rv64ui-p-ma_data` is skipped because the contiguous
arena traps misaligned data accesses by design. On Ubuntu x86-64, CI also runs a
generated integer program on the Sail RISC-V model and requires every engine to
produce the same signature. That program covers 20 RV64IM register-register
operations over three boundary and five seeded random operand pairs. Both checks
cover only the instructions they execute.

Kani harnesses cover the contiguous arena's access check for a single mapping
in a 16-byte arena at a symbolic base, the ELF loader's overflow-checked
segment-end rounding, three capability-coverage primitives, and three
experimental signal-set properties. Finite TLA+ models cover the experimental
futex mutex, an abstract permission admission, decision, and effect trail, and
budgeted execution checkpoints with cancellation. The plain futex model is
expected to report a starvation counterexample under arbitrary interleaving;
the round-robin model checks that the scheduler removes it. The TLA+ models
describe intended protocols and are not mechanically linked to the Rust code.

Three `cargo-fuzz` targets exercise the instruction decoder, ELF header and table
parsing, and module construction. Fuzzing during the 0.9.0 cycle found two
guest-triggered panics in ELF handling. Both are fixed and covered by regression
tests. See [`fuzz/README.md`](fuzz/README.md) for targets and seeding.

These artifacts are not proofs of guest memory confinement in general, of
native-code correctness, or of the complete runtime. Ordinary CI does not execute
Kani, TLC, or the fuzz targets. Run them separately:

```sh
cargo kani -p risky-memory
cargo kani -p risky-elf
cargo kani -p risky-runtime
cargo kani -p risky-experiments
# Download tla2tools.jar from the TLA+ releases to tools/ (it is not tracked).
(cd tools/tla && java -cp ../tla2tools.jar tlc2.TLC -config PermissionTrail.cfg PermissionTrail.tla)
SAIL_RISCV=/path/to/sail_riscv_sim bash scripts/check-sail-integer.sh
```

Each proof claim must identify its source revision, harness, assumptions, model
bounds, toolchain, and successful result. A passing test or absence of fuzz findings
does not establish that vulnerabilities are impossible.

### Recorded results

Recorded on 2026-11-23 at revision `a03c874` on x86-64 Linux (AMD Ryzen 5 3600)
with rustc 1.98.1. These results describe that revision and host only.

| Check | Scope and bounds | Toolchain | Result |
| --- | --- | --- | --- |
| Kani, `risky-memory` | Arena access check: one mapping, 16-byte arena, unwind 3 | Kani 0.68.0, CBMC 6.11.0 | 1/1 harness verified |
| Kani, `risky-elf` | Segment-end rounding for all `u64` inputs and power-of-two alignments | Kani 0.68.0, CBMC 6.11.0 | 1/1 harness verified |
| Kani, `risky-runtime` | Range and file-operation coverage, unlimited-cycles convention | Kani 0.68.0, CBMC 6.11.0 | 3/3 harnesses verified |
| Kani, `risky-experiments` | Signal-set insertion and removal | Kani 0.68.0, CBMC 6.11.0 | 3/3 harnesses verified |
| TLC, `PermissionTrail` | 3 operations, at most 3 calls | TLC 2026.07.18, OpenJDK 21 | No error; 6,356 distinct states |
| TLC, `ExecutionBudget` | Limit 5, slices of at most 2 | TLC 2026.07.18, OpenJDK 21 | No error; 37 distinct states |
| TLC, `FutexMutex` | 3 threads, safety invariants | TLC 2026.07.18, OpenJDK 21 | No error; 77 distinct states |
| TLC, `FutexMutex_live` | 2 threads, `NoStarvation` under weak and strong fairness | TLC 2026.07.18, OpenJDK 21 | Expected counterexample |
| TLC, `FutexMutexRR` | 2 threads, round-robin turn, `NoStarvation` | TLC 2026.07.18, OpenJDK 21 | No error; 16 distinct states |
| Sail signature | 160 RV64IM results; reference, predecoded, and JIT engines | Sail RISC-V 0.16 | All engines match |
| riscv-tests | `3df703c` physical-mode RV64 tests; three engines | `riscv64-linux-gnu-gcc` | 109/109 per engine, `ma_data` skipped |
| Fuzz, `decode` | 90 s, inputs of at most 4 bytes | cargo-fuzz, nightly-2026-08-21 | 50.2M runs, no findings |
| Fuzz, `elf_parse` | 180 s from fixture seeds | cargo-fuzz, nightly-2026-08-21 | 8.9M runs, 387 edges, no findings |
| Fuzz, `module_from_elf` | 180 s from the accumulated corpus | cargo-fuzz, nightly-2026-08-21 | 5.4M runs, 854 edges, no findings |

## Reporting vulnerabilities

Report sandbox escapes, host memory corruption, or guest-triggered host failures
through the repository's private security advisory channel. Include the revision,
features, host architecture, configuration, and a minimal reproducer. Report
non-sensitive correctness issues through the issue tracker.
