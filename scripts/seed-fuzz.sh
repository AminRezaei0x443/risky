#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
bash elfs/build.sh hello arith bench
for target in elf_parse module_from_elf; do
    corpus="fuzz/corpus/$target"
    mkdir -p "$corpus"
    for fixture in hello arith; do
        cp "elfs/$fixture/target/riscv64imac-unknown-none-elf/release/$fixture" "$corpus/$fixture"
    done
    cp elfs/bench/target/riscv64imac-unknown-none-elf/release/callable "$corpus/callable"
    head -c 32 "$corpus/hello" > "$corpus/truncated-header"
done
