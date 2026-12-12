#!/usr/bin/env bash
# Translate crates/risky-memory/src/regions.rs to Lean with Charon and Aeneas
# (see tools/lean/README.md).
#
#   scripts/lean-extract.sh [--check]
#
# Writes tools/lean/Risky/Regions/{Types,Funs}.lean. With --check, fails if
# the committed files differ from a fresh translation. Downloads the pinned
# Aeneas release (which bundles the matching Charon) into $AENEAS_TOOLS
# (default .local/toolchains) and installs the nightly Rust Charon needs.
# Linux x86-64.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tools=${AENEAS_TOOLS:-$root/.local/toolchains}

# Keep in sync with the `aeneas` revision in tools/lean/lakefile.lean.
aeneas_release=nightly-2026.12.11-0a8562f
aeneas_tar=aeneas-linux-x86_64.tar.gz
aeneas_sha256=adcadafc968cbeb12ee311a0e15c9f791db27587c519640c61a0faf7a7e24f87
charon_toolchain=nightly-2026-11-25

dir=$tools/aeneas-$aeneas_release
if [ ! -x "$dir/aeneas" ]; then
    mkdir -p "$dir"
    curl --fail --location --retry 3 -o "$dir/$aeneas_tar" \
        "https://github.com/AeneasVerif/aeneas/releases/download/$aeneas_release/$aeneas_tar"
    echo "$aeneas_sha256  $dir/$aeneas_tar" | sha256sum --check --quiet
    tar -xzf "$dir/$aeneas_tar" -C "$dir"
fi
rustup toolchain list | grep -q "^$charon_toolchain" ||
    rustup toolchain install "$charon_toolchain" --profile minimal --component rustc-dev,rust-src,llvm-tools,miri
export LD_LIBRARY_PATH=$(rustc +"$charon_toolchain" --print sysroot)/lib
export PATH=$dir:$PATH

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(cd "$root/crates/risky-memory" &&
    RUSTUP_TOOLCHAIN=$charon_toolchain charon cargo --preset=aeneas \
        --start-from 'crate::regions' --dest-file "$work/risky_memory.llbc" -- --lib)
aeneas -backend lean -split-files -subdir Risky/Regions -dest "$work/out" "$work/risky_memory.llbc"

out=$root/tools/lean/Risky/Regions
if [ "${1:-}" = --check ]; then
    for f in Types.lean Funs.lean; do
        diff -u "$out/$f" "$work/out/Risky/Regions/$f"
    done
    echo "the Lean translation is up to date"
else
    mkdir -p "$out"
    cp "$work/out/Risky/Regions/Types.lean" "$work/out/Risky/Regions/Funs.lean" "$out/"
fi
