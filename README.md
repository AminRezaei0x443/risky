# risky

An embeddable RISC-V userspace runtime for running guest code behind checked
memory, resource limits, and explicit host operations.

The `rc-0.8-rehaul` line starts with a small interpreter build. Linux compatibility,
native JIT compilation, snapshots, audit recording, and typed calls are optional.
The longer-term product is a trustworthy execution layer for reusable agent tools;
this branch establishes its runtime foundation.

## Start small

```toml
[dependencies]
risky-runtime = { path = "crates/risky-runtime", default-features = false }
```

```rust,no_run
use risky_runtime::{Engine, Limits, Module, ModuleConfig, Runtime};

let module = Module::from_elf(std::fs::read("plugin.elf")?, &ModuleConfig::new())?;
let mut rt = Runtime::builder()
    .engine(Engine::best())
    .limits(Limits { instruction_limit: 10_000_000, ..Limits::default() })
    .build(&module)?;
println!("{:?}", rt.run());
# Ok::<(), Box<dyn std::error::Error>>(())
```

With no features, `Engine::best()` selects the predecoded interpreter. The default
host handler denies calls, including exit; supply a `SyscallHandler` through
`Runtime::instantiate_with` or the builder's `build_with` to provide operations.
The self-contained [minimal tests](crates/risky-runtime/tests/minimal.rs) demonstrate
custom calls, limits, cancellation, and memory faults.

For static RV64 Linux guests, enable `linux`. Add `jit` for native acceleration
on x86_64 or AArch64:

```toml
risky-runtime = { path = "crates/risky-runtime", features = ["linux", "jit"] }
```

The Linux adapter supplies the initial process stack and supported syscalls.
Capability grants and a VFS determine access. Risky runs compatible RISC-V guest
binaries; it does not run arbitrary host binaries or supply a complete Linux OS.

## Build profiles

| Feature | Adds |
| --- | --- |
| none | RV64GC reference + predecoded interpreters, contiguous memory, ELF loading, host-call ABI, limits, capability gates, tracer hooks |
| `linux` | Linux userspace stack, auxv, syscall handler and VFS |
| `jit` | Baseline native JIT and code caches |
| `sparse` | Sparse memory runtime constructors and copy-on-write pages |
| `snapshot` | Linux runtime snapshots and restore; implies `linux` |
| `typed` | Typed guest calls, buffer marshalling, `declare_calls!` |
| `audit` | Syscall audit and hash-chain records; replay also requires `linux` |
| `image-cache` | Serialized `.risky` module images |
| `cranelift` | Experimental trace/region/AOT compilation; implies `jit` and `image-cache` |
| `experimental-async` | Experimental cooperative execution API |

Capabilities are enforced for recognized operations. A custom host handler must
validate its own custom operations and arguments. Budget checks occur at engine
checkpoints; this branch does not promise instruction-exact JIT fuel or preemption
of a blocking host call. See [security notes](docs/SECURITY.md).

## Validate

```sh
bash scripts/check-minimal.sh
cargo test -p risky-runtime --no-default-features --features linux
cargo test --workspace --features risky-runtime/linux,risky-runtime/jit,risky-runtime/sparse,risky-runtime/snapshot,risky-runtime/audit,risky-runtime/typed,risky-runtime/image-cache,risky-runtime/experimental-async
```

A plain `cargo build` or `cargo test` selects only `risky-runtime`; `--workspace`
explicitly selects all members. Cargo unifies features in workspace builds, so
minimal qualification is a separate command. Real guest fixtures need explicit
builds; CI builds and requires CPython for both interpreter and JIT profiles.

For the CLI, explicitly select its package and JIT feature:

```sh
cargo run -p risky-cli --features jit -- run hello.elf --engine jit
```

## Layout and migration

The execution path is `risky-core` → `risky-memory` / `risky-elf` → `risky-runtime`.
`risky-syscall` and `risky-jit` are optional adapters. Capsules, the gateway, and the
CLI remain separate product crates. Scheduler, signals, netpoll, and consensus gas
experiments live in `risky-experiments`. External runtime comparisons live in the
standalone [comparison workspace](lab/runtime-comparisons/README.md).

Read [the rehaul and release plan](docs/REHAUL.md) for API migration, validation,
known limitations, and the path toward permissions, evidence, and shareable tools.
Earlier design notes and benchmark reports in `docs/` describe the historical
stack; their performance results have not been remeasured for this branch.

## License

Dual licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT).
