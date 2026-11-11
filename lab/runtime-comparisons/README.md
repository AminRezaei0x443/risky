# Runtime comparisons

This standalone workspace contains the ckb-vm/libriscv comparisons previously
built as risky-runtime development targets. Their native build dependencies are
not needed to embed or test the main runtime.

From the repository root:

```sh
cargo check --locked --manifest-path lab/runtime-comparisons/Cargo.toml --all-targets
cargo bench --manifest-path lab/runtime-comparisons/Cargo.toml --bench compare
cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example runtime_showdown -- <engine> <elf> <mem-bytes> <guest-args...>
cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example cpython_libriscv -- 'print(6*7)'
```

Enable `--features cranelift` for experimental comparisons. Outputs go to this
workspace's `target/` directory. The guest fixtures and cross-toolchain are still
required; see `elfs/` and the historical `docs/bench/` reports. Compilation alone
does not reproduce historical benchmark results.
