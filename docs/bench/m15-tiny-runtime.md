# M15 — real workloads (tiny language runtime) — report

**Goal:** a scripting-language plugin runs end-to-end on risky, validating the
embedding stack and serving as the canonical demo.

## What landed (M15.1)

`elfs/bench/tinyeval` — a no_std RV64 guest exporting
`eval_expr(ptr, len) -> i64`: a recursive-descent integer expression
interpreter (`+ - * /`, parentheses, unary minus, precedence, whitespace).
The host stages an expression string into guest memory via the typed buffer
ABI and invokes `eval_expr`; the guest parses + evaluates and returns the
result.

**End-to-end path exercised** (the point of M15):
Module load → default-deny caps + explicit `Cap::Mem` grant → `host_alloc`s
the staged buffer → `typed_call("eval_expr", (&[u8],))` → guest interpreter →
typed `i64` return. Test: `2+3*4=14`, `(2+3)*4=20`, `-5+2=-3`, `84/2/3=14`,
`((1+2)*(3+4))=21`.

## Honest scope

This is a **tiny calculator**, not a QuickJS or MicroPython port. A full
ES5/MicroPython port to bare RV64 is genuinely months of work and out of scope
for this pass. What it *does* prove is that the embedding stack — the part
risky owns — is ready: a guest-side interpreter that parses untrusted input and
returns a computed result runs correctly under the sandbox, capability-gated,
through the typed call API. Swapping the calculator for a larger interpreter is
the same build + invoke + return path; the gap is the language port, not the
host integration.

## Left for M15.2+

- A larger interpreter (QuickJS subset / MicroPython) cross-compiled to RV64.
- `examples/mcp-*` plugin crates (JS-greet, py-fetch, cross-call) and a
  `docs/embedding.md` walkthrough — thin wrappers over the proven path above.
- Output-equivalence harness vs Node/micropython (needs the real interpreter).
