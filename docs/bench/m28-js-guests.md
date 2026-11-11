# M28.1 — QuickJS solidity matrix

**Release:** v0.4.0 (branch `rc-0.4`). **Status:** M28.1 done; M28.2 (Ant
bring-up), M28.3 (Ant+MIR guest JIT), and the files/timers/async exercise remain.

## Goal

Make the JavaScript guest *solid* — the prerequisite for addressing the
TypeScript half of the MCP ecosystem in the capsule product (M33 SDK). QuickJS
already ran bit-exact in the M15.5 six-workload showdown, but had never been
stressed across the breadth of real JS a tool author actually writes. M28.1
widens that to ten diverse workloads and validates each against an independent
emulator.

## Method

The guest is `quickjs-ng` built static for RV64 (RVC + double-float ABI, 1.2 MiB).
Each workload runs as a `qjs -e <script>` guest under **risky-jit**, and the same
binary runs the same script under **qemu-riscv64** (an independent RV64 emulator).
Identical stdout on two independent emulators is strong evidence risky executes
qjs correctly — stronger than a single self-check, because a risky-side
translation bug would have to be exactly mirrored by qemu to escape detection.
Retired instructions and wall time come from risky's own counters; MIPS =
instr / wall.

Reproduce: `elfs/runtimes/js-matrix.sh` (needs the qjs guest —
`elfs/runtimes/build-runtimes.sh`).

## Result — 10/10 bit-exact

| Workload | subsystem stressed | match vs qemu | retired instr | MIPS |
|---|---|---|---:|---:|
| json | `JSON.parse`/`stringify` roundtrip | ✅ | 13.6 B | 235 |
| regex | `String.match` + capture groups | ✅ | 5.60 B | 259 |
| string | split/join/repeat/upper | ✅ | 1.50 B | 244 |
| typedarray | `Float64Array` + `Math.sin` dot products | ✅ | 5.43 B | 608 |
| sort | `Array.sort` w/ comparator, 100 k ints | ✅ | 0.96 B | 572 |
| closures | 1 000 live closures, 300 k calls | ✅ | 0.42 B | 516 |
| exceptions | throw/catch loop, 300 k | ✅ | 1.55 B | 220 |
| mapset | `Map`/`Set` insert/lookup, 200 k | ✅ | 4.65 B | 418 |
| bigint | `BigInt` factorial + squares mod p | ✅ | 0.20 B | 316 |
| mathfp | `Math.sqrt`/`sin`, 2 M iters | ✅ | 3.85 B | 369 |

**PASS = 10 / 10.** Every result — including BigInt arithmetic, regex capture
groups, typed-array FP, and floating-point `toFixed` output — is byte-identical
to qemu.

## Insights

- **QuickJS is solid under risky.** No divergence on any subsystem, including the
  ones most likely to expose ISA bugs: BigInt (wide-integer paths), typed-array
  + `Math` (F/D floating-point, where the M25 verify pass previously found a
  canonical-NaN class of issues in CPython), and regex (heavy pointer/branch
  code). These are far larger runs than M15.5 — `json` alone retires 13.6 billion
  instructions — so the correctness evidence is deep, not just smoke-level.
- **MIPS profile matches the CPython finding.** The tight numeric loops top out
  (typedarray 608, sort 572, closures 516) while allocation/helper-heavy code
  sits lower (json 235, exceptions 220, regex 259). Same lesson as M26/M27:
  throughput is gated by how much time is spent in the interpreter's
  allocator/helper crossings, not by codegen quality — which is exactly what the
  multi-exit-region and AOT tiers target.
- **No guest-compat bugs surfaced.** Unlike CPython (which needed four
  syscall/ABI fixes in M25 to even start), qjs is a self-contained static binary
  that stresses far fewer host syscalls, so it exercises the *engine* hard while
  keeping the OS surface small — a good property for the capsule product, where
  a small mediated syscall surface is a feature.

## What remains in M28

- **M28.1 tail:** exercise the M18–M21 surface from JS — file read/write via a
  mounted `HostDirFs`, `setTimeout`/virtual timers, and an async/event-loop
  workload — so the JS guest is validated against files/timers/poll, not only
  pure compute.
- **M28.2:** Ant (antjs.org) MIR interpreter-mode bring-up — cross-compile to
  riscv64-musl, run bit-exact. Real object model + GC + regex with zero guest
  codegen.
- **M28.3 (reach):** Ant + MIR JIT — the benign write-once guest-codegen
  experiment (prot-honoring `mmap` + `Cap::CodeGen` + guest-W^X, RW→RX as a
  block-cache-invalidation event).
- **Optional:** M27-style hybrid AOT for the qjs binary.

## M28.1.2 — quickjs-ng modern-feature validation

The JS guest is the **quickjs-ng** fork (`github.com/quickjs-ng/quickjs` @
`377a25e`), built static RV64 by `elfs/runtimes/build-runtimes.sh`. quickjs-ng is
the actively-maintained successor to Bellard's original QuickJS, with a broader
modern-JS surface — so beyond the compute matrix (M28.1), `js-modern.sh` checks
the ng-era language features run bit-exact under risky:

| Feature | result vs qemu |
|---|---|
| async/await + `Promise.all` | ✅ `20` |
| generators (`function*` / `yield`) | ✅ |
| `Proxy` get traps | ✅ |
| ES6 classes + `extends` | ✅ `49 343` |
| destructuring / spread / defaults | ✅ |
| `Symbol` + `WeakMap` | ✅ |
| optional chaining `?.` / nullish `??` | ✅ |
| `BigInt64Array` | ✅ |
| `Map` iterators + spread | ✅ |
| tagged template literals | ✅ |

**10/10 bit-exact.** Combined with M28.1's 10 compute workloads, quickjs-ng is
validated across 20 workloads spanning compute and the full modern language
surface — it is the product's JS guest, and it "fits" rc-0.4 as a first-class,
reproducible (`build-runtimes.sh`) engine.
