# Risky

Risky is an embeddable RISC-V userspace runtime for Rust. It executes guest ELF
binaries with checked memory, configurable execution budgets, and explicit host
operations. Use it to embed compiled tools or compatible Python and JavaScript
interpreters in a Rust application.

The default build provides reference and predecoded interpreters. Linux userspace
compatibility and native compilation are optional. Risky runs compatible RISC-V
programs; it does not provide a complete Linux operating system.

## Library usage

In a workspace checkout:

```toml
[dependencies]
risky-runtime = { path = "crates/risky-runtime", features = ["linux"] }
```

```rust,no_run
use risky_runtime::{Engine, Limits, Module, ModuleConfig, Runtime};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let module = Module::from_elf(std::fs::read("guest.elf")?, &ModuleConfig::new())?;
    let mut runtime = Runtime::builder()
        .engine(Engine::best())
        .limits(Limits {
            instruction_limit: 10_000_000,
            ..Limits::default()
        })
        .build(&module)?;
    println!("{:?}", runtime.run_engine());
    Ok(())
}
```

This configuration starts the Linux userspace adapter without granting file,
network, or process capabilities. Grant only the capabilities your guest needs
and configure the corresponding host adapter. The Linux adapter supports captured
or passthrough standard output; host filesystem access requires an explicit VFS.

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
