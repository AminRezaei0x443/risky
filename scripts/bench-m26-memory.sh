#!/bin/sh
# M26.6 paired memory-check-hoisting matrix.
# Requires the release CPython and lab harnesses built as documented in the
# report. Output is append-only RESULT data suitable for median aggregation.
set -eu

root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
cpbench="$root/target-m26/release/examples/cpython_bench"
lab="$root/lab/cranelift-aot"
baseline="$lab/target-m26/release/baseline"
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
