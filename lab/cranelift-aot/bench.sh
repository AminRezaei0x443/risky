#!/bin/sh
# Sampled AOT-vs-risky matrix, pinned to one core. Emits raw RESULT lines
# prefixed with workload+sample so summarize.py can aggregate medians.
set -eu
cd "$(dirname "$0")"
export PATH="/home/paseou/.cargo/bin:$PATH"
export RUSTUP_TOOLCHAIN=stable
cargo build --release >/dev/null 2>&1
kernels/build.sh >/dev/null

PIN="${PIN:-taskset -c 2}"
RUNS="${RUNS:-5}"
AOT=./target/release/aot
BASE=./target/release/baseline

for k in mix memsum; do
  elf="kernels/$k.elf"
  # one warm-up per mode
  $PIN $AOT "$elf"           >/dev/null
  $PIN $BASE jit "$elf"      >/dev/null
  n=1
  while [ "$n" -le "$RUNS" ]; do
    printf 'workload=%s sample=%s ' "$k" "$n"; $PIN $AOT "$elf"
    printf 'workload=%s sample=%s ' "$k" "$n"; $PIN $AOT "$elf" --object
    printf 'workload=%s sample=%s ' "$k" "$n"; $PIN $BASE ref  "$elf"
    printf 'workload=%s sample=%s ' "$k" "$n"; $PIN $BASE fast "$elf"
    printf 'workload=%s sample=%s ' "$k" "$n"; $PIN $BASE jit  "$elf"
    n=$((n + 1))
  done
done
