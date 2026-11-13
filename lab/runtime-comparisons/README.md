# Runtime comparisons

This standalone workspace compares Risky with ckb-vm and libriscv. Its native
build dependencies are separate from the main runtime.

From the repository root:

```sh
cargo check --locked --manifest-path lab/runtime-comparisons/Cargo.toml --all-targets
cargo bench --manifest-path lab/runtime-comparisons/Cargo.toml --bench compare
cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example runtime_showdown -- <engine> <elf> <mem-bytes> <guest-args...>
cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example cpython_libriscv -- 'print(6*7)'
```

Enable `--features cranelift` for experimental comparisons. Outputs go to this
workspace's `target/` directory. The guest fixtures and cross-toolchain are still
required; see [guest fixtures](../../elfs/README.md). Current runtime measurements
and reproduction commands are recorded in [BENCHMARKS.md](../../BENCHMARKS.md).
