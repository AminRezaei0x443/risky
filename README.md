# risky

A fast, embeddable **RISC-V userspace sandbox** for Rust. risky runs
untrusted RV64GC Linux binaries in-process — interpreted or JIT-compiled —
behind resource limits and a default-deny, capability-based syscall
sandbox.

It is built to host plugins: load an ELF once as a `Module`, spawn cheap
`Runtime` instances (copy-on-write memory, shared JIT cache), call guest
functions with typed signatures, and audit every capability the guest
touches. Real language runtimes run on it today: **MicroPython** and
**QuickJS**, cross-compiled to RV64, execute correctly under all three
engines — the JIT carries QuickJS at ~640 emulated MIPS on one x86_64
core.

## Highlights

- **Full RV64GC userspace emulation** — I/M/A/F/D/C + Zicsr, validated
  against the upstream `riscv-tests` conformance suite (18/18 groups ×
  3 engines) and a cross-engine differential runner.
- **Three execution tiers**, selectable per-runtime: a reference
  interpreter (the conformance oracle), a predecoded fast interpreter,
  and a native baseline JIT for **x86_64 and AArch64** with an IR
  pipeline (CSE / DCE / load-forwarding) and W^X code pages.
- **Capability sandbox, default-deny** — `Caps`/`Cap` grants for file
  (path-scoped), net, time, rng, spawn, memory, and cycles; syscall
  gating with `-EPERM` soft-deny or hard `RunOutcome::Halted` aborts;
  plugin `Manifest` validation (kind + scope) at instantiate; a full
  audit trail through the `Tracer` hooks.
- **Resource limits** — instruction count, syscall count, output bytes,
  wall deadline, cancellation tokens; cumulative across calls.
- **Embedding-first API** — `Runtime::builder()`, typed guest calls via
  `declare_calls!`, host-driven buffer marshalling, snapshots,
  observability hooks, and an experimental async (cooperative-slicing)
  run loop.
- **Cheap multi-instance** — `Module` shares predecoded code and the
  JIT block cache across threads; SparsePages runtimes spawn
  copy-on-write (`instantiate_sparse_from`): ~5 µs to spawn a 1 MiB
  image, ~1.5 µs per first-write page fault.
- **OnDisk code cache** — compiled blocks persist keyed by module hash
  + JIT version + arch/OS/ABI; warm cold-starts skip recompilation.

## Quick start (library)

```rust
use risky_runtime::{Engine, Limits, Module, ModuleConfig, Runtime};

let bytes = std::fs::read("plugin.elf")?;
let module = Module::from_elf(bytes, &ModuleConfig::new())?;
let mut rt = Runtime::builder()
    .engine(Engine::best())
    .limits(Limits { instruction_limit: 10_000_000, ..Limits::default() })
    .build(&module)?;
println!("{:?}", rt.run());
```

Typed calls into guest functions:

```rust,ignore
use risky_runtime::declare_calls;

declare_calls! {
    fn add_one(x: u64) -> u64;
    fn sum_bytes(input: &[u8]) -> u64;
}
let v = add_one(&mut rt, &module, 41)?; // TypedCallResult::Returned(42)
```

Capability sandboxing:

```rust,ignore
use risky_runtime::{Cap, Caps, FileOps, PathPattern};

let mut rt = Runtime::builder()
    .caps(Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
        ops: FileOps::READ,
    }))
    .halt_on_cap_deny(true) // abort the run on any violation
    .build(&module)?;
```

The default is `Caps::empty()` — **deny everything** not explicitly
granted. See `examples/mcp-plugin/` for the full embedding flow
(manifest validation, metering tracer, buffer ABI).

## Quick start (CLI)

```console
$ risky run hello.elf --engine jit -- arg1 arg2
$ risky run qjs --engine jit --mem 805306368 -- -e "console.log(40+2)"
42
$ risky run micropython --engine jit -- -c "print(6*7)"
42
$ risky run plugin.elf --audit          # print syscall surface + denials
```

`elfs/runtimes/build-runtimes.sh` reproduces the MicroPython and QuickJS
RV64 builds.

## Workspace layout

| Crate | What it is |
| --- | --- |
| `risky-core` | CPU state, decoder (incl. RVC), reference + fast interpreters, traps |
| `risky-memory` | Guest memory backends: `ContigArena`, `SparsePages` (CoW) |
| `risky-elf` | ELF64 parsing and loading, Linux initial stack / auxv |
| `risky-syscall` | `LinuxLike` syscall handler, VFS, syscall tables |
| `risky-jit` | Native baseline JIT: x86_64 + AArch64 backends, IR pipeline, W^X |
| `risky-runtime` | The embedding surface: `Module`, `Runtime`, caps, limits, tracing |
| `risky-cli` | `risky` binary: run / test / audit ELFs from the shell |

## Documentation

- `docs/DESIGN.md` — architecture and design decisions
- `docs/SECURITY.md` — threat model and sandbox guarantees
- `docs/RELEASE-v0.1.md` — feature inventory, benchmarks (incl. vs
  ckb-vm and libriscv), and integration status
- `docs/roadmap-m11-plus.md` — milestone history and roadmap
- `docs/bench/` — per-milestone benchmark reports

## Status

v0.1.0 release candidate. The embedding API surface is documented and
committed (see the `risky-runtime` crate docs); the `experimental-async`
feature is explicitly unstable. Verified locally on Linux x86_64
(242 tests in debug and release, conformance + differential +
real-runtime suites, clippy-clean); the Linux/macOS AArch64 CI legs run
in GitHub Actions.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE)
or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
