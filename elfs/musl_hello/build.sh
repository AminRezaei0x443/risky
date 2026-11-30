#!/usr/bin/env bash
# Build the static musl fixture with Zig's bundled musl.
#
# Uses $ZIG if set (for example `ZIG="python3 -m ziglang"` after
# `pip install ziglang==0.14.1`), otherwise `zig` on PATH. The binary is not
# committed because it contains musl; build it instead.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
read -r -a zig <<<"${ZIG:-zig}"
export ZIG_GLOBAL_CACHE_DIR="$here/.zig-cache" ZIG_LOCAL_CACHE_DIR="$here/.zig-cache"
"${zig[@]}" cc -target riscv64-linux-musl \
    -mcpu=generic_rv64+m+a+c-d-f \
    -static -O2 \
    -o "$here/musl_hello" "$here/main.c"
echo "built $here/musl_hello"
