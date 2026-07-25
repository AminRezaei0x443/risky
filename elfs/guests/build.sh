#!/usr/bin/env bash
# Build the M18/M19 end-to-end C guest fixtures (freestanding RV64).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
CC="${CC:-riscv64-linux-gnu-gcc}"
command -v "$CC" >/dev/null || { echo "need $CC (apt install gcc-riscv64-linux-gnu)"; exit 1; }

# Freestanding raw-syscall guests (no libc) for the M18 VFS e2e test.
for src in file_io; do
  "$CC" -nostdlib -static -O2 -march=rv64imac -mabi=lp64 \
        -ffreestanding -fno-stack-protector \
        "$here/$src.c" -o "$here/$src"
  echo "built $here/$src"
done

"$CC" -nostdlib -static -O2 -march=rv64imac -mabi=lp64 \
      "$here/aot_loop.S" -o "$here/aot_loop"
echo "built $here/aot_loop"

# A tiny glibc-static guest — proves risky runs a full glibc C runtime
# (used to isolate the M25.1 CPython bring-up; see docs/bench/m25-cpython.md).
"$CC" -static -O2 "$here/glibc_hello.c" -o "$here/glibc_hello"
echo "built $here/glibc_hello"
