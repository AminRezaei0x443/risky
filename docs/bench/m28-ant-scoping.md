# M28.2/M28.3 — Ant (antjs) bring-up: scoping + go/no-go

**Release:** v0.4.0 (`rc-0.4`). **Status:** scoped; **deferred as reach
research**. QuickJS (M28.1) is the product-grade JS guest.

## What Ant actually is

Cloned `github.com/theMackabu/ant` and read its build. Ant is **not** a small
embeddable JS engine like QuickJS — it is a full Node-class runtime built around
a fork of **MIR** (the write-once JIT we picked in the moonshot doc), with ~20
vendored dependencies fetched as Meson subprojects: BoringSSL, libuv, nghttp2,
c-ares, PCRE2, tlsuv, brotli, zlib-ng, LMDB, libffi, wasm-micro-runtime,
mimalloc, ada-url, double-conversion, yyjson, and more. Even the interpreter-only
configuration (`-Djit=false`) links the whole networking/TLS stack.

The interpreter path we wanted for M28.2 **does** exist as a first-class build
option (`meson setup -Djit=false -Dstatic_link=true`), and `-Djit=false` is
exactly "no guest codegen." So the *design* target is real; the problem is
getting it onto RISC-V.

## The blockers (measured on this host)

| Requirement | This host | Verdict |
|---|---|---|
| riscv64 as a supported Ant target | Platform list: Linux x64/aarch64 only | **not supported** — needs porting |
| C23 compiler for the riscv64 target (GCC ≥14 / Clang ≥18) | cached riscv64-musl GCC = **11.2.1**; host GCC 13.3.0; no clang | **missing** |
| Meson + Ninja | ninja only | meson missing |
| Zig ≥ 0.16 (package-manager component) | absent | missing |
| Node.js ≥ 22 + npm (generates bundled JS headers at build) | bun 1.3.14 only, no node/npm | missing |
| ~20 vendored deps cross-built to riscv64-musl | none | each a separate cross-build |

So M28.2 is blocked on four independent fronts: an unsupported architecture, an
absent C23 riscv64 toolchain, missing host build tools, and a large dependency
cross-compile surface (BoringSSL/nghttp2/PCRE2/MIR each non-trivial on riscv64).
This is a multi-day port, not a single milestone substep — and M28.3 (Ant + MIR
guest JIT) sits on top of it.

## Decision

**QuickJS is the product JS guest.** M28.1 proved it solid: 10/10 real-world
workloads bit-exact vs an independent RV64 emulator, including BigInt, regex,
typed-array FP, and Map/Set. quickjs-ng is a genuine, broadly spec-compliant
engine and a self-contained static binary with a *small* host-syscall surface —
which is a feature for the capsule product's mediated-syscall model, not a
limitation. That fully satisfies the arc's goal ("a solid JS guest so the M33 SDK
can offer a JS/TypeScript door").

**Ant is deferred as reach research** (M28.3 was always labeled a reach). It stays
the right target for the *guest-JIT* experiment specifically — MIR is write-once,
so it avoids the continuous-SMC problem of V8/JSC. Revisiting it needs, in order:

1. A C23-capable riscv64-musl toolchain (GCC ≥14 or Clang ≥18 + musl sysroot).
2. Meson/Ninja + Zig ≥0.16 + Node ≥22 on the build host.
3. An Ant riscv64 platform port (arch glue) upstream or local.
4. riscv64-musl cross-builds of the vendored deps (or `-Djit=false` + a trimmed
   dep set to shrink that surface).
5. Then M28.3: prot-honoring `mmap` + `Cap::CodeGen` + guest-W^X, with the RW→RX
   transition wired to the M17 SparsePages generation counter.

## M28 status

**Product-complete via QuickJS.** JS guest is solid and validated. The remaining
M28.1 tail (files/timers/async from JS) and the Ant reach are tracked but do not
gate the capsule product arc (M29+), which proceeds on `rc-0.5`.
