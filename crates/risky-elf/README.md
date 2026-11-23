# risky-elf

Parser and loader for little-endian RISC-V ELF64 guest executables.

`Elf64::parse` checks the ELF header (64-bit class, little-endian, `EM_RISCV`, `ET_EXEC` or `ET_DYN`); the program headers, section headers, and symbol table are read on demand with bounds checks. `load_into` maps the `PT_LOAD` segments and the TLS block into a `LoaderMemory` backend and copies their file bytes. Segment page ranges that overlap or touch are mapped once with the union of their permissions. Relocations and `PT_INTERP` are not supported. The `linux` feature adds the initial stack with argv, environment, and auxiliary vector. Embedders typically use `risky-runtime` to combine these operations.

From the repository root:

```sh
cargo test -p risky-elf --features linux
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
