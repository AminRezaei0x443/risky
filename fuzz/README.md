# Fuzzing Risky

The fuzz targets feed generated inputs to the parts of Risky that handle
untrusted data: guest instructions, guest ELF images, guest memory accesses,
and signed capsules. Each target checks a stated property on every input, not
only that the code does not panic.

## Running

Use a nightly Rust toolchain and `cargo-fuzz` from the repository root. Build
the starting corpora first, then run each target with a time budget.

```sh
bash scripts/seed-fuzz.sh
cargo +nightly fuzz run decode -- -max_len=4 -max_total_time=60
cargo +nightly fuzz run elf_parse -- -max_total_time=60
cargo +nightly fuzz run module_from_elf -- -max_total_time=60
cargo +nightly fuzz run elf_load -- -max_total_time=60
cargo +nightly fuzz run arena_ops -- -max_total_time=60
cargo +nightly fuzz run engine_diff -- -max_total_time=60
cargo +nightly fuzz run capsule_decode -- -max_total_time=60
```

A failing input is saved under `fuzz/artifacts/<target>/`. Rerun it with
`cargo +nightly fuzz run <target> <file>`. Turn each fixed failure into a
regression test in the affected crate, because the corpora and artifacts are
not committed.

## Targets

| Target | Untrusted input | Property checked | Code under test |
| --- | --- | --- | --- |
| `decode` | A 16-bit and a 32-bit instruction word | Decoding never panics; a nonzero compressed encoding expands to a legal base instruction | `risky-core` decoder and RVC expansion |
| `elf_parse` | A guest ELF image | The header parse and the program header, section header, and symbol table walks return a value or a typed error | `risky-elf` parser |
| `module_from_elf` | A guest ELF image | Parsing, symbol lookup, and predecoding never panic | `Module::from_elf` |
| `elf_load` | A guest ELF image | Loading into a 16 MiB arena with a Linux initial stack never panics or overflows (fuzz builds enable debug assertions); a successful load puts the stack pointer inside the stack | `risky-elf` loader and initial stack |
| `arena_ops` | A sequence of map, protect, read, and write operations, including addresses outside the arena | After every operation the arena agrees with an independent model on success or failure, on every value read, and on every byte of memory, so a rejected write changes nothing and a successful write changes only its own bytes | `ContigArena` bounds and permission checks |
| `engine_diff` | Random guest code plus one writable data page | When the reference interpreter stops within 4,096 instructions, the predecoded interpreter and the JIT stop with the same outcome (including the complete trap value), registers, PC, `instret`, `fcsr`, and guest memory | Predecode, instruction fusion, `step_fast`, and the baseline JIT, against the reference interpreter |
| `capsule_decode` | A signed capsule file | Decoding and verification return a typed error; a decoded capsule re-encodes to a stable encoding | `SignedCapsule` decoding and verification |

## How inputs are generated

libFuzzer does not know the formats. It records which code edges each input
reaches, keeps inputs that reach new edges, and mutates them by flipping bits,
inserting and deleting bytes, splicing two inputs, and copying constants it saw
the code compare against. Coverage grows from the seeds, so the seeds decide
how quickly a target gets past its first checks:

- ELF targets start from real fixtures (`hello`, `arith`, `callable`, and for
  `elf_load` also `file_io` and `glibc_hello`) plus a truncated header, so
  mutations reach segment and section handling instead of stopping at the
  magic number.
- `engine_diff` starts from the text sections of real fixtures.
- `capsule_decode` starts from one validly signed capsule.
- `arena_ops` interprets each 12-byte chunk as an operation, so any byte
  string is a valid operation sequence.
- `decode` needs no seeds: four bytes cover the whole input space.

## Is a target good enough?

Judge each target on three things.

1. **Every untrusted input has a target.** The table above lists the inputs
   that are covered. The next section lists the ones that are not.
2. **The target checks a property that can fail.** A target that only calls
   the code finds crashes. A model (`arena_ops`), a second implementation
   (`engine_diff`), or a round trip (`capsule_decode`) also finds wrong
   answers.
3. **The corpus reaches the code under test.** Measure it after a run:

   ```sh
   cargo +nightly fuzz coverage <target>
   llvm-cov report target/x86_64-unknown-linux-gnu/coverage/x86_64-unknown-linux-gnu/release/<target> \
       -instr-profile=fuzz/coverage/<target>/coverage.profdata
   ```

   `llvm-cov` comes with `rustup component add llvm-tools --toolchain nightly`.
   Use `llvm-cov show` with the same arguments to see which lines were missed,
   then decide whether each one needs a seed, a structured generator, or a
   different target.

Line coverage of the code under test, measured on 2026-11-23 after runs of
two to three minutes per target from the seeds above:

| Target | File | Lines covered |
| --- | --- | --- |
| `decode` | `risky-core/src/decode.rs` | 298 of 298 (100%) |
| `decode` | `risky-core/src/rvc.rs` | 266 of 268 (99%) |
| `elf_parse` | `risky-elf/src/parse.rs` | 185 of 185 (100%) |
| `elf_load` | `risky-elf/src/load.rs` | 143 of 145 (99%) |
| `elf_load` | `risky-elf/src/linux.rs` | 103 of 103 (100%) |
| `module_from_elf` | `risky-runtime/src/module.rs` | 49 of 73 (67%) |
| `module_from_elf` | `risky-core/src/predecode.rs` | 66 of 102 (65%) |
| `arena_ops` | `risky-memory/src/arena.rs` | 208 of 304 (68%) |
| `capsule_decode` | `risky-capsule/src/lib.rs` | 50 of 138 (36%) |

The uncovered parts of `arena.rs` are snapshot, restore, and host-side
unchecked access, which `arena_ops` does not call. Most of `risky-capsule`'s
`lib.rs` is signing and authoring, which no untrusted input reaches; mutated
capsules also rarely keep a valid signature, so verification past the
signature check is reached mainly through the seed. Full line coverage does
not mean every behavior was checked: an input can reach a line and still not
trigger the case that breaks it.

## Not yet fuzzed

- Syscall arguments from the guest to `LinuxLike`, including guest pointers,
  lengths, and flag combinations.
- Guest paths through `MountTable` and `HostDirFs`, with an oracle that the
  resolved host path stays inside the mount.
- `.risky` module images (`image-cache`). Only trusted code should write them,
  but decoding should still fail cleanly.
- Typed call argument marshalling and the gateway's JSON-RPC framing.
- `SparsePages`, with the same model as `arena_ops` plus copy-on-write clones.
- The Cranelift tiers in `engine_diff`.

The compressed decoder also has a deterministic test of all 65,536 encodings
in `crates/risky-core/tests/rvc_encodings.rs`.
