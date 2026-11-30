#!/usr/bin/env bash
# Build fixtures and write starting corpora for the fuzz targets.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
bash elfs/build.sh hello arith bench
fixtures="elfs/hello/target/riscv64imac-unknown-none-elf/release/hello
elfs/arith/target/riscv64imac-unknown-none-elf/release/arith
elfs/bench/target/riscv64imac-unknown-none-elf/release/callable"

# ELF parsing and module construction: valid images and a truncated header.
for target in elf_parse module_from_elf elf_load; do
    corpus="fuzz/corpus/$target"
    mkdir -p "$corpus"
    for fixture in $fixtures; do
        cp "$fixture" "$corpus/$(basename "$fixture")"
    done
    head -c 32 "$corpus/hello" > "$corpus/truncated-header"
done

# Engine differential: raw text sections of real programs.
objcopy=${RISCV_PREFIX:-riscv64-linux-gnu-}objcopy
mkdir -p fuzz/corpus/engine_diff
for fixture in $fixtures; do
    "$objcopy" -O binary --only-section=.text "$fixture" \
        "fuzz/corpus/engine_diff/$(basename "$fixture").text"
done

# Signed capsule decoding: one valid capsule signed with a throwaway key.
mkdir -p fuzz/corpus/capsule_decode
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cargo run --locked -q -p risky-capsule --bin capsule -- keygen "$work/key"
cargo run --locked -q -p risky-capsule --bin capsule -- sign \
    elfs/hello/target/riscv64imac-unknown-none-elf/release/hello "$work/key" \
    fuzz/corpus/capsule_decode/hello.capsule hello 1000000

# Arena operations: map a writable region, write, read, and protect it.
mkdir -p fuzz/corpus/arena_ops
printf '\x00\x08\x18\x03\x00\x00\x00\x00\x00\x00\x00\x00'\
'\x02\x08\x03\x00\x11\x22\x33\x44\x55\x66\x77\x88'\
'\x03\x08\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00'\
'\x01\x08\x18\x01\x00\x00\x00\x00\x00\x00\x00\x00'\
'\x02\x08\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00' > fuzz/corpus/arena_ops/map-write-protect

# Module images and JIT cache files, written by the runtime from the fixtures
# (the cache files are prefixed with their 32-byte module hash).
cargo run --locked -q -p risky-runtime --example fuzz_seeds --features linux,jit,image-cache -- \
    fuzz/corpus $fixtures elfs/bench/target/riscv64imac-unknown-none-elf/release/sha256_1mib

# syscall_args, hostdir_paths, and sparse_ops take structured inputs that
# any byte string decodes to, and start from an empty corpus.
mkdir -p fuzz/corpus/syscall_args fuzz/corpus/hostdir_paths fuzz/corpus/sparse_ops
