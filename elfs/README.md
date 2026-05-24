# elfs/

Cross-compiled RISC-V test fixtures. Each subdirectory is a standalone
Cargo package that builds to an RV64 ELF; they are excluded from the host
workspace because they target a different architecture.

## Building

```sh
# From the repo root:
./elfs/build.sh                    # build all fixtures
./elfs/build.sh arith              # build one

# Or directly inside a fixture:
cd elfs/arith && cargo build --release
```

The produced ELF lives at
`elfs/<name>/target/riscv64imac-unknown-none-elf/release/<name>`.

## Running through risky

```sh
cargo run -p risky-cli -- run \
    elfs/arith/target/riscv64imac-unknown-none-elf/release/arith
# → risky: exited 98 (36 instr)
```

## Fixtures

| Name         | What it does                                                          | Exit |
| ------------ | --------------------------------------------------------------------- | ---- |
| `arith`      | Sum 1..=10, double, subtract 12; ecall exit.                          | 98   |
| `hello`      | Writes "hello from risky\n" via raw write(2), exits.                  | 0    |
| `echo_argc`  | Reads argc from sp; exits with that. Validates stack/argv setup.      | argc |
| `musl_hello` | C program linked against static musl; printf via write/writev/_Exit.  | 0    |

### Building `musl_hello`

Requires Zig (`brew install zig`). Cache uses a project-local `.zig-cache`
to avoid touching `~/.cache/zig`:

```sh
cd elfs/musl_hello
ZIG_GLOBAL_CACHE_DIR=$PWD/.zig-cache \
ZIG_LOCAL_CACHE_DIR=$PWD/.zig-cache \
zig cc -target riscv64-linux-musl \
       -mcpu=generic_rv64+m+a+c-d-f \
       -static -O2 \
       -o musl_hello main.c
```

`-mcpu=generic_rv64+m+a+c-d-f` enables IMAC and disables D/F — risky M1
has no F+D support yet, so the soft-float musl ABI is required.

## Why naked asm?

risky M0 supports only RV64I. Rust's `riscv64imac-unknown-none-elf`
target bakes the `C` (compressed) extension into the lp64 ABI string, and
`-C target-feature=-c` does not reliably strip it from compiler-generated
code (LLVM still emits compressed encodings for many sequences). The
clean stable-Rust workaround is to write each fixture's body inside a
`#[unsafe(naked)]` function with `naked_asm!`. `.option norvc` plus
`.option arch, -c` forces the assembler to reject compressed encoding,
guaranteeing a pure RV64I binary.

When risky gains the `C` extension (M1), fixtures can switch to ordinary
Rust source.
