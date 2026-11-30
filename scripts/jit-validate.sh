#!/usr/bin/env bash
# Validate the JIT's IR path with Z3: lowering, CSE, DCE, and the x86-64 IR
# backend, block by block (see tools/jit-validation/README.md).
#
#   scripts/jit-validate.sh [--random N] [ELF...]
#
# With no ELF arguments, validates N random blocks (default 20000) and every
# block of the guest ELFs committed under elfs/. Downloads the pinned Z3
# into $JIT_VALIDATE_TOOLS (default .local/toolchains) unless RISKY_Z3 names
# a binary. Linux x86-64.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tools=${JIT_VALIDATE_TOOLS:-$root/.local/toolchains}

z3_version=4.12.6
z3_zip=z3-$z3_version-x64-glibc-2.35
z3_sha256=6719feaa729c321a73db870d7f7ebc111c6e0919ba4e0b34942976e3788d4a6d
if [ -z "${RISKY_Z3:-}" ]; then
    z3=$tools/z3/$z3_zip/bin/z3
    if [ ! -x "$z3" ]; then
        mkdir -p "$tools/z3"
        curl --fail --location --retry 3 -o "$tools/z3/z3.zip" \
            "https://github.com/Z3Prover/z3/releases/download/z3-$z3_version/$z3_zip.zip"
        echo "$z3_sha256  $tools/z3/z3.zip" | sha256sum --check --quiet
        (cd "$tools/z3" && unzip -q -o z3.zip)
    fi
    export RISKY_Z3=$z3
fi

random=20000
if [ "${1:-}" = --random ]; then random=$2; shift 2; fi
if [ $# -eq 0 ]; then
    set -- "$root"/elfs/musl_hello/musl_hello "$root"/elfs/guests/aot_loop \
        "$root"/elfs/guests/file_io "$root"/elfs/guests/glibc_hello
fi
cd "$root"
cargo run --locked --release -q -p risky-jit-validate -- --random "$random" "$@"
