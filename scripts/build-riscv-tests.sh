#!/usr/bin/env bash
# Build the pinned physical-mode RV64 corpus used by Risky's test runner.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
checkout="$root/.local/riscv-tests"
revision=3df703cd52d5f0d8224e3c50bf03c6cb70efff98
mkdir -p "$checkout"
git -C "$checkout" init -q
git -C "$checkout" fetch -q --depth 1 https://github.com/riscv-software-src/riscv-tests.git "$revision"
git -C "$checkout" checkout -q --detach FETCH_HEAD
git -C "$checkout" submodule update --init --depth 1
cd "$checkout/isa"
targets=()
for source in rv64u{i,m,a,c,f,d}/*.S; do
    targets+=("${source%/*}-p-$(basename "$source" .S)")
done
make -j"${JOBS:-4}" RISCV_PREFIX="${RISCV_PREFIX:-riscv64-linux-gnu-}" "${targets[@]}"
