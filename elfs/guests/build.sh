#!/usr/bin/env bash
# Build the M18/M19 end-to-end C guest fixtures (freestanding RV64).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
CC="${CC:-riscv64-linux-gnu-gcc}"
command -v "$CC" >/dev/null || { echo "need $CC (apt install gcc-riscv64-linux-gnu)"; exit 1; }
for src in file_io; do :; done
riscv64-linux-gnu-gcc -static -O2 "$here/glibc_hello.c" -o "$here/glibc_hello" 2>/dev/null && echo "built glibc_hello" || true
for src in file_io; do
  "$CC" -nostdlib -static -O2 -march=rv64imac -mabi=lp64 \
        -ffreestanding -fno-stack-protector \
        "$here/$src.c" -o "$here/$src"
  echo "built $here/$src"
done
