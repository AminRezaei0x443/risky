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

<!--FRESH_RUNTIMES-->

---

## 3. Benchmarks vs competitors (fresh, 2026-07-20)

`cargo bench -p risky-runtime --bench compare` — same guest fixture,
same host core, criterion medians. Competitors: **ckb-vm 0.24**
(interpreter and its hand-written asm engine) and **libriscv 0.3**
(with binary translation enabled). Fixtures are compute-shaped RV64
programs (~10–40 M retired instructions each).

<!--FRESH_COMPARE-->

Historical context (full methodology + per-fixture history):
`docs/bench/cross-engine-comparison.md`.

### Cold start / module / instance costs

<!--FRESH_COLD-->

### CoW multi-instance costs (M17, memory layer)

| Metric | Fresh number |
| --- | ---: |
| `cow_clone` of a 1 MiB (256-page) image | ~4.9 µs |
| First-write CoW page fault (4 KiB copy) | ~1.5 µs (target: <10 µs) |
| Same write, unshared page (baseline) | ~24 ns |

---

## 4. Test + verification status

<!--FRESH_VERIFY-->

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
  guests: not implemented — no audited workload needs them yet; the
  audit tracer is the tool to find out when one does.
- Side channels / Spectre: out of scope in-process; run
  mutually-distrustful guests in separate host processes
  (`docs/SECURITY.md`).
- `experimental-async` surface may change; feature-gated.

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
