# M34.2/3 — gateway auth, policy-at-call, code-mode, entry template, framing

**Release:** v0.7.0 (`rc-0.7`). **Status:** done.

## What shipped

Five follow-ons on the M34 gateway:

- **Content-Length framing.** The `risky-gateway` bin now speaks LSP-style
  `Content-Length: N\r\n\r\n<json>` framing (the real MCP stdio transport), with
  a newline-delimited fallback for pipe testing.
- **Entry template.** A frozen capsule (`build-python` / `build-js`) runs its
  signed `body.entry` argv; a non-frozen capsule uses host-supplied
  `argv_prefix + script`. So one gateway serves Python tools, JS tools, and
  raw-script tools without knowing the interpreter.
- **Policy-at-call.** `Registry::with_policy` intersects each capsule's manifest
  with a host `Policy` (M30) at call time → `effective = manifest ∩ policy`,
  enforced as the runtime caps; `_meta.granted_caps` reports the result.
- **Auth.** `Registry::with_auth` gates `tools/call` on a bearer token
  (`-32001 unauthorized` on mismatch).
- **Code-mode.** `tools/call` may carry an agent-supplied capsule (hex) instead
  of a tool name; it is verified against the trusted signer set (`-32003` if
  untrusted) and run under the same fresh-per-call sandbox — the freshly
  generated-code case where a session VM is the wrong shape.
- Plus a `capsule build-js` CLI verb (JS analog of `build-python`).

## End-to-end

A frozen JS capsule (`build-js`, entry `mult -e "console.log(6*7, …)"`) driven
over **Content-Length framing**:

```
initialize (framed)  → serverInfo risky-gateway
tools/call (framed, script ignored — entry is frozen)
  → "42 {"ok":true}"   granted_caps=3  audit_head=4f1d7f8e…
```

The passed `script` was ignored because the entry is frozen and
signature-covered — the capsule *is* the tool.

## Correctness

**5/5 gateway tests** — including `auth_rejects_missing_token` (mismatch →
-32001, correct token passes to tool lookup) and
`codemode_rejects_untrusted_signer` (a capsule signed by an untrusted key →
-32003) — plus the framed entry-template E2E above. 0 clippy warnings.

## Insight

`effective = manifest ∩ policy` at call time closes the loop: the same M30
`subsumes` relation gates the registry pull (M35), the SDK's declared caps
(M33), and now the live invocation — so a tool can never touch more than the
intersection of what it declared and what the tenant allows, and code-mode runs
agent-written capsules under that identical guarantee.
