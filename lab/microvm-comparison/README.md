# MicroVM comparison

`compare-firecracker.py` compares starting a Firecracker microVM with starting
a Risky guest. Both run a program that prints one line and exits:

- Firecracker boots its CI guest kernel with an initramfs whose `/init` is a
  static x86-64 program. The boot options are Firecracker's recommended
  minimal set (no PCI, modules, or keyboard probing), and a guest reboot ends
  the Firecracker process.
- Risky runs the `hello` RV64 fixture with the `risky` CLI.

For each, the script measures fresh processes in round-robin order: wall time
from process start to exit, and peak RSS. It also restores a Firecracker
snapshot of a booted, idle guest and measures the time until the restore
request returns with the VM running.

Requirements: read-write access to `/dev/kvm`, `gcc` with static libc, and
network access. Firecracker and the guest kernel are downloaded into `--work`
and checked against pinned SHA-256 digests.

```sh
bash elfs/build.sh hello
python3 lab/microvm-comparison/compare-firecracker.py --samples 20 > benchmarks/microvm.json
```

Results are in [BENCHMARKS.md](../../BENCHMARKS.md).
