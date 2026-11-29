#!/usr/bin/env python3
"""Emit a deterministic, syscall-free RV64 integer program and signature."""
import random

rng = random.Random(0x52495343)
operations = ("add", "sub", "xor", "and", "or", "slt", "sltu", "sll", "srl", "sra",
              "addw", "subw", "sllw", "srlw", "sraw", "mul", "div", "divu", "rem", "remu")
boundaries = [(0, 0), (1 << 63, (1 << 64) - 1), ((1 << 64) - 1, 63)]
pairs = boundaries + [(rng.getrandbits(64), rng.getrandbits(64)) for _ in range(5)]
print(".text\n.globl _start\n_start:\n.option norvc\nla t0, begin_signature")
for op in operations:
    for lhs, rhs in pairs:
        print(f"li t1, {lhs:#x}\nli t2, {rhs:#x}\n{op} t3, t1, t2")
        print("sd t3, 0(t0)\naddi t0, t0, 8")
print("la t0, tohost\nli t1, 1\nsd t1, 0(t0)\n1: j 1b")
print('.data\n.balign 8\n.globl tohost, fromhost, begin_signature, end_signature')
print("tohost: .dword 0\nfromhost: .dword 0\nbegin_signature:")
print(f".zero {8 * len(operations) * len(pairs)}\nend_signature:")
