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

The binary is not committed, because it contains musl; build it with Zig. CI
uses Zig 0.14.1 from the `ziglang` package on PyPI:

```sh
bash elfs/musl_hello/build.sh                      # zig on PATH
python3 -m pip install ziglang==0.14.1
ZIG="python3 -m ziglang" bash elfs/musl_hello/build.sh
```

The script keeps Zig's cache in a project-local `.zig-cache`.

The script selects the integer, atomic, and compressed instruction subset and a
soft-float ABI. The runtime also implements floating-point instructions;
this fixture deliberately exercises a smaller guest configuration.

## Assembly fixtures

Some fixtures use naked assembly and disable compressed encoding to make the
instruction sequence predictable. This keeps decoder, stack-layout, and syscall
tests independent of compiler-generated startup code.
