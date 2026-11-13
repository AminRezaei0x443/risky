#!/usr/bin/env bash
# quickjs-ng MODERN-feature solidity.
# The matrix stressed compute; this one stresses the ng-era JS surface
# (async/await, generators, Proxy, classes, destructuring/spread, Symbol/WeakMap,
# optional chaining/nullish, BigInt64Array) — proving quickjs-ng's modern
# language features run correctly under risky, bit-exact vs qemu-riscv64.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
QJS="$here/qjs"
SHOW="$root/lab/runtime-comparisons/target/release/examples/runtime_showdown"
MEM=268435456
QEMU=qemu-riscv64-static

workloads=(
'async|async function f(x){return x*2;}(async()=>{let a=await Promise.all([f(1),f(2),f(3),f(4)]);console.log(a.reduce((s,v)=>s+v,0));})();'
'generators|function* g(n){for(let i=0;i<n;i++)yield i*i;}let s=0;for(let v of g(2000))s+=v;console.log(s);'
'proxy|let p=new Proxy({},{get:(t,k)=>String(k).length});console.log(p.abc+p.de+p.f);'
'classes|class A{constructor(x){this.x=x;}sq(){return this.x*this.x;}}class B extends A{cube(){return this.sq()*this.x;}}let b=new B(7);console.log(b.sq(),b.cube());'
'destructure|let [a,...r]=[1,2,3,4,5];let {x=10,y}={y:5};let sum=r.reduce((s,v)=>s+v,0);console.log(a,r.length,sum,x,y);'
'symbol_weakmap|let s=Symbol("k");let o={[s]:42};let wm=new WeakMap();let key={};wm.set(key,7);console.log(o[s],wm.get(key),typeof s);'
'optional|let o={a:{b:0}};console.log(o?.a?.b??"none",o?.z?.y??"def",(o?.a?.c)??-1);'
'bigint64|let a=new BigInt64Array(4);for(let i=0;i<4;i++)a[i]=BigInt(i+1)*1000000000000n;let s=0n;for(let i=0;i<4;i++)s+=a[i];console.log(s.toString());'
'iterators|let m=new Map([["a",1],["b",2],["c",3]]);let e=[...m.entries()].map(([k,v])=>k+v).join(",");console.log(e,[...m.keys()].length);'
'tagged_template|function tag(strs,...vals){return strs.join("|")+"#"+vals.reduce((s,v)=>s+v,0);}let x=2,y=3;console.log(tag`a${x}b${y}c`);'
)

pass=0; fail=0
printf "%-16s %-6s %10s  %s\n" workload match instr result
printf -- "-------------------------------------------------------------------\n"
for entry in "${workloads[@]}"; do
  name="${entry%%|*}"; js="${entry#*|}"
  line="$("$SHOW" risky-jit "$QJS" "$MEM" -e "$js" 2>/dev/null | grep '^RESULT')"
  jout="$(printf '%s' "$line" | grep -oP 'out="\K.*(?="$)')"
  instr="$(printf '%s' "$line" | grep -oP 'instr=\K[0-9]+')"
  qout="$(timeout 60 "$QEMU" "$QJS" -e "$js" 2>/dev/null)"
  jout="${jout%$'\n'}"; qout="${qout%$'\n'}"
  if [ -n "$jout" ] && [ "$jout" = "$qout" ]; then
    printf "%-16s %-6s %10s  OK  %s\n" "$name" "yes" "${instr:-?}" "$jout"
    pass=$((pass+1))
  else
    printf "%-16s %-6s %10s  MISMATCH\n" "$name" "NO" "${instr:-?}"
    printf "    risky=[%s]\n    qemu =[%s]\n" "$jout" "$qout"
    fail=$((fail+1))
  fi
done
printf -- "-------------------------------------------------------------------\n"
printf "PASS=%d FAIL=%d\n" "$pass" "$fail"
