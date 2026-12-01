#!/usr/bin/env python3
"""Generate Rust specifications of RISC-V instructions from the Sail model.

For each instruction form in INSTRUCTIONS, run Isla's `isla-footprint` on
the (patched) Sail RISC-V model with the immediate fields symbolic and the
register fields concrete, parse every trace, and translate it into a Rust
function over 128-bit bit-vectors. A trace function returns `None` when its
path condition fails, and otherwise the trace's effects: register writes,
`nextPC`, memory reads and writes, and the `ExecutionResult`.

The output, crates/risky-sail-equiv/src/generated.rs, is compared with
Risky's interpreter by the harnesses in that crate: under Kani for all
values of the symbolic fields and registers, and on random inputs under
`cargo test`.

Usage: gen.py --isla <isla-footprint> --model <model.ir> --config <isla.toml>
              --out <generated.rs> [--cache <dir>] [--only <name>]
"""
import argparse
import hashlib
import os
import re
import subprocess
import sys

# ---------------------------------------------------------------------------
# Instruction forms.
#
# Each entry: (name, isla partial template with {rd},{rs1},{rs2} placeholders
# for 5-bit register fields, length in bytes, kind). Kind selects the
# harness's assumptions: "alu", "load:<bytes>", "store:<bytes>", "amo:<bytes>",
# "branch", "jump", "system".
# ---------------------------------------------------------------------------

R = "{rs2} {rs1}"
INSTRUCTIONS = [
    # RV64I
    ("lui", "imm:20 {rd} 0110111", 4, "alu"),
    ("auipc", "imm:20 {rd} 0010111", 4, "alu"),
    ("jal", "imm:20 {rd} 1101111", 4, "jump"),
    ("jalr", "imm:12 {rs1} 000 {rd} 1100111", 4, "jump"),
    ("beq", "hi:7 {rs2} {rs1} 000 lo:5 1100011", 4, "branch"),
    ("bne", "hi:7 {rs2} {rs1} 001 lo:5 1100011", 4, "branch"),
    ("blt", "hi:7 {rs2} {rs1} 100 lo:5 1100011", 4, "branch"),
    ("bge", "hi:7 {rs2} {rs1} 101 lo:5 1100011", 4, "branch"),
    ("bltu", "hi:7 {rs2} {rs1} 110 lo:5 1100011", 4, "branch"),
    ("bgeu", "hi:7 {rs2} {rs1} 111 lo:5 1100011", 4, "branch"),
    ("lb", "imm:12 {rs1} 000 {rd} 0000011", 4, "load:1"),
    ("lh", "imm:12 {rs1} 001 {rd} 0000011", 4, "load:2"),
    ("lw", "imm:12 {rs1} 010 {rd} 0000011", 4, "load:4"),
    ("ld", "imm:12 {rs1} 011 {rd} 0000011", 4, "load:8"),
    ("lbu", "imm:12 {rs1} 100 {rd} 0000011", 4, "load:1"),
    ("lhu", "imm:12 {rs1} 101 {rd} 0000011", 4, "load:2"),
    ("lwu", "imm:12 {rs1} 110 {rd} 0000011", 4, "load:4"),
    ("sb", "hi:7 {rs2} {rs1} 000 lo:5 0100011", 4, "store:1"),
    ("sh", "hi:7 {rs2} {rs1} 001 lo:5 0100011", 4, "store:2"),
    ("sw", "hi:7 {rs2} {rs1} 010 lo:5 0100011", 4, "store:4"),
    ("sd", "hi:7 {rs2} {rs1} 011 lo:5 0100011", 4, "store:8"),
    ("addi", "imm:12 {rs1} 000 {rd} 0010011", 4, "alu"),
    ("slti", "imm:12 {rs1} 010 {rd} 0010011", 4, "alu"),
    ("sltiu", "imm:12 {rs1} 011 {rd} 0010011", 4, "alu"),
    ("xori", "imm:12 {rs1} 100 {rd} 0010011", 4, "alu"),
    ("ori", "imm:12 {rs1} 110 {rd} 0010011", 4, "alu"),
    ("andi", "imm:12 {rs1} 111 {rd} 0010011", 4, "alu"),
    ("slli", "000000 sh:6 {rs1} 001 {rd} 0010011", 4, "alu"),
    ("srli", "000000 sh:6 {rs1} 101 {rd} 0010011", 4, "alu"),
    ("srai", "010000 sh:6 {rs1} 101 {rd} 0010011", 4, "alu"),
    ("add", "0000000 " + R + " 000 {rd} 0110011", 4, "alu"),
    ("sub", "0100000 " + R + " 000 {rd} 0110011", 4, "alu"),
    ("sll", "0000000 " + R + " 001 {rd} 0110011", 4, "alu"),
    ("slt", "0000000 " + R + " 010 {rd} 0110011", 4, "alu"),
    ("sltu", "0000000 " + R + " 011 {rd} 0110011", 4, "alu"),
    ("xor", "0000000 " + R + " 100 {rd} 0110011", 4, "alu"),
    ("srl", "0000000 " + R + " 101 {rd} 0110011", 4, "alu"),
    ("sra", "0100000 " + R + " 101 {rd} 0110011", 4, "alu"),
    ("or", "0000000 " + R + " 110 {rd} 0110011", 4, "alu"),
    ("and", "0000000 " + R + " 111 {rd} 0110011", 4, "alu"),
    ("addiw", "imm:12 {rs1} 000 {rd} 0011011", 4, "alu"),
    ("slliw", "0000000 sh:5 {rs1} 001 {rd} 0011011", 4, "alu"),
    ("srliw", "0000000 sh:5 {rs1} 101 {rd} 0011011", 4, "alu"),
    ("sraiw", "0100000 sh:5 {rs1} 101 {rd} 0011011", 4, "alu"),
    ("addw", "0000000 " + R + " 000 {rd} 0111011", 4, "alu"),
    ("subw", "0100000 " + R + " 000 {rd} 0111011", 4, "alu"),
    ("sllw", "0000000 " + R + " 001 {rd} 0111011", 4, "alu"),
    ("srlw", "0000000 " + R + " 101 {rd} 0111011", 4, "alu"),
    ("sraw", "0100000 " + R + " 101 {rd} 0111011", 4, "alu"),
    ("ecall", "000000000000 00000 000 00000 1110011", 4, "system"),
    ("ebreak", "000000000001 00000 000 00000 1110011", 4, "system"),
    # FENCE with every `pred` (and `succ` = rw), and every `succ` (and `pred`
    # = rw). Both fields symbolic at once give 28 paths, a proof that needs
    # more memory than a CI runner has.
    ("fence_pred", "0000 pred:4 0011 00000 000 00000 0001111", 4, "alu"),
    ("fence_succ", "0000 0011 succ:4 00000 000 00000 0001111", 4, "alu"),
    ("fence.tso", "1000 0011 0011 00000 000 00000 0001111", 4, "alu"),
    ("fence.i", "000000000000 00000 001 00000 0001111", 4, "alu"),
    # M
    ("mul", "0000001 " + R + " 000 {rd} 0110011", 4, "alu"),
    ("mulh", "0000001 " + R + " 001 {rd} 0110011", 4, "alu"),
    ("mulhsu", "0000001 " + R + " 010 {rd} 0110011", 4, "alu"),
    ("mulhu", "0000001 " + R + " 011 {rd} 0110011", 4, "alu"),
    ("div", "0000001 " + R + " 100 {rd} 0110011", 4, "alu"),
    ("divu", "0000001 " + R + " 101 {rd} 0110011", 4, "alu"),
    ("rem", "0000001 " + R + " 110 {rd} 0110011", 4, "alu"),
    ("remu", "0000001 " + R + " 111 {rd} 0110011", 4, "alu"),
    ("mulw", "0000001 " + R + " 000 {rd} 0111011", 4, "alu"),
    ("divw", "0000001 " + R + " 100 {rd} 0111011", 4, "alu"),
    ("divuw", "0000001 " + R + " 101 {rd} 0111011", 4, "alu"),
    ("remw", "0000001 " + R + " 110 {rd} 0111011", 4, "alu"),
    ("remuw", "0000001 " + R + " 111 {rd} 0111011", 4, "alu"),
]

for op, f5 in [("swap", "00001"), ("add", "00000"), ("xor", "00100"), ("and", "01100"),
               ("or", "01000"), ("min", "10000"), ("max", "10100"), ("minu", "11000"), ("maxu", "11100")]:
    for w, f3, n in [("w", "010", 4), ("d", "011", 8)]:
        # aq/rl are symbolic in the main register pattern; the other
        # patterns fix them to 0 (see PATTERNS), which keeps the trace count
        # down. They only add barriers, which a single hart ignores.
        INSTRUCTIONS.append((f"amo{op}.{w}", f"{f5} {{aqrl}} " + R + f" {f3} {{rd}} 0101111", 4, f"amo:{n}"))

# Register patterns: distinct registers, rd = x0, and full aliasing.
PATTERNS = [
    ("", {"rd": 1, "rs1": 2, "rs2": 3, "aqrl": "aq:1 rl:1"}),
    ("_rd0", {"rd": 0, "rs1": 2, "rs2": 3, "aqrl": "0 0"}),
    ("_alias", {"rd": 5, "rs1": 5, "rs2": 5, "aqrl": "0 0"}),
]

# Compressed forms (16-bit). Register fields are spelled out in each template.
COMPRESSED = [
    ("c.addi4spn", "000 nz:8 001 00", 2, "alu"),
    ("c.lw", "010 a:3 010 b:2 011 00", 2, "load:4"),
    ("c.ld", "011 a:3 010 b:2 011 00", 2, "load:8"),
    ("c.sw", "110 a:3 010 b:2 011 00", 2, "store:4"),
    ("c.sd", "111 a:3 010 b:2 011 00", 2, "store:8"),
    ("c.addi", "000 a:1 00101 b:5 01", 2, "alu"),
    ("c.addiw", "001 a:1 00101 b:5 01", 2, "alu"),
    ("c.li", "010 a:1 00101 b:5 01", 2, "alu"),
    ("c.addi16sp", "011 a:1 00010 b:5 01", 2, "alu"),
    ("c.lui", "011 a:1 00101 b:5 01", 2, "alu"),
    ("c.srli", "100 a:1 00 010 b:5 01", 2, "alu"),
    ("c.srai", "100 a:1 01 010 b:5 01", 2, "alu"),
    ("c.andi", "100 a:1 10 010 b:5 01", 2, "alu"),
    ("c.sub", "100 0 11 010 00 011 01", 2, "alu"),
    ("c.xor", "100 0 11 010 01 011 01", 2, "alu"),
    ("c.or", "100 0 11 010 10 011 01", 2, "alu"),
    ("c.and", "100 0 11 010 11 011 01", 2, "alu"),
    ("c.subw", "100 1 11 010 00 011 01", 2, "alu"),
    ("c.addw", "100 1 11 010 01 011 01", 2, "alu"),
    ("c.j", "101 imm:11 01", 2, "jump"),
    ("c.beqz", "110 a:3 010 b:5 01", 2, "branch"),
    ("c.bnez", "111 a:3 010 b:5 01", 2, "branch"),
    ("c.slli", "000 a:1 00101 b:5 10", 2, "alu"),
    ("c.lwsp", "010 a:1 00101 b:5 10", 2, "load:4"),
    ("c.ldsp", "011 a:1 00101 b:5 10", 2, "load:8"),
    ("c.jr", "100 0 00101 00000 10", 2, "jump"),
    ("c.mv", "100 0 00101 00110 10", 2, "alu"),
    ("c.ebreak", "100 1 00000 00000 10", 2, "system"),
    ("c.jalr", "100 1 00101 00000 10", 2, "jump"),
    ("c.add", "100 1 00101 00110 10", 2, "alu"),
    ("c.swsp", "110 a:6 00110 10", 2, "store:4"),
    ("c.sdsp", "111 a:6 00110 10", 2, "store:8"),
]

MODELED_X = {f"x{i}" for i in range(1, 32)}

# Multiplications and divisions whose proofs need the high half of a
# product or a quotient, which Kani proves for bounded operands (see
# `Form::bounded`): the operand width.
BOUNDED = {
    "mulh": 64, "mulhsu": 64, "mulhu": 64, "div": 64, "divu": 64, "rem": 64, "remu": 64,
    "divw": 32, "divuw": 32, "remw": 32, "remuw": 32,
}

# Sail `ExceptionType` constructors and the `spec::Exception` variants.
EXCEPTIONS = {
    "E_Load_Addr_Align": "LoadAddrAlign",
    "E_SAMO_Addr_Align": "SamoAddrAlign",
    "E_Load_Access_Fault": "LoadAccessFault",
    "E_SAMO_Access_Fault": "SamoAccessFault",
    "E_Breakpoint": "Breakpoint",
}

# ---------------------------------------------------------------------------
# S-expressions
# ---------------------------------------------------------------------------

TOKEN = re.compile(r'\s*(?:(;[^\n]*)|(\()|(\))|(\|[^|]*\|)|("(?:[^"\\]|\\.)*")|([^\s()|";]+))')


def parse_sexps(text):
    stack, out = [[]], None
    for m in TOKEN.finditer(text):
        comment, lp, rp, quoted, string, atom = m.groups()
        if comment:
            continue
        if lp:
            stack.append([])
        elif rp:
            done = stack.pop()
            stack[-1].append(done)
        elif quoted:
            stack[-1].append(quoted[1:-1])
        elif string:
            stack[-1].append(string)
        elif atom:
            stack[-1].append(atom)
    return stack[0]


# ---------------------------------------------------------------------------
# Translation of one trace
# ---------------------------------------------------------------------------


class Unsupported(Exception):
    pass


def mask(w):
    return f"0x{(1 << w) - 1:x}" if w < 128 else "u128::MAX"


class Trace:
    def __init__(self, segments, field_index, length):
        self.segments = segments  # var -> (name, width)
        self.field_index = field_index  # name -> index in the form's fields
        self.length = length
        self.width = {}  # var -> int width or "bool"
        self.lines = []
        self.bound = {}  # var -> Rust expression
        self.modeled_reads = set()
        # Known bits of bit-vector variables, (mask, value), and known values
        # of boolean variables, for folding decode conditions.
        self.kb = {}
        # Signed-width bounds of variables: the value is the sign extension
        # of its low `sb` bits.
        self.sb = {}

    def ty_width(self, ty):
        if ty == "Bool":
            return "bool"
        if isinstance(ty, list) and ty[0] == "_" and ty[1] == "BitVec":
            return int(ty[2])
        raise Unsupported(f"type {ty}")

    # --- expressions -> (rust code, width) ---
    def expr(self, e):
        if isinstance(e, str):
            if e in ("true", "false"):
                return e, "bool"
            if e.startswith("#x"):
                w = 4 * (len(e) - 2)
                if w > 128:
                    v = int(e[2:], 16)
                    if v >> 128 not in (0, (1 << (w - 128)) - 1):
                        raise Unsupported("literal wider than 128 bits")
                    w = 129
                    return f"0x{v & ((1 << 128) - 1):x}u128", 128
                return f"0x{int(e[2:], 16):x}u128", w
            if e.startswith("#b"):
                return f"0x{int(e[2:], 2):x}u128", len(e) - 2
            if re.fullmatch(r"v\d+", e):
                if e not in self.width:
                    raise Unsupported(f"unknown variable {e}")
                return e, self.width[e]
            raise Unsupported(f"atom {e}")
        head = e[0]
        if isinstance(head, list):
            # indexed operators: ((_ extract i j) x), ((_ zero_extend n) x), ...
            if head[0] == "_" and head[1] == "extract":
                i, j = int(head[2]), int(head[3])
                x, w = self.expr(e[1])
                return f"(({x} >> {j}) & {mask(i - j + 1)})", i - j + 1
            if head[0] == "_" and head[1] == "zero_extend":
                x, w = self.expr(e[1])
                nw = w + int(head[2])
                if nw > 128:
                    raise Unsupported("zero_extend beyond 128 bits")
                return x, nw
            if head[0] == "_" and head[1] == "sign_extend":
                x, w = self.expr(e[1])
                nw = w + int(head[2])
                if nw > 128:
                    raise Unsupported("sign_extend beyond 128 bits")
                return f"sext({x}, {w}, {nw})", nw
            raise Unsupported(f"operator {head}")
        args = [self.expr(a) for a in e[1:]]
        ws = [w for _, w in args]
        xs = [x for x, _ in args]

        def bv(op):
            w = ws[0]
            return f"(({xs[0]}).{op}({xs[1]}) & {mask(w)})", w

        if head == "bvadd":
            w = ws[0]
            acc = xs[0]
            for x in xs[1:]:
                acc = f"({acc}).wrapping_add({x})"
            return f"({acc} & {mask(w)})", w
        if head == "bvsub":
            return bv("wrapping_sub")
        if head == "bvmul":
            return bv("wrapping_mul")
        if head == "bvand":
            return "(" + " & ".join(xs) + ")", ws[0]
        if head == "bvor":
            return "(" + " | ".join(xs) + ")", ws[0]
        if head == "bvxor":
            return "(" + " ^ ".join(xs) + ")", ws[0]
        if head == "bvnot":
            return f"(!{xs[0]} & {mask(ws[0])})", ws[0]
        if head == "bvneg":
            return f"((0u128).wrapping_sub({xs[0]}) & {mask(ws[0])})", ws[0]
        if head in ("bvurem", "bvsrem", "bvudiv") and isinstance(e[2], str) and e[2][:2] in ("#x", "#b"):
            c = int(e[2][2:], 16 if e[2][1] == "x" else 2)
            if c > 0 and c & (c - 1) == 0:
                k = c.bit_length() - 1
                # Division by a constant power of two, as bit operations (a
                # 128-bit divider is expensive for Kani).
                if head == "bvurem":
                    return f"({xs[0]} & 0x{c - 1:x})", ws[0]
                if head == "bvudiv":
                    return f"({xs[0]} >> {k})", ws[0]
                return f"srem_pow2({xs[0]}, {k}, {ws[0]})", ws[0]
        if head in ("bvudiv", "bvurem", "bvsdiv", "bvsrem", "bvsmod") and ws[0] > 32:
            # Sail divides integers, which Isla represents as 128-bit
            # bit-vectors, while Risky divides 64-bit registers. When both
            # operands fit in 64 bits, use helpers that divide at 64 bits
            # (exactly equal to the wide operation, see spec.rs), so the two
            # sides use the same divider: proving two different dividers
            # equal is very slow for Kani.
            w = ws[0]
            ub = max(self.ubound(e[1], w), self.ubound(e[2], w))
            sb = max(self.sbound(e[1], w), self.sbound(e[2], w))
            for n in (n for n in (32, 64) if n < w):
                if ub <= n:
                    # Non-negative operands: signed and unsigned agree, and
                    # bvsmod is bvsrem.
                    fn = "udiv" if head in ("bvudiv", "bvsdiv") else "urem"
                    return f"{fn}_u{n}({xs[0]}, {xs[1]}, {w})", w
                if sb <= n and head in ("bvsdiv", "bvsrem"):
                    return f"{head[2:]}_i{n}({xs[0]}, {xs[1]}, {w})", w
        if head in ("bvshl", "bvlshr", "bvashr", "bvudiv", "bvurem", "bvsdiv", "bvsrem", "bvsmod"):
            fn = head[2:]
            return f"{fn}({xs[0]}, {xs[1]}, {ws[0]})", ws[0]
        if head == "concat":
            w = sum(ws)
            if w > 128:
                raise Unsupported("concat beyond 128 bits")
            acc, aw = xs[0], ws[0]
            for x, xw in zip(xs[1:], ws[1:]):
                acc = f"(({acc} << {xw}) | {x})"
                aw += xw
            return acc, w
        if head in ("bvult", "bvule", "bvugt", "bvuge"):
            op = {"bvult": "<", "bvule": "<=", "bvugt": ">", "bvuge": ">="}[head]
            return f"({xs[0]} {op} {xs[1]})", "bool"
        if head in ("bvslt", "bvsle", "bvsgt", "bvsge"):
            op = {"bvslt": "<", "bvsle": "<=", "bvsgt": ">", "bvsge": ">="}[head]
            return f"(signed({xs[0]}, {ws[0]}) {op} signed({xs[1]}, {ws[1]}))", "bool"
        if head == "=":
            return "(" + " && ".join(f"({xs[0]} == {x})" for x in xs[1:]) + ")", "bool"
        if head == "distinct":
            return f"({xs[0]} != {xs[1]})", "bool"
        if head == "not":
            return f"(!{xs[0]})", "bool"
        if head == "and":
            return "(" + " && ".join(xs) + ")", "bool"
        if head == "or":
            return "(" + " || ".join(xs) + ")", "bool"
        if head == "xor":
            return f"({xs[0]} ^ {xs[1]})", "bool"
        if head == "=>":
            return f"(!{xs[0]} || {xs[1]})", "bool"
        if head == "ite":
            return f"(if {xs[0]} {{ {xs[1]} }} else {{ {xs[2]} }})", ws[1]
        raise Unsupported(f"operator {head}")

    def ubound(self, e, w):
        """Bits needed for `e` as an unsigned value: its bits above that are
        known to be zero."""
        m, v = self.known_bv(e, w)
        zero = m & ~v & ((1 << w) - 1)
        return (((1 << w) - 1) & ~zero).bit_length()

    def sbound(self, e, w):
        """`k` such that `e` is the sign extension of its low `k` bits."""
        if isinstance(e, str):
            return self.sb.get(e, w)
        head = e[0]
        if isinstance(head, list) and head[0] == "_" and head[1] == "sign_extend":
            _, xw = self.expr(e[1])
            return min(xw, self.sbound(e[1], xw))
        # A non-negative value below 2^k is the sign extension of k + 1 bits.
        return min(w, self.ubound(e, w) + 1)

    def known(self, e):
        """What is known about `e` regardless of the symbolic inputs: for a
        bit-vector, `(mask, value)` with the known bits set in `mask`; for a
        boolean, `True`, `False`, or `None`."""
        _, w = self.expr(e)
        if w == "bool":
            return self.known_bool(e)
        return self.known_bv(e, w)

    def known_bv(self, e, w):
        full = (1 << w) - 1
        if isinstance(e, str):
            if e.startswith("#x") or e.startswith("#b"):
                v = int(e[2:], 16 if e[1] == "x" else 2) & full
                return full, v
            return self.kb.get(e, (0, 0))
        head = e[0]
        if isinstance(head, list) and head[0] == "_":
            _, xw = self.expr(e[1])
            m, v = self.known_bv(e[1], xw)
            if head[1] == "extract":
                i, j = int(head[2]), int(head[3])
                k = (1 << (i - j + 1)) - 1
                return (m >> j) & k, (v >> j) & k
            if head[1] == "zero_extend":
                n = int(head[2])
                return m | (((1 << n) - 1) << xw), v
            if head[1] == "sign_extend":
                n = int(head[2])
                top = 1 << (xw - 1)
                if m & top:
                    ext = ((1 << n) - 1) << xw
                    return m | ext, v | (ext if v & top else 0)
                return m, v
            return 0, 0
        subs = []
        for a in e[1:]:
            _, aw = self.expr(a)
            subs.append(self.known_bv(a, aw) if aw != "bool" else None)
        if head == "concat":
            m, v = 0, 0
            for a, kb in zip(e[1:], subs):
                _, aw = self.expr(a)
                m, v = (m << aw) | kb[0], (v << aw) | kb[1]
            return m, v
        if head == "bvand":
            one, zero = full, 0
            for (m, v) in subs:
                one &= m & v
                zero |= m & ~v
            return (one | zero) & full, one
        if head == "bvor":
            one, zero = 0, full
            for (m, v) in subs:
                one |= m & v
                zero &= m & ~v
            return (one | zero) & full, one
        if head == "bvxor" and len(subs) == 2:
            (ma, va), (mb, vb) = subs
            return ma & mb, (va ^ vb) & ma & mb
        if head == "bvnot":
            m, v = subs[0]
            return m, ~v & m
        if head == "ite":
            c = self.known_bool(e[1])
            _, aw = self.expr(e[2])
            a, b = self.known_bv(e[2], aw), self.known_bv(e[3], aw)
            if c is True:
                return a
            if c is False:
                return b
            m = a[0] & b[0] & ~(a[1] ^ b[1])
            return m, a[1] & m
        return 0, 0

    def known_bool(self, e):
        if isinstance(e, str):
            if e == "true":
                return True
            if e == "false":
                return False
            return self.kb.get(e)
        head = e[0]
        if head == "not":
            k = self.known_bool(e[1])
            return None if k is None else not k
        if head == "and":
            ks = [self.known_bool(a) for a in e[1:]]
            if False in ks:
                return False
            return True if all(k is True for k in ks) else None
        if head == "or":
            ks = [self.known_bool(a) for a in e[1:]]
            if True in ks:
                return True
            return False if all(k is False for k in ks) else None
        if head == "=" and len(e) == 3:
            _, w = self.expr(e[1])
            if w == "bool":
                a, b = self.known_bool(e[1]), self.known_bool(e[2])
                return None if a is None or b is None else a == b
            (ma, va), (mb, vb) = self.known_bv(e[1], w), self.known_bv(e[2], w)
            both = ma & mb
            if (va ^ vb) & both:
                return False
            full = (1 << w) - 1
            if ma == full and mb == full:
                return va == vb
            return None
        return None

    def result_value(self, v):
        """`isla_result` constructor term -> Rust `SailResult`."""
        if isinstance(v, list) and len(v) == 2 and isinstance(v[0], str):
            ctor, payload = v
            if ctor == "Retire_Success":
                return "SailResult::Retire"
            if ctor == "Illegal_Instruction":
                return "SailResult::Illegal"
            if ctor == "Memory_Exception":
                # (_ struct (field0 vaddr) (field1 (kind (_ unit))))
                fields = {f[0][-1]: f[1] for f in payload[2:]}
                vaddr = fields["0"]
                kind = fields["1"]
                kind = kind[0] if isinstance(kind, list) else kind
                x, _ = self.expr(vaddr)
                exc = EXCEPTIONS.get(kind, "Other")
                return f"SailResult::MemoryException({x} as u64, Exception::{exc})"
            if ctor == "Trap":
                return "SailResult::Trap"
            return f"SailResult::Other(\"{ctor}\")"
        raise Unsupported(f"result {v}")

    def emit(self, events):
        # First pass: which declared variables are bound to register reads,
        # memory reads, or opcode segments.
        for ev in events:
            if not isinstance(ev, list) or not ev:
                continue
            if ev[0] == "read-reg" and isinstance(ev[3], str) and re.fullmatch(r"v\d+", ev[3]):
                reg = ev[1]
                if reg in MODELED_X:
                    self.bound[ev[3]] = f"e.x({reg[1:]})"
                elif reg == "PC":
                    self.bound[ev[3]] = "e.pc()"
                elif reg == "nextPC":
                    self.bound[ev[3]] = "e.next_pc()"
            if ev[0] == "read-mem":
                self.bound[ev[1]] = "MEMREAD"
            if ev[0] == "write-mem":
                self.bound[ev[1]] = "true"
        for var, (name, _) in self.segments.items():
            # By index: comparing names would make Kani unroll memcmp.
            self.bound[var] = f"e.seg({self.field_index[name]})"

        for ev in events:
            if not isinstance(ev, list) or not ev:
                continue
            kind = ev[0]
            if kind in ("cycle", "branch", "branch-address", "define-enum", "assume-reg", "call", "return", "mark-reg", "assume"):
                continue
            if kind == "declare-const":
                var, w = ev[1], self.ty_width(ev[2])
                self.width[var] = w
                b = self.bound.get(var)
                if b == "MEMREAD":
                    continue
                if b is None:
                    b = "e.free_bool()" if w == "bool" else f"e.free({w})"
                self.lines.append(f"let {var} = {b};")
            elif kind == "define-const":
                var = ev[1]
                x, w = self.expr(ev[2])
                self.width[var] = w
                k = self.known(ev[2])
                if k is not None:
                    self.kb[var] = k
                if w != "bool":
                    self.sb[var] = self.sbound(ev[2], w)
                if k is True or k is False:
                    x = "true" if k else "false"
                elif w != "bool" and k[0] == (1 << w) - 1:
                    x = f"0x{k[1]:x}u128"
                self.lines.append(f"let {var} = {x};")
            elif kind == "assert":
                k = self.known(ev[1])
                if k is True:
                    continue  # holds for every input
                x, _ = self.expr(ev[1])
                self.lines.append(f"if !{x} {{ return None; }}")
            elif kind == "read-reg":
                continue
            elif kind == "abstract-primop" and ev[1] == "sail_barrier":
                continue  # memory ordering; no effect with one hart
            elif kind == "write-reg":
                reg, value = ev[1], ev[3]
                if reg in MODELED_X:
                    x, _ = self.expr(value)
                    self.lines.append(f"e.write_x({reg[1:]}, {x} as u64);")
                elif reg == "nextPC":
                    x, _ = self.expr(value)
                    self.lines.append(f"e.write_next_pc({x} as u64);")
                elif reg == "isla_result":
                    self.lines.append(f"e.result({self.result_value(value)});")
                else:
                    self.lines.append(f"e.unmodeled(\"{reg}\");")
            elif kind == "read-mem":
                var, _req, addr, size = ev[1], ev[2], ev[3], ev[4]
                x, _ = self.expr(addr)
                self.lines.append(f"let {var} = e.read_mem({x} as u64, {int(size)});")
            elif kind == "write-mem":
                _ok, _req, addr, value, size = ev[1], ev[2], ev[3], ev[4], ev[5]
                a, _ = self.expr(addr)
                v, _ = self.expr(value)
                self.lines.append(f"e.write_mem({a} as u64, {v} as u64, {int(size)});")
            else:
                raise Unsupported(f"event {kind}")
        return prune(self.lines)


# ---------------------------------------------------------------------------


def prune(lines):
    """Drop `let` bindings that no assertion, effect, or other kept binding
    uses. Every other statement is kept."""
    var = re.compile(r"\bv\d+\b")
    keep = [False] * len(lines)
    live = set()
    for i in range(len(lines) - 1, -1, -1):
        line = lines[i]
        m = re.match(r"let (v\d+) = (.*);$", line)
        if m and "e.read_mem(" not in line:
            if m.group(1) in live:
                keep[i] = True
                live.update(var.findall(m.group(2)))
        else:
            keep[i] = True
            live.update(var.findall(line))
    return [l for l, k in zip(lines, keep) if k]


_hashes = {}


def model_hash(path):
    if path not in _hashes:
        _hashes[path] = hashlib.sha256(open(path, "rb").read()).hexdigest()
    return _hashes[path]


def run_isla(args, template, cache):
    cmd = [args.isla, "-A", args.model, "-C", args.config, "-s", "--partial", "-i", template]
    key = hashlib.sha256((" ".join(cmd[1:]) + model_hash(args.model) + model_hash(args.config)).encode()).hexdigest()[:16]
    path = os.path.join(cache, key + ".out") if cache else None
    if path and os.path.exists(path):
        return open(path).read()
    run = subprocess.run(cmd, capture_output=True, text=True, timeout=1800)
    if run.returncode != 0 or "(trace" not in run.stdout:
        sys.exit(f"isla-footprint failed for {template} (exit {run.returncode}):\n{run.stderr[-4000:]}")
    if path:
        open(path, "w").write(run.stdout)
    return run.stdout


def rust_ident(name):
    return re.sub(r"[^a-z0-9]", "_", name.lower())


def fields_of(template):
    """(name, width, low bit) for each symbolic field, and the concrete bits
    as an integer with the symbolic bits zero."""
    parts = template.split()
    total = sum(int(p.split(":")[1]) if ":" in p else len(p) for p in parts)
    bit, fields, fixed = total, [], 0
    for p in parts:
        if ":" in p:
            name, w = p.split(":")
            w = int(w)
            bit -= w
            fields.append((name, w, bit))
        else:
            bit -= len(p)
            fixed |= int(p, 2) << bit
    return fields, fixed, total


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--isla", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--config", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--cache")
    ap.add_argument("--only")
    args = ap.parse_args()
    if args.cache:
        os.makedirs(args.cache, exist_ok=True)

    forms = []
    for name, tmpl, length, kind in INSTRUCTIONS:
        if "{" in tmpl:
            for suffix, regs in PATTERNS:
                t = tmpl.format(**{k: v if isinstance(v, str) else format(v, "05b") for k, v in regs.items()})
                forms.append((name + suffix, t, length, kind))
        else:
            forms.append((name, tmpl, length, kind))
    forms += COMPRESSED
    if args.only:
        forms = [f for f in forms if f[0] == args.only or f[0].startswith(args.only + "_")]

    out = [
        "// @generated by tools/sail-equiv/gen.py from the Sail RISC-V model via Isla. Do not edit.",
        "#![allow(clippy::all, clippy::pedantic, unused_parens, unused_variables, non_snake_case, unused_imports)]",
        "use crate::check::{Assume, Prepared};",
        "use crate::spec::{Env, Exception, SailResult, Source, Form, sext, signed, shl, lshr, ashr, udiv, urem, sdiv, srem, srem_pow2, smod, udiv_u32, urem_u32, sdiv_i32, srem_i32, udiv_u64, urem_u64, sdiv_i64, srem_i64};",
        "",
    ]
    table = []
    proof_traces = []
    for name, template, length, kind in forms:
        text = run_isla(args, template, args.cache)
        sexps = parse_sexps(text)
        segs = {}
        traces = []
        for s in sexps:
            if isinstance(s, list) and s and s[0] == "segments":
                for name_, w, var in s[1:]:
                    segs[var] = (name_, int(w))
            if isinstance(s, list) and s and s[0] == "trace":
                traces.append(s[1:])
        if not traces:
            sys.exit(f"{name}: Isla produced no traces")
        ident = rust_ident(name)
        fields, fixed, total = fields_of(template)
        field_index = {f: k for k, (f, _, _) in enumerate(fields)}
        access = int(kind.split(":")[1]) if ":" in kind else 0
        fns = []
        dropped = 0
        for n, events in enumerate(traces):
            t = Trace(segs, field_index, length)
            try:
                body = t.emit(events)
            except Unsupported as err:
                sys.exit(f"{name} trace {n}: unsupported {err}")
            if access and any("Exception::LoadAccessFault" in l or "Exception::SamoAccessFault" in l for l in body):
                # An access fault: the address is outside RAM (PMP is off),
                # which the harness assumes away. Dropping the path is
                # sound: Sail's paths are disjoint, so an input it covered
                # would be covered by no other path and fail the coverage
                # check. The paths are expensive for Kani.
                dropped += 1
                continue
            fn = f"{ident}_t{n}"
            out.append(f"fn {fn}<S: Source>(e: &mut Env<'_, S>) -> Option<()> {{")
            out.extend("    " + l for l in body)
            out.append("    Some(())")
            out.append("}")
            fns.append(fn)
        flist = ", ".join(f"(\"{f}\", {w}, {lo})" for f, w, lo in fields)
        out.append(
            f"const {ident.upper()}: Form = Form {{ name: \"{name}\", fixed: 0x{fixed:x}, bits: {total}, "
            f"length: {length}, fields: &[{flist}], access: {access}, bounded: {BOUNDED.get(name.split('_')[0], 0)} }};"
        )
        dropped_note = f" ({dropped} access-fault paths outside RAM dropped)" if dropped else ""
        out.append(f"/// `{name}`: Risky against the {len(fns)} Sail path(s){dropped_note}. `false` if the")
        out.append("/// source rejected the inputs (see [`Prepared::new`]).")
        out.append(f"pub fn check_{ident}<S: Assume>(s: &S) -> bool {{")
        out.append(f"    let Some(p) = Prepared::new(&{ident.upper()}, s) else {{ return false }};")
        out.append("    let rv = p.read_values();")
        # Evaluate every path, then judge the one that held: one `judge`
        # instead of one per path keeps the proof small.
        out.append("    let mut held = 0;")
        out.append("    let mut env = None;")
        for fn in fns:
            out.append(f"    {{ let mut e = p.env(s, &rv); if {fn}(&mut e).is_some() {{ held += 1; env = Some(e); }} }}")
        out.append("    p.finish(held, env.as_ref());")
        out.append("    true")
        out.append("}")
        table.append(f"    (\"{name}\", check_{ident}::<crate::check::Random>),")
        proof_traces.append(len(traces))
        print(f"{name:16} {len(traces):4} traces, {len(fns):4} kept", file=sys.stderr)
    out.append("")
    out.append("/// Every generated form's check, for the random-input test.")
    out.append("pub static FORMS: &[(&str, fn(&crate::check::Random) -> bool)] = &[")
    out.extend(table)
    out.append("];")
    out.append("")
    out.append("/// One Kani proof per form: Risky's `step` matches every Sail path.")
    out.append("#[cfg(kani)]")
    out.append("mod proofs {")
    out.append("    use super::*;")
    out.append("    use crate::check::Symbolic;")
    for k, (name, _t, _l, _kind) in enumerate(forms):
        ntr = proof_traces[k]
        out.append("    #[kani::proof]")
        out.append("    #[kani::unwind(34)]")
        out.append(f"    fn {rust_ident(name)}() {{ check_{rust_ident(name)}(&Symbolic); }}")
    out.append("}")
    open(args.out, "w").write("\n".join(out) + "\n")


if __name__ == "__main__":
    main()
