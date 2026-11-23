# libriscv-cpython

Standalone CPython workload using the libriscv engine.

Build the CPython guest with `bash elfs/cpython/build.sh`. The lab exposes an optional `binary-translation` feature and stays outside the main workspace.

From the repository root:

```sh
cargo check --locked --manifest-path lab/libriscv-cpython/Cargo.toml
```
