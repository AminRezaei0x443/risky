#!/usr/bin/env bash
# Real-runtime workload matrix: MicroPython + QuickJS across risky
# engines and competitors (libriscv-bt; ckb-vm attempted for the
# record — it has no F/D extension and a 4 MiB memory ceiling, so
# hard-float RV64GC runtimes cannot run there).
#
# Usage: elfs/runtimes/showdown.sh [engines...]
#   default engines: risky-fast risky-jit libriscv
#   (risky-ref is slow on the big workloads; opt in explicitly)
#
# Requires: cargo build --release --manifest-path lab/runtime-comparisons/Cargo.toml --example runtime_showdown
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$here/../.."
BIN="$root/lab/runtime-comparisons/target/release/examples/runtime_showdown"
[ -x "$BIN" ] || { echo "build the runtime_showdown example first"; exit 1; }

ENGINES=("${@:-risky-fast}")
[ $# -eq 0 ] && ENGINES=(risky-fast risky-jit libriscv)

MPY="$here/micropython"; MPY_MEM=268435456
QJS="$here/qjs";         QJS_MEM=805306368

run() { # run <engine> <elf> <mem> <label> <args...>
  local eng="$1" elf="$2" mem="$3" label="$4"; shift 4
  printf '%-24s %-11s ' "$label" "$eng"
  "$BIN" "$eng" "$elf" "$mem" "$@" < /dev/null | grep RESULT || echo "RESULT missing"
}

mpy_workloads() {
  local eng="$1"
  run "$eng" "$MPY" "$MPY_MEM" "mpy/fib25"      -c 'def f(n): return n if n<2 else f(n-1)+f(n-2)
print(f(25))'
  run "$eng" "$MPY" "$MPY_MEM" "mpy/loop_sum"   -c 's=0
for i in range(500000): s+=i
print(s)'
  run "$eng" "$MPY" "$MPY_MEM" "mpy/dict_churn" -c 'd={}
for i in range(300000): d[i%1024]=i
print(len(d))'
  run "$eng" "$MPY" "$MPY_MEM" "mpy/sort100k"   -c 'l=[(i*2654435761)%1000000 for i in range(100000)]
l.sort()
print(l[0],l[-1])'
  run "$eng" "$MPY" "$MPY_MEM" "mpy/str_hash"   -c 'h=0
s="the quick brown fox jumps over the lazy dog"*3000
for c in s: h=(h*31+ord(c))%1000000007
print(h)'
}

qjs_workloads() {
  local eng="$1"
  run "$eng" "$QJS" "$QJS_MEM" "qjs/fib30"      -e 'function f(n){return n<2?n:f(n-1)+f(n-2)}; console.log(f(30))'
  run "$eng" "$QJS" "$QJS_MEM" "qjs/loop_sum2m"   -e 'let s=0; for(let i=0;i<2000000;i++) s+=i; console.log(s)'
  run "$eng" "$QJS" "$QJS_MEM" "qjs/obj_churn300k"  -e 'let d={}; for(let i=0;i<300000;i++) d["k"+(i%2048)]=i; console.log(Object.keys(d).length)'
  run "$eng" "$QJS" "$QJS_MEM" "qjs/sort100k"   -e 'let l=[]; for(let i=0;i<100000;i++) l.push((i*2654435761)%1000000); l.sort((a,b)=>a-b); console.log(l[0]+" "+l[99999])'
  run "$eng" "$QJS" "$QJS_MEM" "qjs/str_join"   -e 'let a=[]; for(let i=0;i<200000;i++) a.push("x"+i); console.log(a.join(",").length)'
  run "$eng" "$QJS" "$QJS_MEM" "qjs/float_sqrt" -e 'let s=0; for(let i=1;i<=1000000;i++) s+=Math.sqrt(i); console.log(Math.floor(s))'
}

for eng in "${ENGINES[@]}"; do
  echo "==== engine: $eng ===="
  mpy_workloads "$eng"
  qjs_workloads "$eng"
done
