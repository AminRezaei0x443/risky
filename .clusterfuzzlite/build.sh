#!/bin/bash -eu
# Build every fuzz target for ClusterFuzzLite and package its seed corpus.
cd "$SRC/risky"

# Seeds are built from RISC-V fixtures with a normal (uninstrumented) build,
# so the fuzzing compiler flags must not leak into it.
env -u RUSTFLAGS -u CFLAGS -u CXXFLAGS -u LDFLAGS -u CC -u CXX \
    RISCV_PREFIX=riscv64-linux-gnu- bash scripts/seed-fuzz.sh

cargo fuzz build -O --debug-assertions
targets=$(cargo fuzz list)
for t in $targets; do
    cp "fuzz/target/x86_64-unknown-linux-gnu/release/$t" "$OUT/"
    if [ -d "fuzz/corpus/$t" ] && [ -n "$(ls -A "fuzz/corpus/$t")" ]; then
        (cd "fuzz/corpus/$t" && zip -qr "$OUT/${t}_seed_corpus.zip" .)
    fi
done
# `decode` reads at most one 32-bit instruction word.
printf '[libfuzzer]\nmax_len = 4\n' > "$OUT/decode.options"
