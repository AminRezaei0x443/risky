#!/usr/bin/env python3
"""Aggregate AOT-vs-risky RESULT lines into median MIPS / run_ms per
(workload, backend). Usage: summarize.py <data.txt>"""
import sys, re, statistics as st
from collections import defaultdict

rows = defaultdict(lambda: defaultdict(list))
kv = re.compile(r"(\w+)=(\S+)")
for line in open(sys.argv[1]):
    if "RESULT" not in line:
        continue
    d = dict(kv.findall(line))
    b = d["backend"]
    if b == "jit" and "compile_ms" in d:
        b = "jit(aot)"  # AOT jit backend, vs risky's per-block jit
    key = (d.get("workload", "?"), b)
    rows[key]["mips"].append(float(d["mips"]))
    rows[key]["run_ms"].append(float(d["run_ms"]))
    if "codegen_ms" in d:
        rows[key]["codegen_ms"].append(float(d["codegen_ms"]))
        rows[key]["obj_bytes"].append(int(d["obj_bytes"]))
        rows[key]["link_ms"].append(float(d["link_ms"]))
    if "compile_ms" in d:
        rows[key]["compile_ms"].append(float(d["compile_ms"]))

order = ["ref", "fast", "jit", "jit(aot)", "object"]
def bk(b):
    return {"jit": "jit", "object": "object"}.get(b, b)

for wl in ("mix", "memsum"):
    print(f"\n## {wl}")
    # find risky jit median for speedup baseline
    rjit = st.median(rows[(wl, "jit")]["mips"]) if (wl, "jit") in rows else None
    # note: backend 'jit' from baseline AND aot both print backend=jit? No:
    # aot prints backend=jit, baseline prints backend=jit too. Disambiguate
    # by presence of compile_ms (aot) vs ok (baseline) — handled below.
    for (w, b), m in sorted(rows.items()):
        if w != wl:
            continue
        med_mips = st.median(m["mips"])
        med_run = st.median(m["run_ms"])
        extra = ""
        if "codegen_ms" in m:
            extra = f" codegen_ms={st.median(m['codegen_ms']):.2f} obj_bytes={int(st.median(m['obj_bytes']))} link_ms={st.median(m['link_ms']):.1f}"
        if "compile_ms" in m:
            extra = f" compile_ms={st.median(m['compile_ms']):.2f}"
        print(f"  {b:8} run_ms={med_run:8.1f} mips={med_mips:8.1f} n={len(m['mips'])}{extra}")
