#!/usr/bin/env python3
"""Turn TLC simulation traces of DescriptorLifecycleTrace into the line
format crates/risky-runtime/tests/tla_traces.rs replays.

Each attempted step is one line:

    open <path> <read|write|read,write> <ok|fail> <fd>
    use <fd> <read|write> <ok|fail>
    close <fd> <ok|fail>

and traces are separated by blank lines. Usage: convert.py <trace files...>
"""
import re
import sys

def fields(record):
    return dict(re.findall(r'(\w+) \|-> ("[^"]*"|\{[^}]*\}|[\w]+)', record))

def unquote(v):
    return v.strip('"')

out = []
for path in sorted(sys.argv[1:], key=lambda p: [int(x) if x.isdigit() else x for x in re.split(r"(\d+)", p)]):
    steps = []
    # TLC wraps long values over several lines: join each `/\ step = [...]`
    # with its continuation lines before parsing.
    text = open(path).read()
    for m in re.finditer(r"/\\ step = \[(.*?)\]\s*(?=\n\s*\n|\n/\\|\Z)", text, re.S):
        f = fields(" ".join(m.group(1).split()))
        ok = "ok" if f.get("ok") == "TRUE" else "fail"
        kind = unquote(f["kind"])
        if kind != "init" and "ok" not in f:
            sys.exit(f"{path}: could not parse step {m.group(0)!r}")
        if kind == "open":
            rights = ",".join(sorted(re.findall(r'"(\w+)"', f["rights"])))
            steps.append(f"open {f['path']} {rights} {ok} {f['fd']}")
        elif kind == "use":
            steps.append(f"use {f['fd']} {unquote(f['op'])} {ok}")
        elif kind == "close":
            steps.append(f"close {f['fd']} {ok}")
    if steps:
        out.append("\n".join(steps))
sys.stdout.write("\n\n".join(out) + "\n")
