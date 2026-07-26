# Roadmap M28–M34 — Signed tool capsules + MCP gateway

**Status:** proposed (planning doc, not yet implemented).
**Prereqs:** the full M11–M27 lineage (JIT/AOT, M13 caps, M18 files, M19 threads,
M21 net mediation, M23 gas/consensus, M17 CoW, M25.1/M27 real CPython).

This is the product pivot. Everything below builds on machinery that already
exists in the runtime; the new work is the packaging, identity, audit,
brokering, SDK, and protocol layers that turn "a fast sandbox" into a
**shippable tool-execution product**.

---

## What we're building

> **A capsule is a signed, disposable, capability-scoped execution cell for a
> single tool call.** It carries its own declarative permission manifest and
> provenance; it is spawned fresh per invocation in microseconds; every
> syscall, capability check, network dial and file open it makes is recorded to
> a tamper-evident, replayable audit log; and it never touches a raw credential
> or socket — the host brokers those behind unforgeable handles.

Two surfaces on one engine:

1. **The capsule** — a signed artifact + the runtime that enforces it. Sold as
   an embeddable SDK ("a code-execution sandbox that's a library, not a
   service") and, later, a signed capsule **registry/marketplace**.
2. **The MCP gateway** — an MCP server that runs a capsule per `tools/call`.
   This is the *distribution channel* for the capsule runtime, not the whole
   company. It is where the "permission layer MCP never had" story lands.

We are **not** selling isolation-as-a-VM. We do not compete with
Firecracker/gVisor on the hardware boundary; risky is the *fine-grained inner
layer* that composes **inside** someone's existing container or microVM. The
moat sentence, every clause already measured in our benchmark reports:

> *per-call sandboxes in microseconds, with a syscall-level permission
> manifest, instruction-exact budgets, and bit-exact replay — as a library, on
> any machine, no hypervisor.*

### The five pillars

1. **The capsule is the unit of trust.** Identity travels *with* the code: one
   signed artifact = guest image (ELF and/or M27 AOT cache) + embedded signed
   manifest + provenance/SBOM + fuel envelope. Reuses the M27 `module_hash`
   (SHA-256) and the "inert until fully validated" deserialization discipline
   the M27 hardening commit established.
2. **Permission is declarative and enforced per call.** The manifest *is* the
   tool's scope. The host grants `effective = manifest ∩ policy`; enforcement
   is at the syscall boundary via the existing `Mediator`/`CapDecision`; the
   default is `Caps::empty()`. Reuses M13.8 scope subsumption
   (`PathPattern::covers`, `FileOps` subsets, `Cap::Mem` range containment).
3. **Everything is audited, and the audit is tamper-evident and replayable.**
   Every `on_syscall` / `on_cap_check`, every dial and open, recorded to a
   hash-chained log; a captured invocation re-runs bit-exact. This is the "re-run
   the exact exfiltration byte-for-byte in front of the security team"
   capability nobody else in the market has. Reuses M23 determinism + fuel
   exactness + M17 CoW for cheap re-instantiation.
4. **The host owns secrets and the network; the capsule gets handles.** No raw
   token or socket ever enters the guest address space. The broker injects at
   the mediated boundary. Builds directly on the M21 `Dialer`/`Resolver` traits
   (default `DenyDialer`, pre-resolution name checks).
5. **Determinism stays first-class — which keeps the blockchain path open.**
   The capsule format carries an `execution_profile` (`Mcp` | `Consensus`).
   Replay *is* deterministic re-execution *is* the validator/witness primitive.
   We do not regress gas/determinism, and we keep the format profile-neutral, so
   a "consensus capsule" is a sibling of an "MCP capsule," never a rewrite.

### Naming note

"SafeMCP" is taken — there is an existing SAFE-MCP security framework and paper.
Working names for this doc: the artifact is a **capsule**; the product surface
is the **capsule gateway**. Final product name pending an actual trademark
search (candidates: ToolCell, Risky Capsules, MCP Cells).

---

## Milestones at a glance

| # | Milestone | One line | Depends on |
|---|---|---|---|
| **M28** | Capsule format, manifest serialization, signing & provenance | The signed artifact + `risky-capsule` crate | M27 artifacts, M13 caps |
| **M29** | Host policy engine + capability drift | `effective = manifest ∩ policy`, versioned grammar, drift diff | M28, M13.8 |
| **M30** | Tamper-evident audit log + deterministic record/replay | Hash-chained log; capture → bit-exact re-run | M23, M17, M28 |
| **M31** | Credential & resource broker | Handles not secrets; mediated HTTP egress; response filter | M21, M29 |
| **M32** | Python capsule SDK + `capsule build` toolchain | `@tool(...)` decorator → signed capsule; reference capsules | M25.1/M27, M28 |
| **M33** | MCP gateway | Per-call CoW capsule per `tools/call`; auth/policy/approval; code-mode | M17, M29–M32 |
| **M34** | Registry/marketplace, behavioral certification, hardening | Signed registry + pull-time policy gate + assurance | all above |

Rough sizing (engineering weeks, not calendar): M28 2–3 · M29 2 · M30 3–4 ·
M31 2–3 · M32 3–4 · M33 3–4 · M34 3–4. The **MVP slice** (see below) is a
subset of M28+M30+M33 and is much smaller.

---

## M28 — Capsule format, manifest serialization, signing & provenance

The root everything references. Three sub-parts.

**M28.1 — Serializable permission grammar.** `caps.rs` has *no* serde today.
Add a stable, **versioned** serialized form of `Manifest`, `Caps`, `Cap`
(all variants), `PathPattern`, `NetTarget`, `FileOps`, `RngSource`,
`ModuleHash`. This is security-critical schema — it is the permission grammar —
so: explicit `grammar_version`, reject unknown/oversized fields, canonical
ordering (so the same manifest hashes identically on any host). This is a
prerequisite for embedding a manifest in the artifact *and* for M29's policy
wire format.

**M28.2 — The `.capsule` container.** New crate `risky-capsule`. Layout:

```
capsule
├── header            magic, format_version, execution_profile (Mcp|Consensus)
├── payload           guest ELF and/or M27 AOT image, keyed by module_hash
├── manifest          the M28.1 serialized Manifest (declared caps)
├── envelope          fuel/memory/time budget; typed-call ABI descriptor
├── provenance        source hash, builder identity, reproducible-build evidence, SBOM
└── signature         detached ed25519 over canonical bytes of everything above
```

Reuses `AotArtifact::module_hash` and the M27 validate-before-trust pattern:
the payload stays inert bytes until signature + `module_hash` + manifest
well-formedness all pass. Add deps `ed25519-dalek` + `sha2` (already used).

**M28.3 — Signing & identity.** Publisher keypair; CLI verbs `capsule sign`,
`capsule verify`, `capsule inspect`. Verify checks, in order: signature over
canonical bytes → `module_hash` matches payload → manifest parses at a known
`grammar_version` → `execution_profile` is one we support. `capsule inspect`
prints the manifest, fuel envelope, publisher, and SBOM in human form.

- **New:** `risky-capsule` crate; ed25519 signing; capsule container; serde grammar.
- **Builds on:** `module_hash`, `AotArtifact`, `Manifest`, M27 hardening pattern.
- **Blockchain-open:** canonical bytes ⇒ the capsule hash is a valid on-chain
  code commitment later; `execution_profile: Consensus` pins `ConsensusConfig`.
- **Tests:** sign→verify round-trip; flip one byte → verify fails; wrong-key
  rejection; grammar round-trip + unknown-field/oversize rejection; capsule
  hash identical across x86_64/aarch64 (canonicalization); fuzz the container
  parser and the manifest deserializer (adversarial input **is** the threat model).
- **Example:** `capsule-sign` / `capsule-inspect` CLI.
- **Report:** format spec + the capsule trust-boundary threat model (who signs,
  what a signature attests, what it does not).

---

## M29 — Host policy engine + capability drift

The capsule *declares*; the host *decides*. This is per-tenant/per-tool policy.

**M29.1 — Effective-caps engine.** `effective = manifest ∩ policy`, computed
and enforced at instantiate via the existing `Manifest::validate` plus a new
`Policy::restrict`. Uses M13.8 subsumption throughout: a policy that allows
`File{ /data/**, read }` intersected with a manifest wanting
`File{ /data/in.txt, read+write }` yields `File{ /data/in.txt, read }`. The
host can only ever *narrow*, never widen — property-tested.

**M29.2 — Capability drift.** A human-readable manifest diff between two capsule
versions ("v2 now also requests `Net → api.github.com` and `File write`"). This
is the review artifact that gates an upgrade, and the input to M34 certification.

- **New:** `Policy` type + wire format; intersection engine; drift diff.
- **Builds on:** M13.8 `PathPattern::covers`, `FileOps` subsets, range
  containment; the existing Kani proofs on `covers` extend to the serialized path.
- **Tests:** property tests that `effective ⊆ manifest` **and** `effective ⊆
  policy` for all random (manifest, policy) pairs; drift detection golden tests;
  "host cannot widen" invariant.
- **Example:** a `policy.toml` + `capsule check-policy <capsule> <policy>`.
- **Report:** the permission-grammar spec, versioning rules, drift semantics.

---

## M30 — Tamper-evident audit log + deterministic record/replay

The "perfect auditability" core, and the demo that closes deals.

**M30.1 — Hash-chained audit log.** Today `Tracer` fires callbacks and
`SyscallAudit` collects `SyscallRecord`s in memory. Add an append-only log where
each record carries `prev_hash` (chain), the root is signed, and the record set
covers: invocation envelope (capsule hash, effective caps, input hash, outcome,
fuel used), every `on_syscall`, every `on_cap_check` (Allow/Deny/Halt with
`DenyReason`), every dial `(host, port, resolved_addr)`, every open
`(path, rights)`. New `AuditSink` trait; JSONL + binary sinks; a `verify` that
walks the chain and checks the signature.

**M30.2 — Record.** Capture everything non-deterministic the guest observed —
RNG bytes, clock reads, syscall *responses* (host→guest), net/file payloads —
into a "recording" beside the audit log.

**M30.3 — Replay.** Re-instantiate the capsule (cheap via M17 CoW), feed the
recording, re-execute under `ConsensusConfig`-style determinism, and assert
identical retired-instruction count, identical outputs, identical audit-chain
hash. Divergence is detected and located. This is deterministic re-execution —
the same primitive a blockchain validator needs.

- **New:** `AuditSink`, hash-chain, recording format, replay harness.
- **Builds on:** `Tracer`, `SyscallAudit`/`SyscallRecord`, M23 determinism +
  fuel exactness, `ConsensusConfig`, M17 CoW.
- **Tests:** record→replay bit-exact on a native capsule *and* CPython; tamper a
  record → replay diverges + is flagged; audit-chain verify (and reject a spliced
  chain); cross-arch replay note (x86 ↔ aarch64) using the riscv toolchain.
- **Example:** `capsule replay <recording>` → diff/verdict.
- **Report:** audit schema, chain construction, replay guarantees **and limits**
  (what is not yet deterministic — M19 threads, live network — and how record
  mode brackets it).

---

## M31 — Credential & resource broker

Closes the "valid token, wrong action" hole that pure sandboxing leaves open.

**M31.1 — Handles, not secrets.** A `Broker` maps capability handles → real
resources. The capsule's manifest references `secret: "github.readonly"`; the
guest only ever holds an opaque handle; the raw token is injected host-side at
the mediated boundary and never enters guest memory.

**M31.2 — Mediated HTTP egress.** Rather than raw sockets, a host-provided HTTP
capability scoped to `{methods, hosts, paths}`, so a capsule holding a "delete"
token cannot call an arbitrary endpoint. A response-filter hook strips
disallowed fields. Built on the M21 `Dialer` (connect only to policy-allowed
endpoints, attach creds host-side) and `Resolver` (name-scoped DNS, checks
*before* resolution).

- **New:** `Broker`, secret-handle table, mediated-HTTP capability, response filter.
- **Builds on:** M21 `Dialer`/`Resolver`/`DenyDialer`, `Cap::Net`, M29 policy.
- **Tests:** capsule cannot read secret bytes (only a handle); scan guest memory
  → token never present; egress outside policy denied + audited; response filter
  drops disallowed fields; the audit log records "used handle X for GET host/path".
- **Example:** a GitHub-search capsule using a scoped read-only token via broker.
- **Report:** broker trust model; exactly how it closes the semantic-action gap.

---

## M32 — Python capsule SDK + `capsule build` toolchain

The adoption wedge. Authoring must be trivial and in a real language.

**M32.1 — The SDK.** A Python package: a `@tool(...)` decorator that declares
the manifest and defines a typed JSON in/out handler.

```python
from risky_capsule import tool

@tool(
    network=["api.github.com"],
    secrets=["github.readonly"],
    files={"read": ["/input"], "write": ["/output"]},
    fuel=5_000_000,
)
def search_repositories(args):
    # runs inside real CPython 3.12 under risky; host owns transport + OAuth
    ...
```

Runs against the **real CPython 3.12 guest** (M25.1/M27) — the differentiator
versus a WASI-ported Python subset. The decorator's declared caps become the
embedded M28 manifest, by construction (round-trip tested).

**M32.2 — `capsule build`.** One command: take the Python tool + declared deps,
freeze the CPython image + stdlib mount (M27), emit the M27 AOT cache, generate
the manifest from the decorator, and produce a **signed `.capsule`**. The tool
author never sees RISC-V.

**M32.3 — Reference capsules.** 3–5 shipped, signed: GitHub search (brokered),
PII-redact transform (no I/O), a pure-compute data validator, a webhook
normalizer, a CSV→JSON transform.

- **New:** Python SDK (pip pkg); `capsule build`; capsule I/O ABI (JSON via
  stdin/argv → stdout, plus `declare_calls!` for structured host↔capsule).
- **Builds on:** M25.1/M27 CPython, `declare_calls!`/typed ABI, M28 signing.
- **Tests:** decorator caps == embedded manifest == enforced caps (round-trip);
  each reference capsule runs end-to-end with only its declared caps; deny path
  when a capsule attempts undeclared I/O; fuel budget enforced.
- **Report:** SDK guide + "why real CPython, not a WASI subset."

---

## M33 — MCP gateway

Speak MCP; run a capsule per tool call. The distribution channel.

**M33.1 — The server.** New binary `risky-mcp-gateway`: an MCP server over
stdio and HTTP+SSE (JSON-RPC). `tools/list` is derived from registered capsule
manifests. `tools/call` spawns a **fresh CoW instance per call**
(`instantiate_sparse_from`), enforces effective caps (M29), runs the handler,
returns JSON, tears the instance down. Per-call reset by construction — call *N*
cannot see call *N−1* state.

**M33.2 — Identity, policy, approval.** The gateway owns OAuth/identity,
per-tenant policy (M29), optional human-in-the-loop approval rules, and emits
the M30 audit chain per invocation.

**M33.3 — Code mode.** Accept an agent-generated capsule (signed by the tenant's
ephemeral key) and run it under the same per-call sandbox — the
freshly-generated-code case where a session-scoped VM is the wrong shape and a
µs-spawn capsule is the right one.

- **New:** `risky-mcp-gateway` bin; MCP JSON-RPC (stdio + HTTP/SSE); per-call
  scheduler; tenant/auth/approval hooks.
- **Builds on:** M17 CoW spawn, M29 policy, M30 audit, M31 broker, M32 capsules.
- **Tests:** MCP conformance (`tools/list`, `tools/call`, error shapes);
  per-call isolation (state leak test); a prompt-injected tool cannot exceed
  fuel or reach an undeclared endpoint; concurrent calls; whole path audited +
  replayable.
- **Example:** end-to-end demo — agent → gateway → two capsules (one pure
  transform, one brokered GitHub read) with a signed audit log you can replay.
- **Report:** gateway architecture, MCP mapping, the per-call-vs-per-session
  argument, threat model, composability (risky as the inner layer in a VM).

---

## M34 — Registry/marketplace, behavioral certification, hardening

**M34.1 — Signed registry.** `capsule push` / `capsule pull` with a **pull-time
policy gate**: refuse a capsule whose manifest exceeds local policy, or whose
signature/publisher isn't trusted. Version pinning; SBOM/provenance surfaced at
pull.

**M34.2 — Behavioral certification.** Run a capsule against canary
credentials/files and adversarial inputs (using M30 record + M31 broker), diff
observed vs declared behavior (M29 drift), and emit a **signed behavior report**
embedded back into the capsule (M28 provenance). This is the acquisition funnel
for the runtime and the registry.

**M34.3 — Public assurance.** Extend `assurance.md` (Kani/TLA+/fuzz/property) to
the new permission grammar, audit chain, and broker; fuzz the capsule parser and
manifest deserializer to convergence; refresh `SECURITY.md` for the capsule +
gateway trust boundaries. Lean publicly on the unusually strong assurance story
(Kani proofs, TLA+, ~97M fuzz executions) — it is a differentiator for a young
runtime.

- **Tests:** pull-time policy rejection; certification catches an
  over-privileged capsule; parser/deser fuzz clean; assurance map complete.
- **Report:** registry trust model + certification methodology.

---

## Cross-cutting deliverables (what "all the stuff" is)

- **Crates / binaries:** `risky-capsule` (format + sign/verify), a `broker`
  module (M31), `risky-mcp-gateway` (bin), the Python SDK (pip package).
- **CLI verbs:** `capsule sign | verify | inspect | build | check-policy |
  replay | push | pull`.
- **Examples:** capsule-sign/inspect; 3–5 reference capsules; the end-to-end
  gateway demo; the replay demo.
- **SDKs:** Python first (`@tool`), against real CPython. JS/Node deferred (see
  risks) — it roughly doubles the addressable MCP surface, so it's the top
  post-arc investment.
- **Tests (standing):** property tests (`effective ⊆ manifest ∩ policy`); fuzz
  (capsule parser, manifest deser); Kani (permission grammar); replay
  bit-exactness; MCP conformance; per-call isolation; "secret never in guest
  memory."
- **Docs/reports:** format spec, permission grammar, audit schema, broker model,
  SDK guide, gateway architecture, threat model, updated `SECURITY.md` +
  `assurance.md`.

---

## Sequencing, MVP slice, critical path

**Critical path:** M28 (format+sign+serde manifest) → M30 (audit/replay) →
M33 (gateway). M29 slots between M28 and M33; M31 and M32 parallelize once M28
lands; M34 trails.

**MVP slice — the smallest thing that proves the pitch (a subset of M28+M30+M33):**

1. Sign one capsule (M28.1–M28.3, ELF payload only, skip AOT/SBOM richness).
2. Minimal hash-chained audit log for one invocation (M30.1 only, no replay yet).
3. A stdio-only MCP gateway that runs one **pure-compute Python capsule** per
   `tools/call` with only its declared caps, emitting the audit log (M33.1).

That demo — *"a signed Python tool, spawned fresh per call, that can touch
nothing it didn't declare, with a tamper-evident record of everything it did"* —
is the five-design-partner conversation. If buyers immediately demand arbitrary
pip/npm, long-running processes, Docker, or shell, risky is the wrong engine for
that segment; if they want low-latency scoped tools/transforms/plugins, the fit
is unusually good.

---

## Blockchain-open invariants (the "don't foreclose" guardrail)

Not a milestone to build now — a set of properties every milestone must preserve
so the consensus/VM path stays a licensing/grant option later:

- **Do not regress** gas metering, fuel exactness, or `ConsensusConfig`
  determinism (M23). The permission grammar and capsule format stay
  **profile-neutral**: `execution_profile: Consensus` is a first-class sibling.
- The **capsule content hash** (M28 canonical bytes) is a valid on-chain code
  commitment.
- **Record/replay = deterministic re-execution = the validator/witness
  primitive** (M30). Building it for audit gets the consensus primitive for free.
- Keep the **interpreter as a correctness oracle** (cross-engine agreement).

---

## Honest constraints & risks

- **Guest surface is RV64 Linux ELF; Python-first.** CPython 3.12, QuickJS,
  MicroPython all run bit-exact. **No Node.js guest yet** — a large chunk of the
  MCP ecosystem is TypeScript, so we lead with Python and treat JS/Node as the
  top post-arc investment, not a same-day promise. Do **not** promise "run any
  npm/PyPI MCP server" — arbitrary native-extension compatibility isn't there.
- **Throughput lane.** ~5–20× slower than native on compute-heavy work. The lane
  is short-lived, policy-heavy, latency-sensitive calls where a 400 ms VM boot
  dominates the actual work. We lose any "run this 10-minute job" framing — say
  so.
- **Not a hypervisor.** Compliance buyers who want a hardware boundary get risky
  as the fine-grained inner layer composed inside their container/VM, not as a
  KVM replacement on day one.
- **Signing surface is new and security-critical.** The capsule parser and
  manifest deserializer are adversarial-input attack surface from day one —
  fuzz them as a definition-of-done gate, not an afterthought.
- **Naming.** "SafeMCP" is taken; pick an ownable name after a trademark search.

## Definition of done for the arc

A tenant can: author a Python tool with the SDK; `capsule build` it into a
signed artifact; publish it to a registry that refuses over-privileged pulls;
register it with the gateway; have an agent call it over MCP; watch it run in a
fresh microsecond-spawned sandbox that can touch only what it declared, with the
raw credential never in guest memory; and hand a security reviewer a
tamper-evident log they can **replay byte-for-byte**. And none of that has
closed the door on shipping the same artifact as a consensus capsule.
