#!/usr/bin/env bash
# Repeated CPython matrix: risky ref/fast/jit, JIT+Cranelift, and libriscv's
# interpreter/binary translator. Output is one parseable RESULT line/sample.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
runs="${RUNS:-5}"
build="${BUILD:-1}"

plain_target="${PLAIN_TARGET:-$root/target/cpython-plain}"
clif_target="${CLIF_TARGET:-$root/target/cpython-clif}"
lri_target="${LIBRISCV_INTERP_TARGET:-$root/lab/libriscv-cpython/target-interp}"
lrb_target="${LIBRISCV_BT_TARGET:-$root/lab/libriscv-cpython/target-bt}"
plain="$plain_target/release/examples/cpython_bench"
clif="$clif_target/release/examples/cpython_bench"
lri="$lri_target/release/libriscv-cpython"
lrb="$lrb_target/release/libriscv-cpython"

if [[ "$build" != 0 ]]; then
  CARGO_TARGET_DIR="$plain_target" cargo build --release -p risky-runtime --features linux,jit,audit --example cpython_bench
  CARGO_TARGET_DIR="$clif_target" cargo build --release -p risky-runtime --features linux,jit,audit --example cpython_bench --features cranelift
  CARGO_TARGET_DIR="$lri_target" cargo build --release --manifest-path "$root/lab/libriscv-cpython/Cargo.toml"
  CARGO_TARGET_DIR="$lrb_target" cargo build --release --features binary-translation --manifest-path "$root/lab/libriscv-cpython/Cargo.toml"
fi

for executable in "$plain" "$clif" "$lri" "$lrb" /usr/local/bin/python3.12; do
  test -x "$executable" || { echo "missing executable: $executable" >&2; exit 1; }
done
test -f /usr/local/lib/python312.zip || {
  echo "run $here/prepare-libriscv.sh before the cross-engine matrix" >&2
  exit 1
}

declare -A workload
workload[startup]='pass'
workload[fib28]=$'def fib(n): return n if n<2 else fib(n-1)+fib(n-2)\nprint(fib(28))'
workload[loop_sum2M]='print(sum(range(2000000)))'
workload[sort100k]='l=sorted((i*2654435761)%1000000 for i in range(100000)); print(l[0],l[-1])'
workload[str_hash]=$'h=0\nt="the quick brown fox"*10000\nfor c in t: h=(h*31+ord(c))%1000000007\nprint(h)'
read -r -a modes <<< "${MODES:-ref fast jit clif libriscv-interp libriscv-bt}"
names=(startup fib28 loop_sum2M sort100k str_hash)

run_mode() {
  local mode="$1" code="$2"
  case "$mode" in
    ref|fast|jit)
      RISKY_CPYTHON_SYSTEM_PREFIX=1 RISKY_BENCH_LABEL="$mode" "$plain" "$mode" "$code"
      ;;
    clif)
      RISKY_CPYTHON_SYSTEM_PREFIX=1 RISKY_BENCH_LABEL=clif "$clif" jit "$code"
      ;;
    libriscv-interp)
      LIBRISCV_DISABLE_BRK=1 LIBRISCV_DETERMINISTIC=1 \
        "$lri" /usr/local/bin/python3.12 "$code"
      ;;
    libriscv-bt)
      LIBRISCV_DISABLE_BRK=1 LIBRISCV_DETERMINISTIC=1 \
        "$lrb" /usr/local/bin/python3.12 "$code"
      ;;
  esac
}

# Warm the host page cache and each code path; measured runs still create a
# fresh machine/runtime process and therefore include guest startup + JIT.
for mode in "${modes[@]}"; do
  run_mode "$mode" 'pass' >/dev/null 2>&1
done

for name in "${names[@]}"; do
  for ((sample=1; sample<=runs; sample++)); do
    for mode in "${modes[@]}"; do
      result="$(run_mode "$mode" "${workload[$name]}" 2>/dev/null | grep '^RESULT ' | tail -1)"
      printf 'workload=%s sample=%d requested_engine=%s %s\n' \
        "$name" "$sample" "$mode" "$result"
    done
  done
done
