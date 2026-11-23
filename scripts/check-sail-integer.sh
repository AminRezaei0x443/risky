#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
sail=${SAIL_RISCV:-sail_riscv_sim}
cross=${RISCV_PREFIX:-riscv64-linux-gnu-}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
python3 scripts/sail-integer-fixture.py > "$work/integer.S"
"$cross"gcc -march=rv64im -mabi=lp64 -static -nostdlib -nostartfiles -no-pie \
    -Wl,--build-id=none,-Ttext-segment=0x80000000 "$work/integer.S" -o "$work/integer.elf"
"$sail" --inst-limit 20000 --signature-granularity 8 \
    --test-signature "$work/sail.sig" "$work/integer.elf"
test -s "$work/sail.sig"
RISKY_SAIL_ELF="$work/integer.elf" RISKY_SAIL_SIGNATURE="$work/sail.sig" \
    cargo test --locked -p risky-runtime --features jit --test sail_integer -- --ignored
