#!/usr/bin/env bash
# Run separately from workspace builds: Cargo feature unification can hide leaks.
set -euo pipefail
cd "$(dirname "$0")/.."
tree="$(cargo tree --locked -p risky-runtime --no-default-features -e normal --prefix none)"
if printf '%s\n' "$tree" | grep -E '^(risky-jit|risky-syscall|libc|sha2|serde|postcard|cranelift[^ ]*) '; then
  echo "An optional dependency leaked into the minimal runtime." >&2
  exit 1
fi
cargo test --locked -p risky-core -p risky-memory -p risky-elf
cargo test --locked -p risky-runtime --no-default-features
