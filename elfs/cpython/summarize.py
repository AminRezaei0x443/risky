#!/usr/bin/env python3
"""Summarize bench-matrix.sh RESULT lines as a Markdown table."""

from __future__ import annotations

import re
import statistics
import sys
from collections import defaultdict
from pathlib import Path


PAIR = re.compile(r"([a-zA-Z_]+)=([^ ]+)")


def parse(line: str) -> dict[str, str]:
    return dict(PAIR.findall(line))


def median(rows: list[dict[str, str]], key: str) -> float:
    values = [float(row[key]) for row in rows if key in row]
    return statistics.median(values) if values else float("nan")


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: summarize.py RAW_RESULTS")
    groups: dict[tuple[str, str], list[dict[str, str]]] = defaultdict(list)
    for line in Path(sys.argv[1]).read_text().splitlines():
        row = parse(line)
        if "workload" in row and "requested_engine" in row:
            groups[(row["workload"], row["requested_engine"])].append(row)

    print("| workload | engine | n | instr | run median ms | min..max ms | MIPS median | total median ms | run CV |")
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    order = ["startup", "fib28", "loop_sum2M", "sort100k", "str_hash"]
    engines = ["ref", "fast", "jit", "clif", "libriscv-interp", "libriscv-bt"]
    for workload in order:
        for engine in engines:
            rows = groups.get((workload, engine), [])
            if not rows:
                continue
            walls = [float(row["wall_ms"]) for row in rows]
            totals = [
                float(row.get("total_ms", 0))
                or float(row.get("build_ms", 0)) + float(row["wall_ms"])
                for row in rows
            ]
            cv = statistics.stdev(walls) / statistics.mean(walls) * 100 if len(walls) > 1 else 0
            print(
                f"| {workload} | {engine} | {len(rows)} | {int(median(rows, 'instr')):,} "
                f"| {statistics.median(walls):.1f} | {min(walls):.1f}..{max(walls):.1f} "
                f"| {median(rows, 'mips'):.1f} | {statistics.median(totals):.1f} | {cv:.1f}% |"
            )


if __name__ == "__main__":
    main()
