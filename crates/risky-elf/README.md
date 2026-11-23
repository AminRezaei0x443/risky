# risky-elf

Parser and loader for little-endian RISC-V ELF64 guest executables.

Use `Elf64::parse` to inspect an input image, or `load_into` to map load segments through the guest memory contract. The `linux` feature adds initial argv, environment, and auxiliary vector setup. Embedders typically use `risky-runtime` to combine these operations.

From the repository root:

```sh
cargo test -p risky-elf --features linux
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
