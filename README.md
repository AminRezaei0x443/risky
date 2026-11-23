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

## Roadmap

- Run MCP tools and tools authored by agents with explicit host permissions.
- Embed Risky in reinforcement-learning environments that need sandboxed tool execution.
- Record which permissions a tool requested, received, and used, including denials.
- Formally verify the runtime in layers, starting with guest instruction semantics
  and memory confinement. See [security and assurance](SECURITY.md).

## Why RISC-V?

RISC-V lets Risky reuse native toolchains, ELF binaries, and supported Linux
userspace interfaces. This gives us a route to ports that need the native
register and memory model, including existing programs that would otherwise
need work to target WebAssembly.

RISC-V also gives us a path to proving artifact production with zkVMs such as
[SP1](https://docs.succinct.xyz/). A tool built for the zkVM's supported ISA and
host interface could prove that a particular computation produced a committed
artifact digest. That integration is on the roadmap.

Predecoding and native compilation give us room to tune throughput and startup
cost independently. See [benchmarks](BENCHMARKS.md) for measured tradeoffs.

## Library usage

The planned crates.io release uses the following dependencies.

```toml
[dependencies]
risky-runtime = { version = "0.9.0", features = ["linux"] }
risky-syscall = "0.9.0"
```

This example lets a compatible guest read and stat files under `/data/`.
The read-only mount enforces the restriction on writes. Use a host-controlled
`input` directory. Guest standard output is captured, and the run has limits on
instructions, syscalls, output bytes, and wall time.

```rust,no_run
use risky_runtime::{
    Cap, Caps, FileOps, Limits, Module, ModuleConfig, PathPattern, RunOutcome,
    Runtime, RuntimeConfig,
};
use risky_syscall::{LinuxLike, vfs_v2::{HostDirFs, MountTable}};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let module = Module::from_elf(std::fs::read("guest.elf")?, &ModuleConfig::new())?;
    let caps = Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::Prefix("/data/".into())],
        ops: FileOps { read: true, write: false, stat: true },
    });
    let config = RuntimeConfig {
        caps,
        limits: Limits {
            instruction_limit: 10_000_000,
            syscall_limit: 10_000,
            output_byte_limit: 64 * 1024,
            wall_deadline: Some(Duration::from_secs(2)),
            ..Limits::default()
        },
        ..RuntimeConfig::default()
    };
    let mount = HostDirFs::new("input").map_err(std::io::Error::other)?;
    let mut handler = LinuxLike::new().with_vfs(MountTable::new().mount("/data", mount));
    handler.passthrough_io = false;

    let mut runtime = Runtime::instantiate_with(&module, config, handler)?;
    let outcome = runtime.run_engine();
    if !matches!(outcome, RunOutcome::Exited(0)) {
        return Err(format!("guest execution failed: {outcome:?}").into());
    }
    print!("{}", String::from_utf8_lossy(&runtime.syscalls.captured_stdout));
    Ok(())
}
```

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
| `cranelift` | Experimental trace, region, and AOT compilation |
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

External emulator comparisons have a separate
[lab workspace](lab/runtime-comparisons/README.md).

## License

Dual licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT).
