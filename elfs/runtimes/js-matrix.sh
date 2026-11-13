#!/usr/bin/env bash
# QuickJS solidity matrix.
# Runs a broad set of real-world JS workloads (JSON, regex, strings, typed
# arrays, sort, closures, exceptions, Map/Set, BigInt, Math/FP) as the qjs
# RV64 guest under risky-jit, and validates each result bit-exact against the
# SAME binary under qemu-riscv64 (an independent RV64 emulator). Identical
# output on two independent emulators is strong evidence risky executes qjs
# correctly. Also reports retired instructions and JIT MIPS per workload.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
QJS="$here/qjs"
SHOW="$root/lab/runtime-comparisons/target/release/examples/runtime_showdown"
MEM=805306368
QEMU=qemu-riscv64-static

# name|script  (scripts use double-quotes only — no single quotes)
workloads=(
'json|let s=0;for(let i=0;i<200000;i++){let o={a:i,b:[i,i+1,i+2],c:"x"+(i%97)};let p=JSON.parse(JSON.stringify(o));s=(s+p.a+p.b[2]+p.c.length)>>>0;}console.log(s);'
'regex|let s=0;for(let i=0;i<200000;i++){let str="item"+i+"-value"+(i*7);let m=str.match(/^item(\d+)-value(\d+)$/);if(m)s=(s+(+m[1])+((+m[2])%1000))%1000000007;}console.log(s);'
'string|let s=0;for(let i=0;i<60000;i++){let a=("abc"+i).repeat(3);let j=a.split("c").join("-").toUpperCase();s=(s+j.length)>>>0;}console.log(s);'
'typedarray|let n=4096;let a=new Float64Array(n);for(let i=0;i<n;i++)a[i]=Math.sin(i*0.001);let acc=0;for(let r=0;r<1500;r++){let d=0;for(let i=0;i<n;i++)d+=a[i]*a[(i+r)%n];acc+=d;}console.log(acc.toFixed(4));'
'sort|let n=100000;let a=new Array(n);let x=123456789;for(let i=0;i<n;i++){x=(x*1103515245+12345)>>>0;a[i]=x%1000000;}a.sort((p,q)=>p-q);let s=0;for(let i=0;i<n;i+=997)s=(s+a[i])>>>0;console.log(a[0],a[n-1],s);'
'closures|function mk(k){let c=0;return ()=>(c=(c+k)>>>0);}let fns=[];for(let i=0;i<1000;i++)fns.push(mk(i+1));let s=0;for(let r=0;r<300000;r++){s=(s+fns[r%1000]())>>>0;}console.log(s);'
'exceptions|let s=0;for(let i=0;i<300000;i++){try{if(i%3===0)throw new Error("e"+i);s=(s+1)>>>0;}catch(e){s=(s+e.message.length)>>>0;}}console.log(s);'
'mapset|let m=new Map();let st=new Set();for(let i=0;i<200000;i++){let k=((i*2654435761)>>>0)%50000;m.set(k,(m.get(k)||0)+1);st.add(k%1000);}let s=0;for(let v of m.values())s=(s+v)>>>0;console.log(m.size,st.size,s);'
'bigint|let f=1n;for(let i=1n;i<=3000n;i++)f=f*i%1000000007n;let g=0n;for(let i=0;i<60000;i++){g=(g+BigInt(i)*BigInt(i))%1000000007n;}console.log(f.toString(),g.toString());'
'mathfp|let s=0;for(let i=1;i<2000000;i++){s+=Math.sqrt(i)*0.5+Math.sin(i*0.0001);}console.log(s.toFixed(3));'
)

pass=0; fail=0
printf "%-12s %-6s %12s %10s %8s  %s\n" workload match instr wall_ms MIPS result
printf -- "---------------------------------------------------------------------------\n"
for entry in "${workloads[@]}"; do
  name="${entry%%|*}"; js="${entry#*|}"
  line="$("$SHOW" risky-jit "$QJS" "$MEM" -e "$js" 2>/dev/null | grep '^RESULT')"
  jout="$(printf '%s' "$line" | grep -oP 'out="\K.*(?="$)')"
  instr="$(printf '%s' "$line" | grep -oP 'instr=\K[0-9]+')"
  wall="$(printf '%s' "$line" | grep -oP 'wall_ms=\K[0-9.]+')"
  qout="$(timeout 120 "$QEMU" "$QJS" -e "$js" 2>/dev/null)"
  # trim
  jout="${jout%$'\n'}"; qout="${qout%$'\n'}"
  mips="$(awk -v i="${instr:-0}" -v w="${wall:-0}" 'BEGIN{ if(w>0) printf "%.0f", i/w/1000; else printf "-"}')"
  if [ -n "$jout" ] && [ "$jout" = "$qout" ]; then
    printf "%-12s %-6s %12s %10s %8s  OK  %s\n" "$name" "yes" "${instr:-?}" "${wall:-?}" "$mips" "$jout"
    pass=$((pass+1))
  else
    printf "%-12s %-6s %12s %10s %8s  MISMATCH\n" "$name" "NO" "${instr:-?}" "${wall:-?}" "$mips"
    printf "    risky=[%s]\n    qemu =[%s]\n" "$jout" "$qout"
    fail=$((fail+1))
  fi
done
printf -- "---------------------------------------------------------------------------\n"
printf "PASS=%d FAIL=%d\n" "$pass" "$fail"
