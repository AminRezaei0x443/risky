# Fuzzing Risky

Run these targets from the repository root with a nightly Rust toolchain and
`cargo-fuzz`. They exercise the interpreter-side decoding and loading paths.

| Target | Input | Checks and scope |
| --- | --- | --- |
| `decode` | First two bytes form a little-endian compressed instruction and the first four form a standard instruction | Both paths must handle arbitrary encodings. The decoder also checks that a nonzero decompression yields a legal base encoding. |
| `elf_parse` | Entire byte array | Header parsing and, on success, the program header, section header, and symbol table walks must each return a value or a typed error without panicking. |
| `module_from_elf` | Entire byte array | Module construction exercises ELF parsing and predecode, including code reached only after a successful parse. |

LibFuzzer uses instrumented coverage to choose which inputs to preserve and
mutate. It does not know the instruction or ELF formats. A valid ELF seed lets
mutations reach section and segment handling. Invalid and truncated seeds exercise
error handling. For the decoder, short inputs reach the compressed path or
exercise the length guard. Bytes after the first four carry no information.

Build representative ELF seeds and run the targets with explicit time budgets.

```sh
bash scripts/seed-fuzz.sh
cargo +nightly fuzz run decode -- -max_len=4 -max_total_time=60
cargo +nightly fuzz run elf_parse -- -max_total_time=60
cargo +nightly fuzz run module_from_elf -- -max_total_time=60
```

## Assessing coverage

Generate source coverage with `cargo +nightly fuzz coverage <target>` and inspect
the report for both accepted and rejected paths. For instructions, review uncaught
encoding classes against the supported ISA profile and use independent semantic
checks for results. For ELF, check whether the corpus reaches segment handling,
entry-point selection, and predecode. Add fixtures or a structured generator when
coverage stalls at the parser. A high count of reached functions says little
about correctness if the harness never checks the results.

The compressed decoder also has a deterministic test of all 65,536 encodings.
The fuzz targets here cover process-local parser and decoder behavior. Syscalls,
permissions, and JIT execution need their own harnesses and oracles.
