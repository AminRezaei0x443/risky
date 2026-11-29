#!/usr/bin/env bash
# Build the pinned riscv-arch-test corpus for Risky and generate each test's
# reference signature with the pinned Sail RISC-V model.
#
# riscv-arch-test 3.x ships no reference signatures (RISCOF generates them
# with Sail), so this script does the same: every applicable test is compiled
# once against tools/arch-test/env, Sail runs that exact ELF, and the
# signature is stored beside it. crates/risky-runtime/tests/arch_test.rs then
# compares every Risky engine with those references.
#
# Output: .local/arch-test/<suite>/<test>.{elf,signature} and
# .local/arch-test/manifest.tsv. Reruns reuse up-to-date outputs.
#
# Environment: RISCV_PREFIX (default riscv64-linux-gnu-), SAIL_RISCV (path to
# sail_riscv_sim; otherwise the pinned 0.16 release is downloaded into
# .local/), JOBS (default nproc).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
checkout="$root/.local/riscv-arch-test"
out="$root/.local/arch-test"
env_dir="$root/tools/arch-test/env"
# riscv-arch-test 3.10.0, the last release of the RISCOF-era 3.x layout.
revision=fc32e41d49480fd99ba0a192dfff9c3319b44873
sail_version=0.16
cross=${RISCV_PREFIX:-riscv64-linux-gnu-}
jobs=${JOBS:-$(nproc 2>/dev/null || echo 4)}

if [ "$(git -C "$checkout" rev-parse HEAD 2>/dev/null || true)" != "$revision" ]; then
    mkdir -p "$checkout"
    git -C "$checkout" init -q
    git -C "$checkout" fetch -q --depth 1 https://github.com/riscv-non-isa/riscv-arch-test.git "$revision"
    git -C "$checkout" checkout -q --detach FETCH_HEAD
fi

sail=${SAIL_RISCV:-}
if [ -z "$sail" ]; then
    case "$(uname -s)-$(uname -m)" in
        Linux-x86_64)
            asset=sail-riscv-Linux-x86_64
            sha=f9bb8a32b8f3eddbdf69b3a29d96dff4ba1e77f45877165e0478418367da6bee ;;
        Linux-aarch64)
            asset=sail-riscv-Linux-aarch64
            sha=92163c1b02b416ae6a031283e0b2085674daed5dfa2d79b1c929ef23da51da73 ;;
        *) echo "set SAIL_RISCV to a Sail RISC-V $sail_version sail_riscv_sim" >&2; exit 1 ;;
    esac
    sail_dir="$root/.local/sail-riscv-$sail_version"
    sail="$sail_dir/$asset/bin/sail_riscv_sim"
    if [ ! -x "$sail" ]; then
        mkdir -p "$sail_dir"
        curl --fail --silent --show-error --location --retry 3 \
            "https://github.com/riscv/sail-riscv/releases/download/$sail_version/$asset.tar.gz" \
            -o "$sail_dir/$asset.tar.gz"
        echo "$sha  $sail_dir/$asset.tar.gz" | sha256sum --check --quiet
        tar -xzf "$sail_dir/$asset.tar.gz" -C "$sail_dir"
    fi
fi
"$sail" --version | grep -qx "$sail_version" || {
    echo "expected Sail RISC-V $sail_version at $sail" >&2
    exit 1
}

mkdir -p "$out"
python3 -I "$root/tools/arch-test/select-tests.py" "$checkout/riscv-test-suite" \
    "$root/tools/arch-test/exclusions.tsv" > "$out/manifest.tsv.new"

build_one() {
    local suite=$1 name=$2 source=$3 march=$4 macros=$5
    local src="$checkout/riscv-test-suite/$source" dir="$out/$suite"
    local elf="$dir/$name.elf" sig="$dir/$name.signature" log="$dir/$name.sail.log"
    local input fresh=1
    [ -s "$sig" ] && [ "$sig" -nt "$elf" ] || fresh=0
    for input in "$src" "${inputs[@]}"; do
        [ "$fresh" = 1 ] && [ "$elf" -nt "$input" ] || fresh=0
    done
    [ "$fresh" = 1 ] && return 0
    mkdir -p "$dir"
    rm -f "$elf" "$sig"
    local defines=()
    for macro in $macros; do defines+=("-D$macro"); done
    "${cross}gcc" -march="$march" -mabi=lp64 -static -mcmodel=medany -fvisibility=hidden \
        -fno-pic -nostdlib -nostartfiles -no-pie -Wl,--build-id=none,--no-warn-rwx-segments -T "$env_dir/link.ld" \
        -I "$env_dir" -I "$checkout/riscv-test-suite/env" "${defines[@]}" \
        "$src" -o "$elf.tmp"
    if ! "$sail" --inst-limit 20000000 --signature-granularity 8 \
        --test-signature "$sig.tmp" "$elf.tmp" > "$log" 2>&1 \
        || ! grep -qx SUCCESS "$log" || [ ! -s "$sig.tmp" ]; then
        echo "Sail did not complete $source; see $log" >&2
        return 1
    fi
    rm -f "$log"
    mv "$elf.tmp" "$elf"
    mv "$sig.tmp" "$sig"
}

# Any change to the environment or the selection rules rebuilds everything.
inputs=("$env_dir/model_test.h" "$env_dir/link.ld" "$root/tools/arch-test/select-tests.py"
    "$root/tools/arch-test/exclusions.tsv" "$root/scripts/build-arch-tests.sh")
running=0
failed=0
while IFS=$'\t' read -r suite name source march macros; do
    build_one "$suite" "$name" "$source" "$march" "$macros" &
    if [ $((++running)) -ge "$jobs" ]; then
        wait -n || failed=1
        running=$((running - 1))
    fi
done < "$out/manifest.tsv.new"
while [ "$running" -gt 0 ]; do
    wait -n || failed=1
    running=$((running - 1))
done
[ "$failed" = 0 ] || { echo "arch-test build failed" >&2; exit 1; }

mv "$out/manifest.tsv.new" "$out/manifest.tsv"
# Drop outputs for tests that are no longer selected.
comm -23 \
    <(cd "$out" && find . -mindepth 2 \( -name '*.elf' -o -name '*.signature' \) | sed 's#^\./##' | sort) \
    <(awk -F'\t' '{print $1 "/" $2 ".elf"; print $1 "/" $2 ".signature"}' "$out/manifest.tsv" | sort) \
    | while IFS= read -r stale; do rm -f "$out/$stale"; done
cut -f1 "$out/manifest.tsv" | sort | uniq -c
