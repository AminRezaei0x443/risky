# Runtime comparisons

This standalone workspace compares Risky with ckb-vm, libriscv, and QEMU user
mode on the same RV64 ELF fixtures. Its native build dependencies are separate
from the main runtime.

- `benches/compare.rs` runs every in-process engine on fresh machines with
  Criterion. It first checks that each engine's exit code matches Risky's
  reference interpreter and skips any engine that disagrees.
- `compare-processes.py` runs each fixture as fresh processes under the
  `risky` CLI, QEMU user mode, libriscv, and ckb-vm, checks exit codes, and
  prints JSON with raw samples and versions. Pass a `qemu-riscv64` binary with
  `--qemu` or `QEMU_RISCV64`.

libriscv is built with its threaded interpreter by default, to compare
interpreters with interpreters. Enable `--features libriscv-binary-translation`
for the bench, or pass `--libriscv-binary-translation` to the script, to use its
binary translator instead. Translation compiles guest code with the host C
compiler and caches it in `/tmp/rvbintr-*`; the script then measures libriscv
with that cache warm and cold, and restores any cache files that existed before
it ran.

From the repository root:

```sh
cargo check --locked --manifest-path lab/runtime-comparisons/Cargo.toml --all-targets
cargo bench --manifest-path lab/runtime-comparisons/Cargo.toml --bench compare
python3 lab/runtime-comparisons/compare-processes.py --samples 10 > benchmarks/comparison.json
cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example runtime_showdown -- <engine> <elf> <mem-bytes> <guest-args...>
cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example cpython_libriscv -- 'print(6*7)'
```

Enable `--features cranelift` for experimental comparisons. Outputs go to this
workspace's `target/` directory. The guest fixtures and cross-toolchain are still
required; see [guest fixtures](../../elfs/README.md). Current runtime measurements
and reproduction commands are recorded in [BENCHMARKS.md](../../BENCHMARKS.md).
