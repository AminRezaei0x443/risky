#!/usr/bin/env bash
# Compare Risky's Linux system calls with a real RV64 Linux kernel.
#
# Builds tools/linux-diff/probe.c, boots it as PID 1 of a pinned Debian RV64
# kernel under qemu-system-riscv64, saves its output, and runs
# crates/risky-runtime/tests/linux_diff.rs, which runs the probe under Risky
# and compares the two (see tools/linux-diff/deviations.tsv).
#
# Needs riscv64-linux-gnu-gcc (or $RISCV_PREFIX), python3, dpkg-deb, and
# qemu-system-riscv64 (or $QEMU; $QEMU_DATA is passed as -L for firmware).
# The kernel package is cached in .local/linux-diff.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work="$root/.local/linux-diff"
mkdir -p "$work"
cd "$root"

kernel_version=6.12.117+deb13-riscv64
deb=linux-image-${kernel_version}_6.12.117-1_riscv64.deb
deb_sha256=f5d9424b6f6a4518197202effc7e8eeaa90f8d73466c2dba2470f6ea7fb4f55c
deb_urls=(
    "https://deb.debian.org/debian/pool/main/l/linux/$deb"
    # Permanent copy, by SHA-1, once the pool has moved on.
    "https://snapshot.debian.org/file/0c9e0f657976facb252d9ba9ba6244cd20cfa014"
)
kernel="$work/vmlinux-$kernel_version"
if [ ! -f "$kernel" ]; then
    for url in "${deb_urls[@]}"; do
        curl --fail --location --retry 3 -o "$work/$deb.tmp" "$url" && break || true
    done
    echo "$deb_sha256  $work/$deb.tmp" | sha256sum --check --quiet
    dpkg-deb --fsys-tarfile "$work/$deb.tmp" | tar -x -O "./boot/vmlinux-$kernel_version" > "$kernel.tmp"
    mv "$kernel.tmp" "$kernel"
    rm "$work/$deb.tmp"
fi

cc=${RISCV_PREFIX:-riscv64-linux-gnu-}gcc
# No libc and no startup code: --no-relax keeps the linker from making
# accesses relative to gp, which nothing initializes.
"$cc" -static -nostdlib -ffreestanding -fno-stack-protector -fno-builtin -O1 \
    -march=rv64gc -mabi=lp64d -Wall -Werror -Wl,--no-relax \
    tools/linux-diff/probe.c -o "$work/probe"
python3 tools/linux-diff/initramfs.py "$work/probe" "$work/initrd.cpio"

qemu=${QEMU:-qemu-system-riscv64}
data_args=()
[ -n "${QEMU_DATA:-}" ] && data_args=(-L "$QEMU_DATA")
timeout 300 "$qemu" "${data_args[@]}" -M virt -m 256M -nographic -no-reboot \
    -bios default -kernel "$kernel" -initrd "$work/initrd.cpio" \
    -append "console=ttyS0 quiet loglevel=0 panic=-1" \
    > "$work/linux.raw" 2>&1 || true
tr -d '\r' < "$work/linux.raw" | grep -a '@@ ' | sed 's/.*@@ /@@ /' > "$work/linux.out"
if ! grep -q '^@@ done ' "$work/linux.out"; then
    echo "the probe did not finish under Linux; console output:" >&2
    tail -40 "$work/linux.raw" >&2
    exit 1
fi
echo "Linux: $(wc -l < "$work/linux.out") cases"

RISKY_LINUX_DIFF_PROBE="$work/probe" RISKY_LINUX_DIFF_EXPECTED="$work/linux.out" \
RISKY_LINUX_DIFF_OUTPUT="$work/risky.out" RISKY_REQUIRE_LINUX_DIFF=1 \
    cargo test --locked -p risky-runtime --features linux --test linux_diff -- --nocapture
