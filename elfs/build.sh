#!/usr/bin/env bash
# Build one or all elfs/<name>/ fixtures.
# Usage: ./elfs/build.sh [name]
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"

if [ $# -eq 0 ]; then
    fixtures=()
    for d in "$here"/*/; do
        [ -f "$d/Cargo.toml" ] && fixtures+=("$(basename "$d")")
    done
else
    fixtures=("$@")
fi

for name in "${fixtures[@]}"; do
    dir="$here/$name"
    if [ ! -f "$dir/Cargo.toml" ]; then
        echo "skip: $name (no Cargo.toml)"
        continue
    fi
    echo "==> $name"
    (cd "$dir" && cargo build --release)
done
