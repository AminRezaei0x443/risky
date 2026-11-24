# Risky

Risky is an embeddable RISC-V userspace runtime for Rust. It executes guest ELF
binaries with checked memory, configurable execution budgets, and explicit host
operations. Use it to embed compiled tools or compatible Python and JavaScript
interpreters in a Rust application.

The default build provides reference and predecoded interpreters. Linux userspace
compatibility and native compilation are optional. Risky runs compatible RISC-V
programs; it does not provide a complete Linux operating system.

Risky 0.9.0 is experimental beta software. Agents develop the project with
human supervision at each stage. Before 1.0.0, we plan broader testing under
real workloads and stronger, reproducible verification of the runtime.

## Status

What works today:

- RV64IMAFDC userspace programs on three engines: a reference interpreter, a
  predecoded interpreter, and a baseline JIT on x86-64 and AArch64. The
  [ISA profile](docs/isa-profile.md) states exactly what is implemented.
- A subset of Linux system calls, file access through mounted host directories
  checked against per-path capabilities, and limits on instructions, system
  calls, output, and wall time.
- Snapshots, copy-on-write instances, typed calls into guest functions, audit
  logs, signed tool packages, and an MCP gateway.
- Conformance with the pinned riscv-tests on every engine, and with
  riscv-arch-test against the Sail reference model apart from a tracked list
  of deviations.

Not supported yet:

- Floating-point rounding modes other than round-to-nearest-even, some
  floating-point exception flags, and code modified at run time on the
  predecoded and JIT engines. See the [known limitations](SECURITY.md#known-limitations).
- Networking, threads, and child processes: the Linux adapter implements no
  socket, `clone`, or `execve` calls.
- Independent security audit and end-to-end proofs. See
  [security and assurance](SECURITY.md) for what is verified.

## How Risky compares

Measured on one host; see [benchmarks](BENCHMARKS.md) for method and data.

- **MicroVMs.** Starting a program that prints one line and exits takes 1.5 ms
  and 2.4 MiB with the `risky` CLI, and 134 ms and 47 MiB as a Firecracker
  microVM boot (9.4 ms from a snapshot). Inside an application, a new Risky
  instance takes 18 µs and a copy-on-write clone 4 µs. A microVM runs guest
  code natively and isolates it with hardware virtualization; Risky emulates
  RISC-V inside the host process, so it starts faster and lets the host see
  every system call, but its isolation is weaker.
- **RISC-V emulators.** Risky's predecoded interpreter is 4 to 6 times slower
  than libriscv's interpreter and faster than ckb-vm's. Risky's JIT is faster
  than libriscv's interpreter and ckb-vm, and slower than QEMU's JIT on longer
  programs.

## Roadmap

Product:

- Run MCP tools and tools authored by agents with explicit host permissions.
- Embed Risky in reinforcement-learning environments that need sandboxed tool
  execution.
- Record which permissions a tool requested, received, and used, including
  denials.
- Prove artifact production with zkVMs such as SP1.

Engine:

- Implement floating-point rounding modes and the remaining exception flags.
- Invalidate predecoded and compiled code on `FENCE.I`.
- Close the interpreter performance gap with libriscv, and the JIT gap with
  QEMU on compute-heavy code.
- Add networking and process creation behind capabilities.

Assurance:

- Verify the runtime in layers, starting with instruction semantics against
  Sail and guest memory confinement, then system calls, then the JIT. See the
  [assurance roadmap](SECURITY.md#roadmap).

## Why RISC-V?

RISC-V lets Risky reuse native toolchains, ELF binaries, and supported Linux
userspace interfaces. This gives us a route to ports that need the native
register and memory model, including existing programs that would otherwise
need work to target WebAssembly.

RISC-V also gives us a path to proving artifact production with zkVMs such as
[SP1](https://docs.succinct.xyz/). A tool built for the zkVM's supported ISA and
host interface could prove that a particular computation produced a committed
artifact digest.

Predecoding and native compilation give us room to tune throughput and startup
cost independently. See [benchmarks](BENCHMARKS.md) for measured tradeoffs.

## Library usage

The planned crates.io release uses the following dependencies.

```toml
[dependencies]
risky-runtime = { version = "0.9.0", features = ["linux"] }
risky-syscall = "0.9.0"
```

The following program runs the [`file_io`](elfs/guests/file_io.c) guest, which
copies `/data/in.txt` to `/data/out.txt` and then tries to open
`/data/../../../etc/passwd`. Each grant names one path and the operations
allowed on it: read and stat for the input, write for the output. The mount is
writable, but the capabilities decide which paths the guest may open, write, or
delete. A tracer records each permission decision, and the run has limits on
instructions, syscalls, standard output and error bytes, and wall time.

```rust,no_run
//! Run a guest with file access scoped to two paths, then print the
//! permission trail. Build the guest with `bash elfs/guests/build.sh`, then
//! run `cargo run -p risky-runtime --features linux --example permissions`
//! from the repository root.
use risky_runtime::{
    Cap, CapCheck, CapDecision, Caps, FileOps, Limits, Module, ModuleConfig, PathPattern,
    RunOutcome, Runtime, RuntimeConfig, Tracer, syscall_required_cap,
};
use risky_syscall::{
    LinuxLike,
    vfs_v2::{HostDirFs, MountTable},
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Records every capability decision for file, network, clock, randomness,
/// and process syscalls, and every denial.
#[derive(Default)]
struct PermissionTrail(Mutex<Vec<String>>);

impl Tracer for PermissionTrail {
    fn on_cap_check(&self, check: &CapCheck, decision: &CapDecision) {
        let CapCheck::Syscall { nr, .. } = check else {
            return;
        };
        let name = match nr {
            35 => "unlinkat".to_string(),
            56 => "openat".to_string(),
            79 => "newfstatat".to_string(),
            _ => format!("syscall {nr}"),
        };
        let entry = match decision {
            CapDecision::Allow if syscall_required_cap(*nr).is_some() => format!("allow {name}"),
            CapDecision::Allow => return,
            CapDecision::Deny(reason) => format!("deny  {name}: {reason}"),
            CapDecision::Halt(reason) => format!("halt  {name}: {reason}"),
        };
        self.0.lock().unwrap().push(entry);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let guest = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "elfs/guests/file_io".into());
    let module = Module::from_elf(std::fs::read(&guest)?, &ModuleConfig::new())?;

    // A host directory that the guest sees as /data.
    let dir = std::env::temp_dir().join(format!("risky-permissions-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("in.txt"), "hello from the host\n")?;

    // The guest may read /data/in.txt and create or write /data/out.txt.
    // Every other path is denied, even though the mount is writable.
    let caps = Caps::empty()
        .grant(Cap::File {
            paths: vec![PathPattern::Exact("/data/in.txt".into())],
            ops: FileOps::READ,
        })
        .grant(Cap::File {
            paths: vec![PathPattern::Exact("/data/out.txt".into())],
            ops: FileOps {
                read: false,
                write: true,
                stat: false,
            },
        });
    let trail = Arc::new(PermissionTrail::default());
    let config = RuntimeConfig {
        caps,
        tracer: Some(trail.clone()),
        limits: Limits {
            instruction_limit: 10_000_000,
            syscall_limit: 1_000,
            output_byte_limit: 64 * 1024,
            wall_deadline: Some(Duration::from_secs(2)),
            ..Limits::default()
        },
        ..RuntimeConfig::default()
    };
    let mount = HostDirFs::new(&dir)?.writable(true);
    let mut handler = LinuxLike::new().with_vfs(MountTable::new().mount("/data", mount));
    handler.passthrough_io = false;

    let mut runtime = Runtime::instantiate_with(&module, config, handler)?;
    let outcome = runtime.run_engine();

    for entry in trail.0.lock().unwrap().iter() {
        println!("{entry}");
    }
    println!(
        "out.txt: {:?}",
        std::fs::read_to_string(dir.join("out.txt"))?
    );
    std::fs::remove_dir_all(&dir)?;
    match outcome {
        RunOutcome::Exited(0) => Ok(()),
        other => Err(format!("guest did not exit cleanly: {other:?}").into()),
    }
}
```

It is the [`permissions`](crates/risky-runtime/examples/permissions.rs) example.
Build the guest with `bash elfs/guests/build.sh`, then run
`cargo run -p risky-runtime --features linux --example permissions`:

```text
allow openat
allow openat
deny  openat: out of granted scope: openat path `/data/../../../etc/passwd` needs FileOps { read: true, write: false, stat: false }, outside the granted Cap::File scope
out.txt: "hello from the host\n"
```

The runtime normalizes `.` and `..` before comparing a path with the grants, so
the escape attempt is checked as `/etc/passwd` and denied. The guest receives
`-EPERM` and continues. Set `RuntimeConfig::halt_on_cap_deny` to end the run at
the first denial instead. Reads and writes on an open descriptor are checked
once, when the descriptor is opened. See
[permissions](SECURITY.md#permissions) for what each
capability enforces.

For a custom guest ABI, omit `linux` and provide a `SyscallHandler` through
`Runtime::instantiate_with` or `RuntimeBuilder::build_with`. With no features, the
default handler denies all host calls, including exit. The
[minimal integration tests](crates/risky-runtime/tests/minimal.rs) demonstrate a
custom host-call implementation.

## Python and JavaScript

The examples run actual RISC-V language interpreters and print a JSON report.
They configure finite instruction, syscall, output, and wall-clock limits.

```sh
# Build CPython, then run the Python example.
bash elfs/cpython/build.sh
cargo run --release -p risky-runtime --features linux --example python

# Build QuickJS-NG, then run the JavaScript example.
bash elfs/runtimes/build-quickjs.sh
cargo run --release -p risky-runtime --features linux --example javascript
```

Guest builds require cross-compilers; see the [Python instructions](examples/python/README.md)
and [JavaScript instructions](examples/javascript/README.md). Add `jit` to the
feature list for native acceleration on x86_64 or AArch64. Python mounts its
standard library read-only. The JavaScript example exposes no host files.

## Features

| Feature | API and behavior |
| --- | --- |
| Default | Reference and predecoded interpreters, contiguous memory, ELF loading, host-call interface, limits, capability mediation, tracing |
| `linux` | Linux initial stack, supported syscalls, and virtual filesystem adapter |
| `jit` | Baseline native compilation and code caches on x86_64/AArch64 |
| `sparse` | Sparse memory runtime constructors and copy-on-write pages |
| `snapshot` | Linux runtime snapshots and restore; enables `linux` |
| `typed` | Typed guest calls, buffer marshalling, and `declare_calls!` |
| `audit` | Syscall records and hash-chained logs; replay also requires `linux` |
| `image-cache` | Serialized `.risky` module images |
| `cranelift` | Experimental trace, region, and AOT compilation on x86_64 |
| `experimental-async` | Experimental cooperative execution APIs |

`Engine::best()` selects the baseline JIT when available, otherwise the fast
interpreter. `run_engine()` honors this choice; `run()` executes the reference
interpreter directly. Execution limits are checked at engine checkpoints and
cannot preempt a blocking host callback. See [security and assurance](SECURITY.md)
for the trust boundary, enforcement limitations, and verification scope.

## CLI

```sh
cargo run -p risky-cli --features jit -- run guest.elf --engine jit
```

The CLI grants permissive capabilities for trusted local workloads. Applications
running untrusted guests should use the library and configure explicit grants.

## Development

Contributions are welcome. Start with a design proposal as described in the
[contribution guide](CONTRIBUTING.md).

Requires Rust 1.90 or later. A plain `cargo build` or `cargo test` selects
`risky-runtime`; use `--workspace` to include every member.

```sh
bash scripts/check-minimal.sh
cargo test -p risky-runtime --no-default-features --features linux
cargo test --workspace --features risky-runtime/linux,risky-runtime/jit,risky-runtime/sparse,risky-runtime/snapshot,risky-runtime/audit,risky-runtime/typed,risky-runtime/image-cache,risky-runtime/experimental-async
cargo doc --workspace --no-deps --open
```

Cargo unifies features across a workspace build, so the minimal dependency check
runs separately. Some guest and conformance tests need external fixtures and skip
when they are absent. Dedicated CI jobs require their language fixtures.

Rust API documentation lives alongside the implementation. Current measurements,
workload definitions, and reproduction commands are in [BENCHMARKS.md](BENCHMARKS.md).

## Workspace

| Crate | Responsibility |
| --- | --- |
| `risky-core` | CPU state, decoding, interpreters, and memory/host contracts |
| `risky-memory` | Contiguous and optional sparse guest memory |
| `risky-elf` | ELF parsing, loading, and optional Linux process setup |
| `risky-runtime` | Modules, instances, limits, mediation, and optional embedding APIs |
| `risky-syscall` | Linux userspace adapter and virtual filesystems |
| `risky-jit` | Native compilation and executable memory |
| `risky-capsule` | Signed tool packages, manifests, policy, and registry support |
| `risky-gateway` | MCP gateway for capsule execution |
| `risky-cli` | Command-line ELF runner |
| `risky-experiments` | Standalone scheduler, signal, networking, and gas models |

Comparisons with other runtimes live in separate lab workspaces:
[RISC-V emulators](lab/runtime-comparisons/README.md) and
[microVMs](lab/microvm-comparison/README.md).

## License

Dual licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT).
