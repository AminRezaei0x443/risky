# risky-cli

Command-line runner (`risky`) for trusted local RISC-V guest ELF files.

`risky run` uses the reference interpreter by default. Build with `--features jit` and add `--engine jit` to select native execution on an x86-64 or AArch64 host. The CLI grants every capability, forwards guest output to the terminal, and sets only an instruction limit; guests see no host files. Use the runtime library and explicit grants to embed restricted guests. `risky test` runs riscv-tests style binaries.

From the repository root:

```sh
cargo run -p risky-cli -- run guest.elf
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
