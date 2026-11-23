# risky-cli

Command-line runner for trusted local RISC-V guest ELF files.

Run a guest with the command below. Build with `--features jit` and add `--engine jit` to select native execution on a supported host. The CLI grants broad capabilities. Use the runtime library and explicit grants to embed restricted guests.

From the repository root:

```sh
cargo run -p risky-cli -- run guest.elf
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
