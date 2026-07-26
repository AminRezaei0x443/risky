# M34 — MCP gateway (run a signed capsule per tool call)

**Release:** v0.7.0 (`rc-0.7`). **Status:** gateway core done (protocol + bridge
+ runner + audit, end-to-end). Auth/tenant/approval and code-mode are follow-ons.

## What shipped

`risky-gateway` — the product surface. Three pieces:

- **`caps_from_manifest`** bridges a capsule's effective `ManifestSpec` (M29/M30)
  to the runtime's `Caps` (Cycles/Time/Rng/Mem/File/Net map directly; Spawn is a
  follow-on).
- **`run_capsule`** instantiates a **fresh** `Runtime` per call with those caps
  and an attached `AuditLog` (M31), runs the guest, returns output + the
  tamper-evident audit head.
- **`mcp::handle`** speaks JSON-RPC: `initialize`, `tools/list` (schemas derived
  from capsule manifests), `tools/call` (fresh instance → per-call reset).

The `risky-gateway` bin loads signed capsules, verifies them, and serves MCP on
stdio.

## End-to-end (the product working)

```
capsule build qjs qjs-tool.json key qjs-eval.capsule
risky-gateway qjs-eval.capsule   # verifies + registers, serves stdio MCP
```

Driving it over JSON-RPC:

| request | response |
|---|---|
| `initialize` | serverInfo `risky-gateway` |
| `tools/list` | tool `qjs-eval` (script:string schema) |
| `tools/call {script: "console.log(6*7, JSON.stringify([1,2,3]))"}` | **`42 [1,2,3]`**, isError=false |

The call ran the **real qjs guest** under capability enforcement (Cycles/Rng/Time
only, default-deny otherwise), retiring 2,276,626 instructions, and returned a
**152-record audit chain** with a signed-able head hash. That is the whole
pitch in one command: a signed tool, spawned fresh per call, touching only what
it declared, with a tamper-evident record of everything it did.

## Correctness

**3/3 gateway unit tests** (bridge maps all cap kinds; `initialize` + `tools/list`;
unknown-tool → JSON-RPC error) plus the stdio E2E above. 0 clippy warnings.

## Insight

Per-call reset is **by construction**: `tools/call` builds a fresh `Runtime`
from the immutable `Module`, so call *N* cannot see call *N−1* state — the
property session-scoped VMs can't offer cheaply. The audit head returned in
`_meta` is the receipt; signing it (risky-capsule) makes each invocation
non-repudiable.

## Remaining

Auth/tenant/policy intersection at call time (wire M30 `Policy::restrict` before
`run_capsule`), human-approval hooks, code-mode (agent-signed capsules), and
LSP-style `Content-Length` framing for full MCP transport compatibility.
