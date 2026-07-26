# Roadmap M28–M35 — JS guests, signed tool capsules + MCP gateway

**Status:** proposed (planning doc, not yet implemented).
**Prereqs:** the full M11–M27 lineage (JIT/AOT, M13 caps, M18 files, M19 threads,
M21 net mediation, M23 gas/consensus, M17 CoW, M25.1/M27 real CPython).

This is the product pivot. Everything below builds on machinery that already
exists in the runtime; the new work is one guest-hardening milestone (JS) plus
the packaging, identity, audit, brokering, SDK, and protocol layers that turn "a
fast sandbox" into a **shippable tool-execution product**.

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
| **M28** | JS guests solid | Harden QuickJS to CPython-parity; bring up Ant/antjs | M15, M18–M21, M27 |
| **M29** | Capsule format, manifest serialization, signing & provenance | The signed artifact + `risky-capsule` crate | M27 artifacts, M13 caps |
| **M30** | Host policy engine + capability drift | `effective = manifest ∩ policy`, versioned grammar, drift diff | M29, M13.8 |
| **M31** | Tamper-evident audit log + deterministic record/replay | Hash-chained log; capture → bit-exact re-run | M23, M17, M29 |
| **M32** | Credential & resource broker | Handles not secrets; mediated HTTP egress; response filter | M21, M30 |
| **M33** | Capsule SDK (Python + JS) + `capsule build` toolchain | `@tool(...)` → signed capsule; reference capsules | M25.1/M27, M28, M29 |
| **M34** | MCP gateway | Per-call CoW capsule per `tools/call`; auth/policy/approval; code-mode | M17, M30–M33 |
| **M35** | Registry/marketplace, behavioral certification, hardening | Signed registry + pull-time policy gate + assurance | all above |

Rough sizing (engineering weeks, not calendar): M28 4–6 · M29 2–3 · M30 2 ·
M31 3–4 · M32 2–3 · M33 3–4 · M34 3–4 · M35 3–4. The **MVP slice** (see below) is
a subset of M29+M31+M34 and is much smaller.

---

## M28 — JS guests solid (QuickJS hardening + Ant bring-up)

**Why first:** JS/TypeScript is the dominant MCP language; a solid JS guest
roughly doubles the addressable tool surface, and the SDK (M33) should offer a JS
door alongside Python from the start. QuickJS already runs bit-exact (M15) but
has never had the M25.1/M27 treatment — real workloads, the full M18–M21 OS
surface, AOT. Ant/antjs was planned as M25.2/M25.3 in the moonshot doc and never
built; it is the *code-generating-but-write-once* engine we deliberately chose
over V8/Bun/JSC (whose continuous self-modifying code is out of scope).

**M28.1 — QuickJS to CPython-parity.** Expand beyond the M15.5 six-workload
showdown to a real-world JS matrix (JSON, regex, string-heavy, async/event-loop,
typed arrays), exercise files/timers/poll from M18–M21, validate bit-exact
against a host QuickJS/node oracle, and fix the guest-compat bugs that surface
(expect more of the RV64 `struct stat` class the M27 verify pass found).
Optionally an M27-style hybrid AOT for the ~1.18 MiB qjs binary.

**M28.2 — Ant interpreter-mode bring-up (no guest codegen).** Confirm/add Ant's
MIR interpreter-only build, cross-compile to riscv64-musl, run under risky,
bit-exact vs host Ant. The "real object model + GC + regex, zero machine-code
generation" rung — honors the no-JIT-in-JIT preference; same category as QuickJS
but a more ambitious runtime.

**M28.3 (reach) — Ant + MIR JIT (benign guest codegen).** The write-once
guest-JIT experiment: prot-honoring `mmap` + a `Cap::CodeGen` grant +
W^X-for-the-guest + treat the RW→RX transition as a block-cache invalidation
event (the M17 SparsePages generation counter is the hook). MIR compiles a
function once and never rewrites it, so this avoids the continuous-SMC problem.
Feature-gated, experimental.

- **New:** JS workload matrix + oracle harness; Ant cross-build; (reach)
  prot-mmap + `Cap::CodeGen` + guest-W^X.
- **Builds on:** M15 QuickJS, M18–M21 OS surface, M27 AOT, M17 SparsePages
  generation counter.
- **Tests:** JS matrix bit-exact vs oracle; Ant interpreter parity; (reach)
  Ant-JIT correctness + guest cannot hold W+X.
- **Report:** JS guest status, honest ECMAScript coverage (Ant is ~64%
  test262), what runs / what faults, AOT numbers, guest-codegen security story.
- **Enables:** a JS/TS capsule SDK door in M33.

---

## M29 — Capsule format, manifest serialization, signing & provenance

The root the product references. Three sub-parts.

**M29.1 — Serializable permission grammar.** `caps.rs` has *no* serde today.
Add a stable, **versioned** serialized form of `Manifest`, `Caps`, `Cap`
(all variants), `PathPattern`, `NetTarget`, `FileOps`, `RngSource`,
`ModuleHash`. This is security-critical schema — it is the permission grammar —
so: explicit `grammar_version`, reject unknown/oversized fields, canonical
ordering (so the same manifest hashes identically on any host). Prerequisite for
embedding a manifest in the artifact *and* for M30's policy wire format.

**M29.2 — The `.capsule` container.** New crate `risky-capsule`. Layout:

```
capsule
├── header            magic, format_version, execution_profile (Mcp|Consensus)
├── payload           guest ELF and/or M27 AOT image, keyed by module_hash
├── manifest          the M29.1 serialized Manifest (declared caps)
├── envelope          fuel/memory/time budget; typed-call ABI descriptor
├── provenance        source hash, builder identity, reproducible-build evidence, SBOM
└── signature         detached ed25519 over canonical bytes of everything above
```

Reuses `AotArtifact::module_hash` and the M27 validate-before-trust pattern:
the payload stays inert bytes until signature + `module_hash` + manifest
well-formedness all pass. Add deps `ed25519-dalek` + `sha2` (already used).

**M29.3 — Signing & identity.** Publisher keypair; CLI verbs `capsule sign`,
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
- **Report:** format spec + the capsule trust-boundary threat model.

---

## M30 — Host policy engine + capability drift

The capsule *declares*; the host *decides*. Per-tenant/per-tool policy.

**M30.1 — Effective-caps engine.** `effective = manifest ∩ policy`, computed and
enforced at instantiate via the existing `Manifest::validate` plus a new
`Policy::restrict`. Uses M13.8 subsumption throughout: a policy allowing
`File{ /data/**, read }` intersected with a manifest wanting
`File{ /data/in.txt, read+write }` yields `File{ /data/in.txt, read }`. The host
can only ever *narrow*, never widen — property-tested.

**M30.2 — Capability drift.** A human-readable manifest diff between two capsule
versions ("v2 now also requests `Net → api.github.com` and `File write`"). The
review artifact that gates an upgrade, and the input to M35 certification.

- **New:** `Policy` type + wire format; intersection engine; drift diff.
- **Builds on:** M13.8 `PathPattern::covers`, `FileOps` subsets, range
  containment; the existing Kani proofs on `covers` extend to the serialized path.
- **Tests:** property tests that `effective ⊆ manifest` **and** `effective ⊆
  policy` for all random (manifest, policy) pairs; drift golden tests; "host
  cannot widen" invariant.
- **Example:** a `policy.toml` + `capsule check-policy <capsule> <policy>`.
- **Report:** permission-grammar spec, versioning rules, drift semantics.

---

## M31 — Tamper-evident audit log + deterministic record/replay

The "perfect auditability" core, and the demo that closes deals.

**M31.1 — Hash-chained audit log.** Today `Tracer` fires callbacks and
`SyscallAudit` collects `SyscallRecord`s in memory. Add an append-only log where
each record carries `prev_hash` (chain), the root is signed, and the record set
covers: invocation envelope (capsule hash, effective caps, input hash, outcome,
fuel used), every `on_syscall`, every `on_cap_check` (Allow/Deny/Halt with
`DenyReason`), every dial `(host, port, resolved_addr)`, every open
`(path, rights)`. New `AuditSink` trait; JSONL + binary sinks; a `verify` that
walks the chain and checks the signature.

**M31.2 — Record.** Capture everything non-deterministic the guest observed —
RNG bytes, clock reads, syscall *responses* (host→guest), net/file payloads —
into a "recording" beside the audit log.

**M31.3 — Replay.** Re-instantiate the capsule (cheap via M17 CoW), feed the
recording, re-execute under `ConsensusConfig`-style determinism, and assert
identical retired-instruction count, identical outputs, identical audit-chain
hash. Divergence is detected and located — deterministic re-execution, the same
primitive a blockchain validator needs.

- **New:** `AuditSink`, hash-chain, recording format, replay harness.
- **Builds on:** `Tracer`, `SyscallAudit`/`SyscallRecord`, M23 determinism +
  fuel exactness, `ConsensusConfig`, M17 CoW.
- **Tests:** record→replay bit-exact on a native capsule *and* CPython; tamper a
  record → replay diverges + is flagged; audit-chain verify (reject a spliced
  chain); cross-arch replay note (x86 ↔ aarch64) using the riscv toolchain.
- **Example:** `capsule replay <recording>` → diff/verdict.
- **Report:** audit schema, chain construction, replay guarantees **and limits**
  (what is not yet deterministic — M19 threads, live network).

---

## M32 — Credential & resource broker

Closes the "valid token, wrong action" hole that pure sandboxing leaves open.

**M32.1 — Handles, not secrets.** A `Broker` maps capability handles → real
resources. The manifest references `secret: "github.readonly"`; the guest only
holds an opaque handle; the raw token is injected host-side at the mediated
boundary and never enters guest memory.

**M32.2 — Mediated HTTP egress.** Rather than raw sockets, a host-provided HTTP
capability scoped to `{methods, hosts, paths}`, so a capsule holding a "delete"
token cannot call an arbitrary endpoint. A response-filter hook strips
disallowed fields. Built on the M21 `Dialer` (connect only to policy-allowed
endpoints, attach creds host-side) and `Resolver` (name-scoped DNS, checks
*before* resolution).

- **New:** `Broker`, secret-handle table, mediated-HTTP capability, response filter.
- **Builds on:** M21 `Dialer`/`Resolver`/`DenyDialer`, `Cap::Net`, M30 policy.
- **Tests:** capsule cannot read secret bytes (only a handle); scan guest memory
  → token never present; egress outside policy denied + audited; response filter
  drops disallowed fields.
- **Example:** a GitHub-search capsule using a scoped read-only token via broker.
- **Report:** broker trust model; how it closes the semantic-action gap.

---

## M33 — Capsule SDK (Python + JS) + `capsule build` toolchain

The adoption wedge. Authoring must be trivial and in a real language.

**M33.1 — The SDK.** A `@tool(...)` decorator that declares the manifest and
defines a typed JSON in/out handler.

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
versus a WASI-ported subset. The decorator's declared caps become the embedded
M29 manifest, by construction (round-trip tested). A **JS door** ships alongside
once M28 lands (QuickJS/Ant guest), so TypeScript tool authors are first-class.

**M33.2 — `capsule build`.** One command: take the tool + declared deps, freeze
the CPython (or JS) image + stdlib mount (M27), emit the M27 AOT cache, generate
the manifest from the decorator, and produce a **signed `.capsule`**. The author
never sees RISC-V.

**M33.3 — Reference capsules.** 3–5 shipped, signed: GitHub search (brokered),
PII-redact transform (no I/O), a pure-compute data validator, a webhook
normalizer, a CSV→JSON transform.

- **New:** Python SDK (pip pkg) + JS SDK; `capsule build`; capsule I/O ABI
  (JSON via stdin/argv → stdout, plus `declare_calls!` for structured calls).
- **Builds on:** M25.1/M27 CPython, M28 JS guests, `declare_calls!`, M29 signing.
- **Tests:** decorator caps == embedded manifest == enforced caps; each
  reference capsule runs end-to-end with only its declared caps; deny path on
  undeclared I/O; fuel budget enforced.
- **Report:** SDK guide + "why real CPython/JS, not a WASI subset."

---

## M34 — MCP gateway

Speak MCP; run a capsule per tool call. The distribution channel.

**M34.1 — The server.** New binary `risky-mcp-gateway`: an MCP server over
stdio and HTTP+SSE (JSON-RPC). `tools/list` is derived from registered capsule
manifests. `tools/call` spawns a **fresh CoW instance per call**
(`instantiate_sparse_from`), enforces effective caps (M30), runs the handler,
returns JSON, tears the instance down. Per-call reset by construction — call *N*
cannot see call *N−1* state.

**M34.2 — Identity, policy, approval.** OAuth/identity, per-tenant policy (M30),
optional human-in-the-loop approval rules, and the M31 audit chain per invocation.

**M34.3 — Code mode.** Accept an agent-generated capsule (signed by the tenant's
ephemeral key) and run it under the same per-call sandbox — the
freshly-generated-code case where a session VM is the wrong shape.

- **New:** `risky-mcp-gateway` bin; MCP JSON-RPC (stdio + HTTP/SSE); per-call
  scheduler; tenant/auth/approval hooks.
- **Builds on:** M17 CoW spawn, M30 policy, M31 audit, M32 broker, M33 capsules.
- **Tests:** MCP conformance (`tools/list`, `tools/call`, error shapes);
  per-call isolation (state-leak test); a prompt-injected tool cannot exceed
  fuel or reach an undeclared endpoint; concurrent calls; whole path audited +
  replayable.
- **Example:** end-to-end demo — agent → gateway → two capsules (one pure
  transform, one brokered GitHub read) with a signed audit log you can replay.
- **Report:** gateway architecture, MCP mapping, per-call-vs-per-session
  argument, threat model, composability (risky as the inner layer in a VM).

---

## M35 — Registry/marketplace, behavioral certification, hardening

**M35.1 — Signed registry.** `capsule push` / `capsule pull` with a **pull-time
policy gate**: refuse a capsule whose manifest exceeds local policy, or whose
signature/publisher isn't trusted. Version pinning; SBOM/provenance at pull.

**M35.2 — Behavioral certification.** Run a capsule against canary
credentials/files and adversarial inputs (M31 record + M32 broker), diff observed
vs declared behavior (M30 drift), and emit a **signed behavior report** embedded
back into the capsule (M29 provenance). The acquisition funnel for the runtime.

**M35.3 — Public assurance.** Extend `assurance.md` (Kani/TLA+/fuzz/property) to
the new permission grammar, audit chain, and broker; fuzz the capsule parser and
manifest deserializer to convergence; refresh `SECURITY.md`. Lean publicly on the
strong assurance story (Kani proofs, TLA+, ~97M fuzz executions).

- **Tests:** pull-time policy rejection; certification catches an over-privileged
  capsule; parser/deser fuzz clean; assurance map complete.
- **Report:** registry trust model + certification methodology.

---

## Cross-cutting deliverables (what "all the stuff" is)

- **Crates / binaries:** `risky-capsule` (format + sign/verify), a `broker`
  module (M32), `risky-mcp-gateway` (bin), the SDKs (Python pip package + JS).
- **CLI verbs:** `capsule sign | verify | inspect | build | check-policy |
  replay | push | pull`.
- **Examples:** capsule-sign/inspect; 3–5 reference capsules; the end-to-end
  gateway demo; the replay demo; the JS-guest workload matrix.
- **SDKs:** Python first (`@tool`, real CPython); JS/TS door once M28 lands.
- **Tests (standing):** property tests (`effective ⊆ manifest ∩ policy`); fuzz
  (capsule parser, manifest deser); Kani (permission grammar); replay
  bit-exactness; MCP conformance; per-call isolation; "secret never in guest
  memory"; JS bit-exact vs oracle.
- **Docs/reports:** format spec, permission grammar, audit schema, broker model,
  SDK guide, gateway architecture, threat model, updated `SECURITY.md` +
  `assurance.md`.

---

## Release plan — mapping the divergence to shippable cuts

Everything below (M18 onward) is **local and unpushed**; the standing gate before
*any* publish is: push `main`, get the 3-platform CI matrix green (never run),
then land the stack. The done work (M18–M27) is one linear stack on the
`milestones/m27-cpython-aot` tip and folds to `main` as tagged release points.

| Release | Ships | State |
|---|---|---|
| **v0.1.0** | **Embeddable sandbox foundation** — M11–M17, M13 capability sandbox (default-deny), M15 real MicroPython+QuickJS, hygiene (LICENSE/README/SECURITY) | On `main`, pending push+CI |
| **v0.2.0** | **OS surface + determinism + assurance** — M18 files, M19 threads, M20 signals, M21 net/poll, M22 assurance (Kani/TLA+/~97M fuzz), M23 gas; + verify-pass correctness fixes (RV64 `stat`, sparse+Cranelift fence, trace fuel) | Done, unreleased |
| **v0.3.0** | **Real CPython + optimizing tier (experimental)** — M24 Cranelift (flagged), M25.1 CPython 3.12, M26 perf (JALR IBC on by default; regions/hoist flagged), M27 hybrid AOT (flagged) | Done, unreleased |
| **v0.4.0** | **JS guests solid** — M28 (QuickJS parity + Ant bring-up) | Planned |
| **v0.5.0** | **Signed capsules + audit MVP** — M29 format/sign, M31 audit/replay, minimal stdio gateway (MVP slice) | Planned |
| **v0.6.0** | **Policy + broker + SDK** — M30 policy, M32 broker, M33 SDK + build + reference capsules | Planned |
| **v0.7.0** | **MCP gateway GA** — M34 gateway (per-call CoW, auth/policy/approval, code-mode) | Planned |
| **v0.8.0** | **Registry + certification** — M35 registry, behavioral cert, hardening | Planned |

Two cut-granularity notes:

- **v0.2 vs v0.3 split is optional.** They separate cleanly because v0.2 is
  *stable, on-by-default* and v0.3 is *experimental, feature-flagged* (Cranelift/
  AOT win only with wide compilation units — the honest M24/M26/M27 finding).
  With no external consumer forcing incremental cuts they could merge into one
  "v0.2.0 — everything since the foundation"; the split is recommended precisely
  to keep the stable-vs-experimental line visible.
- **1.0 lives in the product arc.** The capsule format (M29) and MCP surface
  (M34) are the public contracts. Freeze them at the v0.5/v0.7 boundaries; the
  first externally-supported GA is realistically **v1.0 = M34 gateway + M29
  format frozen**.

---

## Sequencing, MVP slice, critical path

**Critical path (product arc):** M29 (format+sign+serde manifest) → M31
(audit/replay) → M34 (gateway). M30 slots between M29 and M34; M32 and M33
parallelize once M29 lands; M35 trails. **M28 (JS guests) is upstream of the
whole arc** — it doesn't block the format work, but the SDK (M33) and the
addressable market both want it early, so it leads the product arc as v0.4.

**MVP slice — the smallest thing that proves the pitch (a subset of M29+M31+M34):**

1. Sign one capsule (M29.1–M29.3, ELF payload only, skip AOT/SBOM richness).
2. Minimal hash-chained audit log for one invocation (M31.1 only, no replay yet).
3. A stdio-only MCP gateway that runs one **pure-compute Python capsule** per
   `tools/call` with only its declared caps, emitting the audit log (M34.1).

That demo — *"a signed Python tool, spawned fresh per call, that can touch
nothing it didn't declare, with a tamper-evident record of everything it did"* —
is the five-design-partner conversation. If buyers immediately demand arbitrary
pip/npm, long-running processes, Docker, or shell, risky is the wrong engine for
that segment; if they want low-latency scoped tools/transforms/plugins, the fit
is unusually good.

---

## Blockchain-open invariants (the "don't foreclose" guardrail)

Not a milestone to build now — properties every milestone must preserve so the
consensus/VM path stays a licensing/grant option later:

- **Do not regress** gas metering, fuel exactness, or `ConsensusConfig`
  determinism (M23). The permission grammar and capsule format stay
  **profile-neutral**: `execution_profile: Consensus` is a first-class sibling.
- The **capsule content hash** (M29 canonical bytes) is a valid on-chain code
  commitment.
- **Record/replay = deterministic re-execution = the validator/witness
  primitive** (M31). Building it for audit gets the consensus primitive for free.
- Keep the **interpreter as a correctness oracle** (cross-engine agreement).

---

## Honest constraints & risks

- **Guest surface is RV64 Linux ELF; Python-first, JS next.** CPython 3.12,
  QuickJS, MicroPython run bit-exact today. M28 makes JS solid; **no Node.js
  guest** (V8/JSC continuous SMC is out of scope). Do **not** promise "run any
  npm/PyPI MCP server" — arbitrary native-extension compatibility isn't there.
- **Throughput lane.** ~5–20× slower than native on compute-heavy work. The lane
  is short-lived, policy-heavy, latency-sensitive calls where a 400 ms VM boot
  dominates the actual work. We lose any "run this 10-minute job" framing.
- **Not a hypervisor.** Compliance buyers who want a hardware boundary get risky
  as the fine-grained inner layer inside their container/VM, not a KVM
  replacement on day one.
- **Signing surface is new and security-critical.** The capsule parser and
  manifest deserializer are adversarial-input attack surface from day one — fuzz
  them as a definition-of-done gate.
- **Naming.** "SafeMCP" is taken; pick an ownable name after a trademark search.

## Definition of done for the arc

A tenant can: author a Python **or JS** tool with the SDK; `capsule build` it
into a signed artifact; publish it to a registry that refuses over-privileged
pulls; register it with the gateway; have an agent call it over MCP; watch it run
in a fresh microsecond-spawned sandbox that can touch only what it declared, with
the raw credential never in guest memory; and hand a security reviewer a
tamper-evident log they can **replay byte-for-byte**. And none of that has closed
the door on shipping the same artifact as a consensus capsule.
