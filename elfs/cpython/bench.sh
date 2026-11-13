#!/usr/bin/env bash
# CPython benchmark matrix across risky engines. Measure the selected workloads.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
B="$here/../../target/release/examples/cpython_bench"
[ -x "$B" ] || { echo "build: cargo build --release -p risky-runtime --features linux,jit,audit --example cpython_bench"; exit 1; }
ENGINES=("${@:-ref fast jit}")

declare -A W
W[startup]='pass'
W[fib28]='
def fib(n): return n if n<2 else fib(n-1)+fib(n-2)
print(fib(28))'
W[loop_sum2M]='print(sum(range(2000000)))'
W[sort100k]='l=sorted((i*2654435761)%1000000 for i in range(100000)); print(l[0],l[-1])'
W[str_hash]='
h=0
t="the quick brown fox"*10000
for c in t: h=(h*31+ord(c))%1000000007
print(h)'

for name in startup fib28 loop_sum2M sort100k str_hash; do
  for eng in ${ENGINES[@]}; do
    printf '%-12s ' "$name"
    "$B" "$eng" "${W[$name]}" 2>/dev/null | sed 's/^RESULT //'
  done
done
