#!/bin/sh
# Compare unchecked, software-bounds-checked, and guard-page-backed AOT memory
# on real C workloads. The cage is a feasibility ceiling, not production
# fault recovery. Build from the repository root:
# CARGO_TARGET_DIR=lab/cranelift-aot/target-aot cargo build --release --manifest-path lab/cranelift-aot/Cargo.toml --bin aot
# Build the lab workload fixtures separately.
set -eu

root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
lab="$root/lab/cranelift-aot"
aot="$lab/target-aot/release/aot"
pin=${PIN_CPU:-2}
samples=${SAMPLES:-8}

run_one() {
    workload=$1
    sample=$2
    mode=$3
    case "$mode" in
        unchecked) option='' ;;
        guarded) option='--guarded' ;;
        cage) option='--cage' ;;
        *) exit 2 ;;
    esac
    printf 'workload=%s sample=%s mode=%s ' "$workload" "$sample" "$mode"
    # shellcheck disable=SC2086
    taskset -c "$pin" "$aot" "$lab/workloads/$workload.elf" $option
}

for workload in hash matmul; do
    run_one "$workload" 0 unchecked >/dev/null
    run_one "$workload" 0 guarded >/dev/null
    run_one "$workload" 0 cage >/dev/null
done

sample=1
while [ "$sample" -le "$samples" ]; do
    case $((sample % 3)) in
        1) order='unchecked guarded cage' ;;
        2) order='guarded cage unchecked' ;;
        0) order='cage unchecked guarded' ;;
    esac
    for mode in $order; do
        run_one hash "$sample" "$mode"
        run_one matmul "$sample" "$mode"
    done
    sample=$((sample + 1))
done
