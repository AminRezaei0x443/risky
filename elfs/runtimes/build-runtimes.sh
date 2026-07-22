#!/usr/bin/env bash
# M15/M16: build REAL language runtimes (MicroPython + QuickJS) as static
# RV64 Linux ELFs that run under risky's LinuxLike. Reproduces the binaries
# checked into this directory (which are .gitignore'd because they're large).
#
# Needs: a riscv64 musl cross toolchain. Get one with:
#   curl -fsSLO https://musl.cc/riscv64-linux-musl-cross.tgz && tar xf riscv64-linux-musl-cross.tgz
# then point CROSS at its bin/riscv64-linux-musl- prefix.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
CROSS="${CROSS:-riscv64-linux-musl-}"
GCC="${CROSS}gcc"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
command -v "$GCC" >/dev/null || { echo "set CROSS to your riscv64 musl prefix"; exit 1; }

# Sub-word atomics shim: riscv64 has no native byte/halfword atomics and the
# musl cross ships no libatomic; the guest is single-threaded under risky.
"$GCC" -O2 -c "$here/atomic_shim.c" -o "$work/atomic_shim.o"

echo "== MicroPython (minimal variant, static) =="
git clone --depth 1 https://github.com/micropython/micropython.git "$work/mpy"
make -C "$work/mpy/mpy-cross" -j"$(nproc)"
make -C "$work/mpy/ports/unix" submodules
make -C "$work/mpy/ports/unix" VARIANT=minimal CROSS_COMPILE="$CROSS" \
     CFLAGS_EXTRA="-static -no-pie -Wno-error" LDFLAGS_EXTRA="-static -no-pie" -j"$(nproc)"
cp "$work/mpy/ports/unix/build-minimal/micropython" "$here/micropython"

echo "== QuickJS (quickjs-ng, static, qjs CLI) =="
git clone --depth 1 https://github.com/quickjs-ng/quickjs.git "$work/qjs"
cmake -S "$work/qjs" -B "$work/qjs/build-rv" \
  -DCMAKE_C_COMPILER="$GCC" -DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=riscv64 \
  -DCMAKE_C_FLAGS="-static -no-pie" \
  -DCMAKE_EXE_LINKER_FLAGS="-static -no-pie $work/atomic_shim.o" -DBUILD_SHARED_LIBS=OFF
cmake --build "$work/qjs/build-rv" --target qjs_exe -j"$(nproc)"
cp "$work/qjs/build-rv/qjs" "$here/qjs"
echo "done: $here/{micropython,qjs}"
