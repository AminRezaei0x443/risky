#!/usr/bin/env bash
# Verify the Verus-annotated code (see tools/verus/README.md).
#
#   scripts/verus.sh
#
# Downloads the pinned Verus release into $VERUS_TOOLS (default
# .local/toolchains), installs the Rust toolchain that release needs, and
# runs `cargo verus focus` on every crate with `[package.metadata.verus]`.
# Linux x86-64.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tools=${VERUS_TOOLS:-$root/.local/toolchains}

# Keep in sync with `vstd` in the root Cargo.toml.
verus_version=0.2026.12.06.d8ac11a
verus_zip=verus-$verus_version-x86-linux.zip
verus_sha256=48b15010f46aa5a8f9bf3452dd8729643db2b99bd536dc74367310e15a156d0e
verus_toolchain=1.100.1-x86_64-unknown-linux-gnu

dir=$tools/verus-$verus_version
if [ ! -x "$dir/verus-x86-linux/cargo-verus" ]; then
    mkdir -p "$dir"
    curl --fail --location --retry 3 -o "$dir/$verus_zip" \
        "https://github.com/verus-lang/verus/releases/download/release/$verus_version/$verus_zip"
    echo "$verus_sha256  $dir/$verus_zip" | sha256sum --check --quiet
    (cd "$dir" && unzip -q -o "$verus_zip")
fi
rustup toolchain list | grep -q "^$verus_toolchain" ||
    rustup toolchain install "$verus_toolchain" --profile minimal
export PATH=$dir/verus-x86-linux:$PATH

cd "$root"
for crate in risky-memory; do
    cargo verus focus --locked -p "$crate"
done
