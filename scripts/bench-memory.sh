#!/bin/sh
# Paired memory-check-hoisting matrix for the experimental region compiler.
# Build from the repository root:
# CARGO_TARGET_DIR=target-aot cargo build --release -p risky-runtime --features linux,jit,audit,cranelift --example cpython_bench
# CARGO_TARGET_DIR=lab/cranelift-aot/target-aot cargo build --release --manifest-path lab/cranelift-aot/Cargo.toml --features cranelift --bin baseline
# Build CPython and lab workload fixtures separately. Output is RESULT data.
set -eu

root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
cpbench="$root/target-aot/release/examples/cpython_bench"
lab="$root/lab/cranelift-aot"
baseline="$lab/target-aot/release/baseline"
pin=${PIN_CPU:-2}
samples=${SAMPLES:-8}
python_code='print(sum(range(2000000)))'

run_cpython() {
    sample=$1
    mode=$2
    if [ "$mode" = hoist ]; then
        printf 'workload=cpython_sum2m sample=%s mode=hoist ' "$sample"
        env RISKY_REGION=1 \
            RISKY_REGION_MEM_HOIST=1 \
            RISKY_CLIF_MIN_INSTRS=4294967295 \
            taskset -c "$pin" "$cpbench" jit "$python_code"
    else
        printf 'workload=cpython_sum2m sample=%s mode=plain ' "$sample"
        env RISKY_REGION=1 \
            RISKY_CLIF_MIN_INSTRS=4294967295 \
            taskset -c "$pin" "$cpbench" jit "$python_code"
    fi
}

run_compute() {
    workload=$1
    sample=$2
    mode=$3
    common='RISKY_REGION=1 RISKY_REGION_SAMPLE_THRESHOLD=1 RISKY_REGION_RECORD_ITERS=8 RISKY_REGION_MIN_INSTRS=1 RISKY_CLIF_MIN_INSTRS=4294967295'
    if [ "$mode" = hoist ]; then
        printf 'workload=%s sample=%s mode=hoist ' "$workload" "$sample"
        # shellcheck disable=SC2086
        env $common RISKY_REGION_MEM_HOIST=1 \
            taskset -c "$pin" "$baseline" jit "$lab/workloads/$workload.elf"
    else
        printf 'workload=%s sample=%s mode=plain ' "$workload" "$sample"
        # shellcheck disable=SC2086
        env $common taskset -c "$pin" "$baseline" jit "$lab/workloads/$workload.elf"
    fi
}

# Warm every path outside the sample set.
run_cpython 0 plain >/dev/null
run_cpython 0 hoist >/dev/null
for workload in hash matmul; do
    run_compute "$workload" 0 plain >/dev/null
    run_compute "$workload" 0 hoist >/dev/null
done

sample=1
while [ "$sample" -le "$samples" ]; do
    if [ $((sample % 2)) -eq 1 ]; then
        order='plain hoist'
    else
        order='hoist plain'
    fi
    for mode in $order; do
        run_cpython "$sample" "$mode"
        run_compute hash "$sample" "$mode"
        run_compute matmul "$sample" "$mode"
    done
    sample=$((sample + 1))
done
