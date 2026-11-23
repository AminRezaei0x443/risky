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
Some external fixture tests skip when their guest binaries are unavailable.

Kani harnesses cover three capability primitives and three experimental signal-set
properties. Finite TLA+ models cover experimental futex/scheduler behavior. These
artifacts are not proofs of guest memory confinement, native-code correctness, or
the complete runtime. Ordinary CI does not execute Kani or TLC.

Run the relevant proof harnesses separately with a compatible Kani toolchain:

```sh
cargo kani -p risky-runtime
cargo kani -p risky-experiments
```

Each proof claim must identify its source revision, harness, assumptions, model
bounds, toolchain, and successful result. A passing test or absence of fuzz findings
does not establish that vulnerabilities are impossible.

## Reporting vulnerabilities

Report sandbox escapes, host memory corruption, or guest-triggered host failures
through the repository's private security advisory channel. Include the revision,
features, host architecture, configuration, and a minimal reproducer. Report
non-sensitive correctness issues through the issue tracker.
