#!/usr/bin/env python3
"""Prepare the Sail RISC-V model's Isla IR for generating specifications.

1. Record `execute`'s result. The model's `isla_footprint_no_init` calls `execute` and discards its
`ExecutionResult`, so a trace does not say whether the instruction retired
or trapped. This adds a register `zisla_result` and assigns the result to
it, so every trace ends with `(write-reg |isla_result| ...)`. IR `goto`
targets are statement indices within a function, so later targets are
renumbered.

2. Give `shift_right_arith` a fixed-width body. The model defines
   `shift_right_arith(v, s) = sign_extend(v, length(v) + s)[length(v) - 1 + s .. s]`,
   whose intermediate width depends on the shift amount, which Isla cannot
   execute symbolically. For `0 <= s < length(v)`, which is every shift
   RISC-V performs (the amount is masked to 5 or 6 bits), this equals an
   arithmetic right shift by `s`, Isla's `arith_shiftr` primitive. This
   rewrite is trusted; it is the only change to the model's semantics.

Usage: patch_ir.py <in.ir> <out.ir>
"""
import re
import sys

src, dst = sys.argv[1], sys.argv[2]
lines = open(src).read().split("\n")

out, i = [], 0
patched = False
shift_patched = False
while i < len(lines):
    line = lines[i]
    out.append(line)
    if line.startswith("register znextPC : "):
        out.append("register zisla_result : %union zExecutionResult")
    if line.startswith("val zshiftr = "):
        out.append("")
        out.append('val zarith_shiftr = "arith_shiftr" : (%bv, %i) ->  %bv')
    if line.startswith("fn zshift_right_arith("):
        while lines[i + 1] != "}":
            i += 1
        out.append("  return = zarith_shiftr(zvalue, zshift);")
        out.append("  end;")
        out.append("}")
        i += 2
        shift_patched = True
        continue
    if line.startswith("fn zisla_footprint_no_init("):
        body = []
        i += 1
        while lines[i] != "}":
            body.append(lines[i])
            i += 1
        call = next(k for k, s in enumerate(body) if re.search(r"= zexecute\(", s))
        var = body[call].split("=")[0].strip()
        renumber = lambda m: "goto %d" % (int(m.group(1)) + (1 if int(m.group(1)) > call else 0))
        body = [re.sub(r"goto (\d+)", renumber, s) for s in body]
        body.insert(call + 1, "  zisla_result = %s;" % var)
        out.extend(body)
        out.append("}")
        patched = True
    i += 1
assert patched, "isla_footprint_no_init not found"
assert shift_patched, "shift_right_arith not found"
open(dst, "w").write("\n".join(out))
