<div align="center">

# Risky

**Run untrusted RISC-V programs inside your Rust application, with checked memory, per-path permissions, and hard limits.**

[![crates.io](https://img.shields.io/crates/v/risky-runtime.svg)](https://crates.io/crates/risky-runtime)
[![docs.rs](https://img.shields.io/docsrs/risky-runtime)](https://docs.rs/risky-runtime)
[![CI](https://github.com/AminRezaei0x443/risky/actions/workflows/ci.yml/badge.svg)](https://github.com/AminRezaei0x443/risky/actions/workflows/ci.yml)
[![Assurance](https://github.com/AminRezaei0x443/risky/actions/workflows/assurance.yml/badge.svg)](https://github.com/AminRezaei0x443/risky/actions/workflows/assurance.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

[Quick start](#quick-start) · [Roadmap](#roadmap) · [Security](SECURITY.md) · [Benchmarks](BENCHMARKS.md) · [ISA profile](docs/isa-profile.md) · [Changelog](CHANGELOG.md)

</div>

> [!NOTE]
> Risky 0.10 is beta software, developed by agents with human supervision at each stage. It has not been independently audited. See [what is verified and what is trusted](SECURITY.md).

## Why Risky

- **Sandboxed tools in your process.** Run compiled tools, MCP tools, or Python and JavaScript interpreters as RISC-V guests, with no VM, container, or KVM.
- **Default-deny permissions.** File access is granted per path and per operation, and every permission decision can be recorded.
- **Hard limits.** Bound instructions, system calls, output, and wall time for each run.
- **Fast to start.** A new instance takes about 18 µs, and a copy-on-write clone about 4 µs.
- **Checked against the spec.** Every engine is compared with the official RISC-V tests and the Sail reference model. The reference interpreter is proved to match Sail for the integer instructions, and JIT output is validated block by block with Z3.

## At a glance

| Start, run, and exit a program that prints one line | Wall time | Peak memory |
| --- | ---: | ---: |
| `risky` CLI | **1.5 ms** | **2.4 MiB** |
| Firecracker microVM, boot | 134 ms | 47 MiB |
| Firecracker microVM, from a snapshot | 9.4 ms | 3.0 MiB |

A microVM runs guest code natively behind hardware virtualization; Risky emulates RISC-V inside the host process. Risky starts faster and sees every system call, but its isolation is weaker. Numbers, method, and comparisons with libriscv, ckb-vm, and QEMU are in [BENCHMARKS.md](BENCHMARKS.md).

## Quick start

Add the runtime to a Rust project:

```sh
cargo add risky-runtime --features linux
cargo add risky-syscall
```

or in `Cargo.toml`:

```toml
[dependencies]
risky-runtime = { version = "0.10", features = ["linux"] }
risky-syscall = "0.10"
```

Or run an RV64 Linux binary from the command line:

```sh
cargo install risky-cli --features jit
risky run guest.elf --engine jit
```

The CLI grants broad permissions for trusted local use. Embed the library to run untrusted code with explicit grants.

<details>
<summary><b>Example: a guest that may read one file and write another</b></summary>

The [`file_io`](elfs/guests/file_io.c) guest copies `/data/in.txt` to `/data/out.txt`, then tries to open `/data/../../../etc/passwd`. Each grant names one path and the operations allowed on it. A tracer records every decision.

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

Build the guest with `bash elfs/guests/build.sh`, then run `cargo run -p risky-runtime --features linux --example permissions`:

```text
allow openat
allow openat
deny  openat: out of granted scope: openat path `/data/../../../etc/passwd` needs FileOps { read: true, write: false, stat: false }, outside the granted Cap::File scope
out.txt: "hello from the host\n"
```

Paths are normalized before they are checked, so the escape attempt is checked as `/etc/passwd` and denied. The guest gets `-EPERM`; set `RuntimeConfig::halt_on_cap_deny` to stop the run instead.

</details>

<details>
<summary><b>Python and JavaScript guests</b></summary>

```sh
bash elfs/cpython/build.sh            # CPython 3.12
cargo run --release -p risky-runtime --features linux --example python

bash elfs/runtimes/build-quickjs.sh   # QuickJS-NG
cargo run --release -p risky-runtime --features linux --example javascript
```

Guest builds need RISC-V cross-compilers; see the [Python](examples/python/README.md) and [JavaScript](examples/javascript/README.md) instructions. Add `jit` to the features for native speed on x86-64 and AArch64.

</details>

## How it works

```mermaid
flowchart LR
    elf["Guest ELF<br/>(RV64IMAFDC)"] --> engine["Engine<br/>reference · predecoded · JIT"]
    engine <--> mem["Guest memory<br/>bounds and permission checks"]
    engine -- "system call" --> gate{"Capability<br/>check"}
    gate -- allowed --> host["Linux adapter<br/>and host directories"]
    gate -- denied --> deny["-EPERM, or stop the run"]
    gate -. every decision .-> trail["Tracer and audit log"]
```

The default build includes both interpreters and a deny-all host interface. Optional features add the rest:

| Feature | Adds |
| --- | --- |
| `linux` | Linux process setup, the supported system calls, and host directory mounts |
| `jit` | Baseline native compilation on x86-64 and AArch64 |
| `sparse` | Sparse memory and copy-on-write instances |
| `snapshot` | Snapshots and restore |
| `typed` | Typed calls into guest functions (`declare_calls!`) |
| `audit` | System call records and hash-chained audit logs |
| `image-cache` | Precompiled `.risky` module images |
| `cranelift`, `experimental-async` | Experimental compilation tiers and cooperative execution |

## Roadmap

**Runtime**

- [x] RV64IMAFDC userspace on three engines, with a JIT on x86-64 and AArch64
- [x] Linux system call subset and host directory mounts
- [x] Per-path, per-operation file permissions and execution limits
- [x] Snapshots, copy-on-write instances, and typed guest calls
- [x] Signed tool packages (capsules) and an MCP gateway
- [x] Published on crates.io
- [x] All floating-point rounding modes and exception flags
- [x] Guest memory permissions (`mmap`, `mprotect`, `munmap`) enforced on every engine
- [ ] Self-modifying code on the predecoded and JIT engines (`FENCE.I`)
- [ ] Networking, threads, and child processes behind capabilities
- [ ] Interpreter performance on par with libriscv, and JIT with QEMU

**Agents and tools**

- [x] Record every permission decision a tool triggers
- [ ] Report which permissions a tool requested, received, and used
- [ ] Sandboxed tool execution for reinforcement-learning environments
- [ ] Proofs of tool output with RISC-V zkVMs such as [SP1](https://docs.succinct.xyz/)

**Assurance**

- [x] riscv-tests and riscv-arch-test against the Sail model on every engine
- [x] Fuzzing, Kani and Verus proofs, TLA+ models, and Miri in CI
- [x] Verify the guest memory map against its code with Verus
- [ ] Extend Verus proofs to copy-on-write memory, the decoder, and the interpreter
- [x] Prove the reference interpreter matches Sail, instruction by instruction, for the integer instructions
- [ ] Extend those proofs to F, D, CSRs, and LR/SC
- [x] Contracts for every system call, checked against real Linux
- [x] Validate JIT output against the reference semantics: the IR path and its x86-64 machine code, block by block
- [ ] Extend JIT validation to the AArch64 backend and the direct emitters
- [ ] Independent security audit, then a stable 1.0

Details are in the [assurance roadmap](SECURITY.md#roadmap).

## Why RISC-V

- **Real programs.** Existing toolchains, ELF binaries, and Linux userspace interfaces work, including code that would need porting to target WebAssembly.
- **Verifiable.** A small, open ISA with an official formal model (Sail) to check against.
- **Provable.** zkVMs such as SP1 run RISC-V, a path to proving that a tool produced a given result.

## Documentation

| | |
| --- | --- |
| [SECURITY.md](SECURITY.md) | Trust boundary, what is enforced, known limitations, and verification status |
| [BENCHMARKS.md](BENCHMARKS.md) | Measurements and comparisons with microVMs and other emulators |
| [docs/isa-profile.md](docs/isa-profile.md) | Exactly which parts of RISC-V are implemented |
| [docs/syscalls.md](docs/syscalls.md) | What each system call does for the guest and the host, compared with RV64 Linux |
| [docs.rs/risky-runtime](https://docs.rs/risky-runtime) | API reference |
| [CONTRIBUTING.md](CONTRIBUTING.md) | How to propose and contribute changes |

## Crates

| Crate | Role |
| --- | --- |
| [`risky-runtime`](https://crates.io/crates/risky-runtime) | The embedding API: modules, instances, limits, and permissions |
| [`risky-syscall`](https://crates.io/crates/risky-syscall) | Linux userspace adapter and virtual filesystems |
| [`risky-core`](https://crates.io/crates/risky-core) | CPU state, decoder, and interpreters |
| [`risky-memory`](https://crates.io/crates/risky-memory) | Contiguous and sparse guest memory |
| [`risky-elf`](https://crates.io/crates/risky-elf) | ELF parsing and loading |
| [`risky-jit`](https://crates.io/crates/risky-jit) | Native code generation |
| [`risky-capsule`](https://crates.io/crates/risky-capsule) | Signed tool packages and policy |
| [`risky-gateway`](https://crates.io/crates/risky-gateway) | MCP gateway for capsules |
| [`risky-cli`](https://crates.io/crates/risky-cli) | The `risky` command |

## Contributing

Contributions are welcome. Start with a short design proposal, under 300 lines, in `design/`; see the [contribution guide](CONTRIBUTING.md).

<details>
<summary><b>Development commands</b></summary>

Requires Rust 1.90 or later.

```sh
bash scripts/check-minimal.sh
cargo test -p risky-runtime --no-default-features --features linux
cargo test --workspace --features risky-runtime/linux,risky-runtime/jit,risky-runtime/sparse,risky-runtime/snapshot,risky-runtime/audit,risky-runtime/typed,risky-runtime/image-cache,risky-runtime/experimental-async
cargo doc --workspace --no-deps --open
```

Some guest and conformance tests need external fixtures and skip when they are absent.

</details>

## License

Copyright (c) 2026 Amin Rezaei and the Risky contributors.

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
