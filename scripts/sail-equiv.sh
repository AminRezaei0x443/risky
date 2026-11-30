#!/usr/bin/env bash
# Regenerate crates/risky-sail-equiv/src/generated.rs from the Sail RISC-V
# model, and optionally prove it against Risky's interpreter with Kani.
#
#   scripts/sail-equiv.sh            regenerate generated.rs
#   scripts/sail-equiv.sh --check    regenerate and fail if it differs
#   scripts/sail-equiv.sh --kani [-j N] [--shard K/N | harness...]
#                                    run the Kani proofs, N at a time: the
#                                    named forms (as in `generated::proofs`),
#                                    every K-th of N, or all of them
#
# Downloads and builds pinned versions of Z3, Isla, and the Isla snapshot of
# the Sail model into $SAIL_EQUIV_TOOLS (default .local/toolchains). Linux
# x86-64 only. See tools/sail-equiv/README.md.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tools=${SAIL_EQUIV_TOOLS:-$root/.local/toolchains}
mode=gen
case "${1:-}" in
    --check) mode=check; shift ;;
    --kani) mode=kani; shift ;;
esac

# Pinned inputs.
z3_version=4.12.6
z3_zip=z3-$z3_version-x64-glibc-2.35
z3_sha256=6719feaa729c321a73db870d7f7ebc111c6e0919ba4e0b34942976e3788d4a6d
isla_commit=e9b5d945394277656593a0d429466d7fa0a2b4b3
snapshots_commit=d8b31014643035a3b11071e56ef30001de3f52ab
model_sha256=f775491d50fd8cf3d8641545f3ac93bd7230899630be7534f59925fda4ba4113

if [ "$mode" = kani ]; then
    jobs=1
    if [ "${1:-}" = -j ]; then jobs=$2; shift 2; fi
    all=$(sed -n 's/^    fn \([a-z0-9_]*\)() { check_.*/\1/p' "$root/crates/risky-sail-equiv/src/generated.rs")
    if [ "${1:-}" = --shard ]; then
        IFS=/ read -r k n <<<"$2"
        names=$(awk -v k="$k" -v n="$n" 'NR % n == k % n' <<<"$all")
    elif [ $# -gt 0 ]; then
        names=$(printf '%s\n' "$@")
    else
        names=$all
    fi
    cd "$root"
    cargo kani -p risky-sail-equiv --only-codegen
    # One process per proof, so each result is reported with its name. Most
    # take one to seven minutes and `fence` about 26; the timeout catches a
    # change that makes a proof blow up.
    logs=$(mktemp -d)
    trap 'rm -rf "$logs"' EXIT
    export logs
    # shellcheck disable=SC2016
    xargs -P "$jobs" -I{} bash -c '
        start=$(date +%s)
        if cargo kani -p risky-sail-equiv --harness "generated::proofs::{}" --exact \
            -Z unstable-options --harness-timeout 60m > "$logs/{}.log" 2>&1 \
            && grep -q "VERIFICATION:- SUCCESSFUL" "$logs/{}.log"; then
            echo "verified {} in $(( $(date +%s) - start ))s"
        else
            echo "FAILED {} after $(( $(date +%s) - start ))s"
            grep -E "Failed Checks|timed out|^error" "$logs/{}.log" | head -5
            touch "$logs/{}.failed"
        fi' <<<"$names"
    failed=$(cd "$logs" && ls -- *.failed 2>/dev/null | sed 's/\.failed$//' || true)
    total=$(wc -l <<<"$names")
    if [ -n "$failed" ]; then
        echo "$(wc -l <<<"$failed") of $total proofs failed:" $failed >&2
        exit 1
    fi
    echo "all $total proofs verified"
    exit 0
fi

# Isla requires the configuration's toolchain to exist, although the
# opcodes are given in binary.
for tool in riscv64-linux-gnu-as riscv64-linux-gnu-objdump riscv64-linux-gnu-ld riscv64-linux-gnu-nm; do
    command -v "$tool" > /dev/null || { echo "$tool not found: install binutils-riscv64-linux-gnu" >&2; exit 1; }
done

mkdir -p "$tools"
z3=$tools/z3/$z3_zip
if [ ! -x "$z3/bin/z3" ]; then
    mkdir -p "$tools/z3"
    curl --fail --location --retry 3 -o "$tools/z3/z3.zip" \
        "https://github.com/Z3Prover/z3/releases/download/z3-$z3_version/$z3_zip.zip"
    echo "$z3_sha256  $tools/z3/z3.zip" | sha256sum --check --quiet
    (cd "$tools/z3" && unzip -q -o z3.zip)
fi
export LD_LIBRARY_PATH=$z3/bin${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}

isla=$tools/isla
if [ "$(git -C "$isla" rev-parse HEAD 2>/dev/null)" != "$isla_commit" ]; then
    rm -rf "$isla"
    git init -q "$isla"
    git -C "$isla" fetch -q --depth 1 https://github.com/rems-project/isla.git "$isla_commit"
    git -C "$isla" checkout -q FETCH_HEAD
fi
if [ ! -x "$isla/target/release/isla-footprint" ]; then
    (cd "$isla" && LIBRARY_PATH=$z3/bin Z3_SYS_Z3_HEADER=$z3/include/z3.h CPATH=$z3/include \
        cargo build -q --locked --release --bin isla-footprint)
fi

model=$tools/riscv_model_rv64d.ir
if ! echo "$model_sha256  $model" | sha256sum --check --quiet 2>/dev/null; then
    curl --fail --location --retry 3 -o "$model.tmp" \
        "https://raw.githubusercontent.com/rems-project/isla-snapshots/$snapshots_commit/riscv_model_rv64d.ir"
    echo "$model_sha256  $model.tmp" | sha256sum --check --quiet
    mv "$model.tmp" "$model"
fi
python3 "$root/tools/sail-equiv/patch_ir.py" "$model" "$tools/model.ir"

out=$root/crates/risky-sail-equiv/src/generated.rs
target=$out
if [ "$mode" = check ]; then
    target=$(mktemp)
    trap 'rm -f "$target"' EXIT
fi
python3 "$root/tools/sail-equiv/gen.py" --isla "$isla/target/release/isla-footprint" \
    --model "$tools/model.ir" --config "$root/tools/sail-equiv/isla.toml" \
    --out "$target" --cache "${SAIL_EQUIV_CACHE:-$root/.local/sail-equiv-cache}"
if [ "$mode" = check ]; then
    if cmp -s "$out" "$target"; then
        echo "generated.rs is up to date"
    else
        diff -u "$out" "$target" | head -200
        echo "generated.rs differs from the model; run scripts/sail-equiv.sh" >&2
        exit 1
    fi
fi
