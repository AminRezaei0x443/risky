# risky v0.1.0 — release report

Date: 2026-07-20 · Branch: `feat/roadmap-m11-m17` → `release/v0.1.0-rc1`
· Verified on: Linux x86_64 (GitHub-hosted CI legs for Linux AArch64 /
macOS AArch64 pending — see "What still needs CI" at the end).

This is the complete picture of what risky ships at v0.1: the feature
inventory, fresh benchmark numbers (including against ckb-vm and
libriscv), and the state of the real-runtime integrations (MicroPython,
QuickJS).

---

## 1. What risky is

An embeddable, capability-sandboxed **RISC-V userspace VM** for Rust
hosts. One `Module` (parsed + predecoded ELF, shared JIT cache) spawns
many cheap `Runtime` instances; guests run under resource limits and a
default-deny syscall sandbox, interpreted or JIT-compiled.

### Execution engines

| Engine | What it is | Where |
| --- | --- | --- |
| `Reference` | Straightforward interpreter; the conformance oracle | every target |
| `Fast` | Predecoded-slot interpreter, batched limit checks | every target |
| `Jit` | Native baseline JIT: per-block codegen, block linking, inline memory fast paths, IR pipeline (CSE / DCE / load-forwarding) on the ALU/control subset | x86_64 + AArch64 |

- **ISA**: full RV64GC userspace — I/M/A/F/D/C + Zicsr (+ MRET/SRET/WFI
  for the test-runner mode). IEEE-754 exact-bit FP with canonical NaN
  semantics.
- **Conformance**: 18/18 upstream `riscv-tests` groups
  (`rv64ui/uc/um/ua/uf/ud`) green **per engine** — the JIT is
  conformance-tested independently, not just differentially.
- **Differential testing**: the same corpus + local fixtures run through
  all engines asserting identical outcomes and final CPU state.
- **W^X** everywhere the JIT runs: pages are written, then flipped RX
  (Linux `mprotect`; Apple Silicon per-thread protocol).

### Memory backends

| Backend | Model | Best for |
| --- | --- | --- |
| `ContigArena` | One contiguous host allocation, region-cache inline JIT fast path | single instances, top speed |
| `SparsePages` | 4 KiB pages in a BTreeMap, inline page-walk JIT fast path, **copy-on-write clones** | high guest addresses, many instances |

CoW multi-instance (M17): `Runtime::instantiate_sparse_from` spawns
from a template without copying page bytes; the first write to a shared
page copies just that page. The JIT store path is CoW-safe on every
arch (shared pages never advertise W to emitted code).

### Sandbox

- **Default-deny capabilities** (`Caps::empty()` is the default):
  `Cap::{Mem, File, Net, Spawn, Time, Rng, Cycles}`. Boundary-crossing
  syscalls are gated; `openat` is **path-scoped** against granted
  patterns (exact / prefix / glob).
- **Manifest validation** at instantiate — kind **and scope**
  subsumption (path coverage, range containment, ops subsets, budget
  comparison). Unsatisfied manifests fail before the guest runs.
- **Soft or hard denial**: `-EPERM` to the guest by default;
  `halt_on_cap_deny` (or a custom `Mediator` returning
  `CapDecision::Halt`) aborts the run with `RunOutcome::Halted` before
  the syscall executes.
- **Limits**: instructions, syscalls, output bytes, wall deadline,
  cross-thread cancellation — cumulative across calls, resettable.
- **Audit**: `Tracer::{on_syscall(nr, args), on_cap_check, on_limit,
  on_block_compile, on_jit_dispatch}`; `SyscallAudit` / `risky run
  --audit` print a plugin's exact syscall surface.
- Threat model + guarantees: `docs/SECURITY.md`.

### Embedding surface

- `Runtime::builder()` fluent construction; four terminals cover the
  handler × backend matrix.
- **Typed guest calls**: `typed_call` + `declare_calls!` — integer
  types with RV64 sign/zero-extension, `&[u8]`/`&str` marshalled
  through host-driven mmap with LIFO reclaim.
- `Module: Send + Sync` (shared JIT cache — one thread's compiles are
  every thread's warm blocks); `Runtime: Send`.
- Snapshots (`snapshot` / `reset` / `instantiate_from`) for ContigArena;
  CoW spawn for SparsePages.
- **OnDisk code cache** (opt-in): compiled blocks persist keyed by
  module SHA-256 + JIT version + arch + OS + cache ABI + backend;
  warm loads skip compilation (same-process reuse in v0.1).
- `.risky` pre-laid-out format: `Module::to_risky`/`from_risky`,
  version-tagged, ~1.0× ELF size.
- Experimental (feature-gated) async: `run_slice` / `run_async` /
  `call_async`, runtime-agnostic cooperative slicing.
- CLI: `risky run <elf> [--engine ref|fast|jit] [--audit] [-- args…]`,
  `risky test <elf>` for riscv-tests binaries; prints instructions,
  wall time, and MIPS.

---

## 2. Real runtime integrations — MicroPython & QuickJS

Two upstream interpreters, cross-compiled to **static RV64 Linux**
ELFs (musl toolchain, `elfs/runtimes/build-runtimes.sh`), run under
risky's stock `LinuxLike` handler on all three engines:

| Runtime | Source | Size | Status |
| --- | --- | ---: | --- |
| MicroPython (unix `minimal`) | github.com/micropython/micropython | 138 KiB | runs, exact output |
| QuickJS (`qjs`, quickjs-ng) | github.com/quickjs-ng/quickjs | 1.18 MiB | runs, exact output |

- Correctness spot-checks are **bit-exact**: arithmetic, stdlib
  (`sorted`, `dict`, `JSON.stringify`, `.map/.reduce`), real FP
  (`Math.sqrt(2)` → `1.4142135623730951`), dates, `Math.random()`,
  `sys.version`.
- **Syscall surface, audited**: MicroPython touches 9 syscalls, QuickJS
  10 — zero ENOSYS failures, zero capability denials needed. risky's
  existing surface runs real Python and JS as-is.
- The only gap the integrations surfaced was **ISA, not syscalls**:
  QuickJS emits compressed FP load/store (`c.fld/fsd/fldsp/fsdsp`) on
  every FP spill; risky's RVC decoder stubbed those — found by the
  audit tracer, fixed in M16.3, conformance stayed green.
- Repro: `tests/real_runtimes.rs` (asserted under all engines in CI),
  or by hand:

```console
$ risky run elfs/runtimes/qjs --engine jit --mem 805306368 -- -e "console.log(40+2)"
$ risky run elfs/runtimes/micropython --engine jit -- -c "print(6*7)"
```

### Fresh performance (2026-07-20, this host)

| Runtime / workload | retired instr | ref | fast | **jit** | jit speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| MicroPython `fib(25)` | 226.5 M | 5277 ms · 42.9 MIPS | 2808 ms · 80.6 MIPS | **549 ms · 412 MIPS** | **9.6× / 5.1×** |
| QuickJS `fib(30)` | 1858.8 M | 41 964 ms · 44.3 MIPS | 23 280 ms · 79.8 MIPS | **2899 ms · 641 MIPS** | **14.5× / 8.0×** |

(Speedup columns: jit vs reference / jit vs fast interpreter. Measured
via the release CLI — `risky run --engine {ref|fast|jit}` — one x86_64
core; instruction counts are exact and identical across engines.
Consistent with the M15 report's numbers within run-to-run variance on
this shared host; single-shot wall-clock runs, not criterion medians.)

### Post-v0.1 validation: real CPython 3.12

The M25 follow-through now runs a 24 MiB static RV64GC **CPython
3.12.3** with its stdlib behind `HostDirFs`. Five pinned-core samples
per workload show risky/jit at **325 MIPS on `fib(28)`** and **333 MIPS
on `sum(range(2M))`**, respectively 7.5× and 7.8× faster than the
reference engine. The same experiment covers ref/fast/jit,
JIT+Cranelift, and libriscv's interpreter/BT paths; methodology,
required competitor workarounds, the 653.7s first-translation cost,
and all 150 raw samples are in `docs/bench/m25-cpython-bench.md`.

### Real runtimes vs competitor emulators (11-workload suite)

`docs/bench/real-runtimes-showdown.md` runs both runtimes through the
competitor emulators too, on 11 workloads (recursion, loops,
dict/object churn, sort, string work, real FP). Headlines:

- **risky is the only engine that runs all 11** — ckb-vm cannot load
  either binary (4 MiB fixed address space, no F/D), and libriscv's
  default Linux emulation aborts on the two allocation-heavy QuickJS
  workloads (guest OOM-abort). Coverage is the moat for the plugin
  use case.
- Where libriscv-bt runs it is 2.3–4.9× faster than risky-jit — at
  the cost of **7¼ minutes of blocking host GCC** (measured: 435 s)
  the first time it sees the 1.18 MiB qjs binary (28 MB of emitted C;
  cached thereafter). risky JIT-compiles lazily, in-process, ~70 ms
  cold for qjs startup.
- risky and libriscv agree on retired instruction counts within
  ~0.01 % on every workload — strong cross-validation of both
  implementations.

---

## 3. Benchmarks vs competitors (fresh, 2026-07-20)

`cargo bench -p risky-runtime --bench compare` — same guest fixture,
same host core, criterion medians. Competitors: **ckb-vm 0.24**
(interpreter and its hand-written asm engine) and **libriscv 0.3**
(with binary translation enabled). Fixtures are compute-shaped RV64
programs (~10–40 M retired instructions each).

Median wall time per fixture (lower is better):

| Fixture | risky/fast | **risky/jit** | ckb-vm/interp | ckb-vm/asm | libriscv/bt |
| --- | ---: | ---: | ---: | ---: | ---: |
| `loop_int` | 11.10 ms | **2.50 ms** | 19.33 ms | 6.33 ms | 0.54 ms |
| `loop_branch` | 3.35 ms | **0.70 ms** | 7.03 ms | 2.03 ms | 0.21 ms |
| `memcpy` | 5.32 ms | **0.61 ms** | 11.60 ms | 1.34 ms | 0.37 ms |
| `fib` | 157.9 ms | **23.8 ms** | 228.1 ms | 27.6 ms | 6.4 ms |
| `sha256_1mib` | 588.7 ms | **36.0 ms** | 1163.5 ms | 94.1 ms | 14.0 ms |
| `base64_decode` | 122.5 ms | **11.7 ms** | 202.7 ms | 34.2 ms | 3.2 ms |
| `string_scan` | 286.7 ms | **24.8 ms** | 621.7 ms | 75.2 ms | 7.8 ms |

Reading the table:

- **risky/jit beats ckb-vm's asm engine on all seven fixtures** —
  1.2× on `fib`, 2.2–3.0× everywhere else. This reverses the May 2026
  (M6-era) result, where ckb-asm led risky/jit on the same-host
  comparison (then Apple Silicon, now Linux x86_64 — each table is
  same-host relative); block linking, the inline memory fast paths,
  and the IR pipeline closed the gap and then some.
- **risky/fast beats ckb-vm's interpreter 1.4–2.2×** on every fixture
  (predecoded slots + batched limit checks).
- **libriscv with binary translation remains the ceiling** — 1.6–4.6×
  faster than risky/jit. It compiles whole programs to host code
  ahead of execution; risky's baseline per-block JIT keeps cold-start
  and memory costs low instead. Closing toward it (regalloc'd IR
  backend, more fusion) is the stated post-0.1 perf roadmap.
- risky numbers include full sandbox semantics (bounds/perm checks on
  every access, cumulative limit checks every 256 instructions).

### How the competitors execute (what the numbers buy)

The comparison is only meaningful with the execution models on the
table:

- **ckb-vm** (interp + asm): pure-Rust interpreter and a hand-written
  x86_64/aarch64 assembly dispatch loop. No JIT, no F/D extension
  (RV64IMC+A+B), fixed 4 MiB guest address space — built for
  blockchain-consensus scripts, not Linux userspace binaries (it
  cannot load MicroPython or QuickJS at all).
- **libriscv (binary-translation build)**: ahead-of-time whole-program
  translation — it *emits the guest program as C source* (28 MB for
  the 1.18 MiB qjs) and **shells out to the host C compiler**
  (`popen("cc -O2 -std=c99 -fPIC -shared …")`), then `dlopen`s the
  resulting shared object and patches it into its dispatch tables.
  Measured cost: 435 s of blocking wall time the first time it sees
  qjs; cached afterward as world-readable `.so` files in
  `/tmp/rvbintr-<CRC32>`. Upstream also has an embedded-libtcc mode
  (in-process, no subprocess) and background live-patch translation,
  but the Rust wrapper compiles both out (`build.rs` hardcodes
  `#undef RISCV_LIBTCC`). Two deployment consequences: the sandbox
  host needs a **C toolchain at runtime**, and it executes code
  produced by an unsandboxed compiler subprocess through a
  world-writable temp directory — the same cache-trust class we
  document for risky's OnDisk cache in `docs/SECURITY.md`, with a
  larger surface. (Code pointers: `lib/libriscv/tr_emit.cpp`,
  `tr_translate.cpp`, `tr_compiler.cpp` in the vendored
  `libriscv_sys` sources; details in
  `docs/bench/real-runtimes-showdown.md`.)
- **risky/jit**: lazy per-block baseline JIT, fully in-process — no
  external compiler, no temp files, W^X code pages, opt-in OnDisk
  cache keyed by module hash + JIT version + arch/OS/ABI. qjs starts
  ~70 ms cold.

Historical context (full methodology + per-fixture history):
`docs/bench/cross-engine-comparison.md`.

### Cold start / module / instance costs

| Metric | Fresh number | Note |
| --- | ---: | --- |
| `one_shot` musl hello, ref / fast | 558 µs / 541 µs | parse + instantiate + run |
| `one_shot` musl hello, jit (cold compile) | 1.92 ms | dominated by codegen |
| `one_shot` jit, OnDisk cache reload | 1.29 ms | ≤ 1.5 ms target: **met** |
| `one_shot` jit, in-process cache reuse | 552 µs | the many-invocations steady state |
| `Module::from_elf` (musl hello) | 313 µs | parse + predecode |
| `Runtime` instantiate only (small fixture) | 13.3 µs | per-instance cost, ContigArena |
| CoW spawn, 1 MiB SparsePages image | ~4.9 µs | `instantiate_sparse_from` memory layer |
| CoW first-write page fault (4 KiB) | ~1.5 µs | target < 10 µs: **met** |

### CoW multi-instance costs (M17, memory layer)

| Metric | Fresh number |
| --- | ---: |
| `cow_clone` of a 1 MiB (256-page) image | ~4.9 µs |
| First-write CoW page fault (4 KiB copy) | ~1.5 µs (target: <10 µs) |
| Same write, unshared page (baseline) | ~24 ns |

### On the targets themselves

Most of the absolute targets above (1.5 ms warm start, <10 µs CoW
fault) were implementation-derived and are now audited in
`docs/bench/targets-methodology.md` — including what v0.2 targets
should look like instead (use-case budgets, p50/p99, same-host
competitor-relative gates, criterion baseline regression gates in CI).

---

## 4. Test + verification status

Fresh local verification (2026-07-20, Linux x86_64, stable rustc):

| Check | Result |
| --- | --- |
| `cargo test --workspace` (debug) | **242 passed, 0 failed** |
| `cargo test --workspace --release` | **242 passed, 0 failed** |
| `cargo test -p risky-runtime --features experimental-async` | 159 passed, 0 failed |
| `cargo clippy --workspace --all-targets` (pedantic set) | 0 warnings |
| `RUSTDOCFLAGS=-Dwarnings cargo doc` (both feature configs) | clean |
| Compiler warnings | 0 |

Verified locally (Linux x86_64):

- Full workspace test suite, debug **and** release.
- `experimental-async` feature test suite.
- Conformance: 18/18 upstream groups × 3 engines; differential runner.
- Real-runtime integration tests (MicroPython + QuickJS × 3 engines).
- `cargo clippy --workspace --all-targets` (pedantic set) and
  `RUSTDOCFLAGS=-Dwarnings cargo doc` in both feature configs.

## 5. What still needs CI (blocked on remote access)

Everything below is *written* and expected green, but has never run on
GitHub-hosted runners — the repo has no pushed refs yet:

1. **Push** `main` + `release/v0.1.0-rc1`; the existing
   `.github/workflows/ci.yml` matrix covers Linux x86_64, Linux
   AArch64, macOS AArch64 (JIT tests, focused runtime tests, bench
   compile smoke, OnDisk cache reuse).
2. **AArch64 legs** — the only local host is x86_64. Specifically
   unverified on real aarch64 hardware: the M17.4 CoW store-path fix
   under the aarch64 inline-store JIT (unit-tested at the memory
   layer; the masking is arch-independent by construction), and the
   `.jit.sparse` bench variants.
3. **Cross-host long-bench ratios** (macOS/AArch64 vs Linux x86_64)
   for the M11.6 signoff table.
4. CI hardening items postponed in M11: release-mode leg, fixture
   builds, run-not-just-compile bench smoke.

## 6. Known limitations (documented, deliberate)

- x86_64 JIT is at **correctness** parity with AArch64, not perf
  parity — the IR backend still spills to stack slots; a real
  register allocator is future work.
- OnDisk cache reuse is same-process in v0.1 (cross-process needs
  helper-address relocation; folded into the `.risky` pre-compiled
  blocks plan).
- `.risky` does not speed Module construction (measured: parse +
  predecode is already cheap); its value is as a distributable and
  the future carrier of pre-compiled JIT blocks.
- Threading (`clone`/`futex`), signals, and epoll-style async I/O in
  guests: not implemented — no audited workload needs them yet. The
  post-0.1 plan for this surface (with the sandboxing design) is
  `docs/roadmap-m18-m21.md`.
- Side channels / Spectre: out of scope in-process; run
  mutually-distrustful guests in separate host processes
  (`docs/SECURITY.md`).
- `experimental-async` surface may change; feature-gated.

Post-0.1 direction is planned in `docs/roadmap-m18-m21.md` (syscalls /
threading / I-O) and `docs/roadmap-m22-m24.md` (assurance & formal
verification, consensus-grade gas metering, an optimizing Cranelift
JIT tier). The gas and Cranelift plans are each backed by a committed
probe (`tests/gas_probe.rs`, `lab/cranelift-draft/` +
`docs/bench/cranelift-draft.md`). The north-star target — real
CPython and a production JS engine (incl. hosting their own JITs) — is
`docs/roadmap-m25-moonshot.md`.

## 7. Release checklist state

- [x] All milestone leftovers closed or explicitly deferred with
      rationale (M12.11, M13.8, M17.3, M17.4 closed this pass).
- [x] Version 0.1.0, dual MIT/Apache-2.0 license files, README,
      CHANGELOG, SECURITY.md current.
- [x] Zero compiler warnings on stable; clippy pedantic clean; docs
      build with `-Dwarnings`.
- [x] Full local test matrix green (debug, release,
      experimental-async).
- [x] Fresh benchmarks captured on this host (sections 2–3).
- [x] `release/v0.1.0-rc1` branch cut.
- [ ] CI matrix green on GitHub-hosted runners (needs repo access).
- [ ] Tag `v0.1.0` after CI signoff.
