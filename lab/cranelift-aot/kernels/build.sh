#!/bin/sh
# Assemble the freestanding RV64 kernels into static ELFs. No libc, no
# runtime — _start is the entry and the program exits via ecall.
set -eu
cd "$(dirname "$0")"
CC=${CC:-riscv64-linux-gnu-gcc}
for k in mix memsum; do
  "$CC" -nostdlib -static -Wl,-e,_start -march=rv64gc -mabi=lp64 \
        -o "$k.elf" "$k.S"
  echo "built $k.elf ($(stat -c %s "$k.elf") bytes)"
done
