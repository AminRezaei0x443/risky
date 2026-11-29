#!/usr/bin/env bash
# Build a pinned QuickJS-NG CLI as a static RV64 Linux executable.
# Requires git, cmake, make, and a RISC-V musl cross-toolchain.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
compiler="${CROSS:-riscv64-linux-musl-}gcc"
revision=6a9fe9af5ca0bf7c49ae697edef44864272317d1 # QuickJS-NG v0.11.0
command -v "$compiler" >/dev/null
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
git init -q "$work/source"
git -C "$work/source" fetch -q --depth 1 https://github.com/quickjs-ng/quickjs.git "$revision"
git -C "$work/source" checkout -q --detach FETCH_HEAD
"$compiler" -O2 -c "$here/atomic_shim.c" -o "$work/atomic_shim.o"
cmake -S "$work/source" -B "$work/build" \
  -DCMAKE_C_COMPILER="$compiler" \
  -DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=riscv64 \
  -DCMAKE_C_FLAGS="-O2 -march=rv64gc -mabi=lp64d -static -no-pie -Wno-error=maybe-uninitialized" \
  -DCMAKE_EXE_LINKER_FLAGS="-static -no-pie" \
  -DCMAKE_C_STANDARD_LIBRARIES="-lm -lpthread -ldl $work/atomic_shim.o" \
  -DBUILD_SHARED_LIBS=OFF
cmake --build "$work/build" --target qjs_exe -j"${JOBS:-4}"
cp "$work/build/qjs" "$here/qjs"
printf 'Built %s (QuickJS-NG %s)\n' "$here/qjs" "$revision"
