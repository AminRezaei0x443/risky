# Python guest

Run [report.py](../../crates/risky-runtime/examples/guests/report.py) using a static RISC-V CPython interpreter embedded in
Rust. The [launcher](../../crates/risky-runtime/examples/python.rs) supplies the
script through `-c`, mounts CPython's standard library read-only, captures stdout
and stderr, and checks for a successful guest exit.

From the repository root on Linux x86_64, install host Python 3.12, a RISC-V GNU
cross-compiler with static libc, make, curl, xz, and file. On Ubuntu 24.04:

```sh
sudo apt-get install gcc-riscv64-linux-gnu python3.12 make curl xz-utils file
bash elfs/cpython/build.sh
cargo run --release -p risky-runtime --features linux --example python
```

Expected output:

```json
{"requests": 3, "slowest_route": "/api/search", "total_ms": 84}
```

Add `jit` to the feature list to use native compilation:

```sh
cargo run --release -p risky-runtime --features linux,jit --example python
```

An existing compatible guest and standard library can be supplied explicitly:

```sh
cargo run --release -p risky-runtime --features linux --example python -- /path/to/python-rv64 /path/to/Python-3.12.3/Lib
```

The launcher reserves a 512 MiB guest arena, limits execution to two billion guest
instructions and 100,000 syscalls, captures up to the configured 64 KiB output
threshold, and sets a 30-second cooperative deadline. Limit checks happen at engine
checkpoints. Python's hash seed is fixed for this example. The host directory
containing the standard library must remain trusted and unchanged during a run.
The source is embedded with `include_str!`; editing it rebuilds the launcher.
