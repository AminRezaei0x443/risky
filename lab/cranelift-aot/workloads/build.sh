#!/bin/sh
# Compile the real C workloads to freestanding static RV64 ELFs.
set -eu
cd "$(dirname "$0")"
CC=${CC:-riscv64-linux-gnu-gcc}
for w in callloop hash matmul; do
  "$CC" -O2 -nostdlib -static -fno-builtin -Wl,-e,_start \
        -march=rv64gc -mabi=lp64 -o "$w.elf" "$w.c"
  echo "built $w.elf ($(stat -c %s "$w.elf") bytes)"
done
