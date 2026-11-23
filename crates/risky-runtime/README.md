# risky-runtime

The embedding API for loading and running RISC-V guest programs.

Parse a guest with `Module::from_elf`, configure it through `RuntimeBuilder` or `RuntimeConfig`, and use `run_engine` to honor the selected engine. Start with the default interpreters and a deny-all host handler. Enable `linux` for the supported Linux ABI or pass a custom handler for another guest ABI. See the repository README for the full feature table and a restricted filesystem example.

From the repository root:

```sh
cargo test -p risky-runtime --features linux
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
