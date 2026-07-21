# Roadmap M11 → M17 — embeddability trajectory

Captured 2026-05-26 after M10 (full RV64GC ISA coverage on both
memory backends, native FP arithmetic, IR pipeline with CSE / DCE
/ load-fwd). The historical milestones M7→M10 land in
`docs/roadmap-m7-m10.md`; this doc picks up where that left off.

## Where we are (end of M10)

- Full RV64GC JIT coverage (I/M/A/F/D/C + Zicsr + MRET/SRET) on
  AArch64.
- Both memory backends shipped: `ContigArena` (region cache) and
  `SparsePages` (inline page-walk).
- IR pipeline (`lower → cse → dce → compile_ir`) covers the
  M8.3.2 + M10.1 ALU subset; A-ext, FP, CSR still bypass IR but
  emit natively in the direct path.
- 6/6 upstream conformance groups (`rv64ui/uc/um/ua/uf/ud`) green
  through the JIT.
- Single-host-thread. Single-instance per `Runtime`. No persistent
  cache. AArch64-only.

## Strategic shape: ship a Rust-embeddable sandbox

The next direction comes from a concrete downstream consumer:
**safeMCP plugins in an upstream agentic framework**. That use
case shapes every milestone below:

- Plugins live in-process with the host — so the library API has
  to be ergonomic for embedding in Rust projects.
- Plugins run with mediated I/O — so the sandbox has to be
  **fine-grained**, capability-based, not just "all syscalls
  permitted by `LinuxLike`".
- Plugins are spawned often (per agent action / per chain step) —
  so cold-start cost matters. Serverless-style workloads benefit
  from a pre-laid-out binary format.
- Plugins are written in scripting languages — a *tiny* JS and a
  *tiny* Python runtime running on top of risky validate the
  whole stack end-to-end.
- Plugins may run on x86_64 servers — multi-arch matters.

Three orthogonal axes pull the schedule:

1. **Breadth** — multi-arch (M11) so the library actually runs
   where users deploy.
2. **Embeddability** — library API (M12), capability model
   (M13), restricted-ELF cold-start (M14).
3. **Validation** — real workloads (M15) which surface syscall
   gaps (M16); scale (M17) for many-plugin scenarios.

## Carry-forward: M10 optimization leftovers

The M10 follow-ups are all *speculative without a profile signal*
— they land if and when a workload demands them, not on a fixed
schedule:

| Loose end                                 | Lands in           | Why                                                            |
| ----------------------------------------- | ------------------ | -------------------------------------------------------------- |
| A-ext / CSR IR coverage                   | opportunistic      | Only helps if a profile shows ptr-math around atomics is hot   |
| Native FCVT family                        | opportunistic      | Saturation semantics need per-op fix-up; depends on FP profile |
| Native FsgnjS + FMIN/FMAX (NaN-box check) | opportunistic      | Requires inline NaN-box read check; marginal win               |
| Fence/Ecall as proper Terminators         | opportunistic      | Mostly a code-organization win                                 |

---

## M11 — x86_64 backend + OnDisk code cache

**Goal:** the JIT runs on x86_64 hosts with feature parity to the
AArch64 backend, and compiled blocks survive process restarts via
an on-disk cache.

This is the old M9 scope from `docs/roadmap-m7-m10.md`, renumbered
after M10 ISA coverage took priority over multi-arch/cache work.

**Deliverables:**

- **x86_64 baseline JIT** in `risky-jit/src/x86_64.rs`. Same
  scratch / pinned register strategy (adapted to x86_64's tighter
  15-GPR integer set), same prologue/epilogue shape, same
  region-cache inline fast path. The IR pipeline (M8.3) is
  arch-agnostic — only the codegen backend is new.
- **x86_64 W^X** via Linux `mprotect` flip (Apple Silicon's
  per-thread W^X protocol is AArch64-specific). Windows out of
  scope.
- **x86_64 helpers** mirroring `helpers.rs`: load/store/AMO/FP
  dispatch, all generic over `M: GuestMemory` so the existing
  ContigArena/SparsePages split carries over.
- **OnDisk code cache** — persist `Module → Vec<CompiledBlock>`
  to disk keyed by SHA-256 of module bytes. On next
  `Module::from_elf`, check cache; if hit, mmap compiled blocks
  back. Format: framed binary, version-tagged. Invalidate on JIT
  version bump.
- **Multi-arch CI matrix** — GitHub Actions: macOS aarch64, Linux
  aarch64, Linux x86_64. All three run full conformance + bench
  sanity pass.

**Subphase status:**

| Phase | Status | Scope | Not done / skipped reason |
| --- | --- | --- | --- |
| M11.1 — Backend scaffold | Done | `risky-jit/src/x86_64.rs`, host-arch backend selection, x86_64 executable-memory / W^X plumbing, and smoke blocks proving emitted code can run. | RV64 block codegen intentionally out of scope; this phase only proved the backend shell and executable-memory path. |
| M11.2 — Integer baseline JIT | Done | Prologue/epilogue, register mapping, ALU/control-flow/JAL/JALR, block linking, and integer differential tests. | SparsePages and helper-heavy RV64GC ops intentionally stayed on fallback/runtime paths until M11.3. |
| M11.3 — Memory + helper parity | Done | x86_64 helper-call path for ContigArena and SparsePages load/store, AMO, FP, CSR, WFI, MRET, and SRET dispatch. | ContigArena region-cache inline load/store fast path deferred because correctness parity and SparsePages enablement were the gating risk. |
| M11.4 — ContigArena inline path + IR / optimizer parity | Done | x86_64 region-cache inline load/store fast path plus a conservative stack-slot `compile_ir` backend for ALU/control-flow optimized blocks. | Full optimizer/perf parity still needs x86_64 register-allocation tuning and broader IR op coverage; unsupported IR shapes fall back to the direct emitter. |
| M11.5 — OnDisk cache | Done | Versioned persistent cache keyed by module hash + JIT version + host arch + host OS + cache ABI, with reload into executable mappings and documented invalidation rules. | SparsePages private JIT caches remain intentionally non-persistent until the cache key is split by memory backend. Warm-cache performance signoff is covered by M11.6. |
| M11.6 — CI + bench signoff | **Not signed off** (2026-06-24 correction) | Added a GitHub Actions native-JIT matrix for Linux x86_64, Linux AArch64, and macOS AArch64, focused runtime/JIT tests, benchmark compile smoke, process-local OnDisk cache reuse, exact-byte SHA memoization, and local Linux x86_64 long-bench measurements after building the RV64 fixtures. | The original warm-cache "signoff" was a benchmark artifact: it kept the producer `Module` alive, so it timed in-process registry reuse, not a disk reload. Corrected numbers (`docs/bench/m11-x86_64-backend.md`): a **true cold start with the cache is ~4.8 ms — slower than the ~2.7 ms recompile baseline**, so the ≤ 1.5 ms target is **NOT met** (per-load SHA-256 over the module dominates). Separately, the differential JIT suite **`SIGSEGV`s in release** on x86_64 (debug passes), and the conformance suite runs only Ref+Fast — so "conformance green" is **NOT met**. CI runs debug-only and builds no fixtures, so most focused tests skip. Cross-host ratio still has no macOS/AArch64 data. |

**Subphase details:**

- **M11.1 — Backend scaffold (done).** Add `risky-jit/src/x86_64.rs`,
  host-arch backend selection, x86_64 executable-memory / W^X
  plumbing, and tiny smoke blocks that prove emitted code can run.
- **M11.2 — Integer baseline JIT (done).** Bring up prologue/epilogue,
  register mapping, ALU/control-flow/JAL/JALR, block linking, and
  differential tests for the integer subset.
- **M11.3 — Memory + helper parity (done; inline fast path deferred).**
  Ship the x86_64 helper-call path for ContigArena and SparsePages
  load/store, AMO, FP, CSR, WFI, MRET, and SRET dispatch so RV64GC
  conformance can run on x86_64. The ContigArena region-cache inline
  load/store fast path is not done in this slice; it is carried into
  M11.4/M11.6 because correctness parity and SparsePages enablement
  were the gating risk.
- **M11.4 — ContigArena inline path + IR / optimizer parity (done; perf
  tuning deferred).** Port the x86_64 region-cache inline load/store fast
  path and add a stack-slot `compile_ir` backend for ALU/control-flow
  optimized blocks. Unsupported memory-heavy or complex IR shapes fall
  back to the direct emitter; x86_64-specific regalloc and broader IR
  coverage remain follow-up performance work.
- **M11.5 — OnDisk cache (done; perf signoff deferred to M11.6).** Ship the
  versioned persistent cache format, keyed by module hash + JIT version
  + host arch + host OS + cache ABI. Reload cached blocks into executable
  mappings during `Module::from_elf`; treat missing, corrupt, stale, or
  mismatched files as cache misses. The persisted payload is normalized
  so block-link pool entries are re-materialized with the current
  process's `jit_exit_to_runtime` address. SparsePages private JIT
  caches are deliberately not persisted in this slice because the
  runtime still uses a separate backend-specific cache there. The cache
  path avoids recompilation on warm reload; local performance signoff
  lands in M11.6.
- **M11.6 — CI + bench signoff (NOT signed off — 2026-06-24 correction).**
  Added the Linux x86_64 / Linux AArch64 / macOS AArch64 CI matrix with
  focused native-JIT tests and benchmark compile smoke, and the local
  Linux x86_64 long-bench measurements. The warm-cache claim was withdrawn:
  the benchmark kept the producer `Module` alive, so `from_ondisk` returned
  the rehydrated cache from the process-local registry and never called
  `disk.load()` — it measured in-process reuse, not a cold start. Corrected
  measurement: a true cold start with the cache is **~4.8 ms**, *slower* than
  recompiling from scratch (**~2.7 ms**), because the per-load SHA-256 over
  the 1 MiB module dominates; the ≤ 1.5 ms target is **not met**. The
  long-bench ContigArena JIT speedups over the fast interpreter are real and
  unaffected. Open blockers before signoff: (1) **[FIXED]** the differential
  JIT suite `SIGSEGV`'d in release on x86_64 — an `imm8` stack-frame overflow
  in the IR prologue (`sub rsp, 0x88` decoding as `sub rsp, -120`); fixed, and
  the suite now passes in debug and release; (2) conformance is checked only by
  the differential diff, not an independent JIT pass (`upstream_riscv_tests.rs`
  runs only Ref+Fast); (3) CI runs debug-only and builds no RV64 fixtures, so
  most focused tests skip vacuously — and being debug-only it would not have
  caught (1); (4) cross-host AArch64/macOS long-bench data still missing;
  (5) the Criterion `.jit.sparse` variant remains AArch64-only; (6) cold-start
  cache perf is documented-not-optimized (deferred to the M14 `.risky` format).

**Success criteria** (status verified 2026-06-24):

- ⚠️ **Partially met.** 109/109 upstream conformance × 3 engines × 2 arches
  all green. The release-mode JIT `SIGSEGV` (an `imm8` stack-frame overflow)
  is now **fixed**, and the differential runner agrees ref/fast/JIT on the
  rv64u* corpus in both debug and release on x86_64. Still open: the
  conformance suite (`upstream_riscv_tests.rs`) runs only Ref+Fast — the JIT
  is exercised only by the differential diff, so add an independent JIT
  conformance pass; and the aarch64 arch leg has not been run.
- ❌ **NOT met.** Cold-start `musl_hello` with warm cache ≤ 1.5 ms. Corrected
  measurement is **~4.8 ms** — above the target and above the ~2.7 ms
  recompile baseline; the cache currently *regresses* cold start because the
  per-load SHA-256 over the module is the dominant cost. (The ~602 µs once
  reported here measured in-process registry reuse, not a cold start.)
- ⚠️ **Unverified.** Linux x86_64 within 20-30% of macOS aarch64 on long
  benches. No macOS/AArch64 long-bench data exists yet; deferred to the
  GitHub-hosted matrix.
- ✅ **Met.** OnDisk cache format documented; forward-compat policy spelled
  out (hash module bytes + JIT version string; invalidate on mismatch).
  Implemented in `risky-runtime/src/jit.rs` (magic `RSKJITC1`, versioned
  header, mismatch → miss).
- ✅ **Met (as a gating caveat).** x86_64 helper parity alone is not a perf
  signoff: the ContigArena inline memory fast path landed in M11.4, and the
  doc correctly still refrains from claiming AArch64-optimized-tier parity
  (no x86_64 IR register allocator yet; memory/div/indirect shapes fall back
  to the direct emitter).

**Is the x86_64 JIT "done" relative to AArch64? — No: correctness parity,
not performance parity.**

- **Correctness: at parity.** With the release `SIGSEGV` fixed, the x86_64
  JIT runs the full RV64GC surface (I/M/A/F/D/C + Zicsr + MRET/SRET, both
  ContigArena and SparsePages) and agrees with ref/fast across the rv64u*
  differential corpus in debug and release. Helper parity and the ContigArena
  inline memory fast path landed (M11.3/M11.4).
- **Performance: NOT at parity.** AArch64 has a real host-register allocator
  for the IR tier; x86_64 has only the M11.4 **stack-slot** backend — every
  SSA value spills to an 8-byte stack slot (every op is load-from-slot →
  compute → store-to-slot, as the `rv64ui-p-or` disassembly shows). And the
  IR backend only accepts ALU + direct branch/jump shapes: **loads, stores,
  div/rem, high-multiply, and indirect jumps all fall back to the direct
  emitter** (`compile_ir_for`/`emit_ir_op` return `None`). So memory-heavy and
  divide-heavy blocks get no IR optimization on x86_64 at all.
- **Coverage gaps vs AArch64.** SparsePages JIT correctness on x86_64 is
  covered only by `risky-jit` unit tests (the `sparse_runtime` JIT tests are
  aarch64-gated); the `.jit.sparse` Criterion variant is aarch64-only; and no
  macOS/AArch64-vs-x86_64 cross-host ratio has been measured.
- **Verdict.** x86_64 is a *correct, shippable* second backend but a
  *performance tier behind* AArch64. "Done" in the M11 sense (multi-arch
  correctness + OnDisk format) — **not** "done" as a perf-equal peer. Closing
  the gap needs an x86_64 IR register allocator and IR coverage for
  memory/divide ops; until then x86_64 optimized-tier blocks lean on the
  direct emitter. Rename the M11.4 "optimizer parity" wording accordingly.

**Risks:**

- Trace optimizer interactions with two arches: regalloc
  heuristics tuned for AArch64's 31 GPRs may mis-fit x86_64's 15
  (RSP excluded). Per-arch tuning expected.
- OnDisk cache invalidation is famously hard. Conservative —
  hash both inputs, never accept partial matches, defer cross-
  arch sharing.
- W^X protocols differ between OSes. Apple Silicon, Linux x86_64,
  Linux aarch64 each have distinct conventions; the trampolines
  that toggle page protections need to be per-platform.

---

## M12 — Production embedding API

**Goal:** `risky` is a polished library crate that downstream
Rust projects can depend on. The first consumer is safeMCP
plugins in an upstream agentic framework — so the surface
prioritizes that use case.

**Progress:**

- **M12.1 — Call-via-JIT + config builder + plugin example (done).**
  - `Engine` enum (`Reference`/`Fast`/`Jit`) + `RuntimeConfig.engine`
    (default `Engine::best()`: Jit on native-JIT hosts, Fast elsewhere).
  - `RuntimeConfig` fluent setters: `with_engine`, `with_limits`,
    `with_argv`, `with_envp`, `with_mem_size`.
  - `Runtime::run_engine()` dispatches on `cfg.engine`. `Runtime::call`
    now routes through it (was hard-wired to the reference interp) and
    is generic over handler `H` + backend `M` — previously
    `LinuxLike`+`ContigArena` only. The native-JIT path reaches the
    backend-specific `run_jit` via a sealed `JitBackend` trait
    (impl'd for `ContigArena` + supported `SparsePages` paths); a
    `cfg`-gated non-native-JIT impl falls back to the fast interpreter.
  - `examples/mcp-plugin/`: load plugin ELF → parse `Module` once →
    instantiate sandboxed `Runtime` → `call` exported symbols →
    engine-agreement check + instruction-limit enforcement demo.
  - `call_api` test gains an engine-matrix case asserting all three
    engines return identical results.

- **M12.2 — Observability hooks (done).**
  - `Tracer` trait (`crate::tracer`) with no-op-default methods:
    `on_block_compile(pc, ops)`, `on_jit_dispatch(pc, hit)`,
    `on_syscall(nr)`, `on_limit(which)`. `Send + Sync` so one tracer
    can serve many instances of a `Module`.
  - `RuntimeConfig.tracer: Option<Arc<dyn Tracer>>` (off by default) +
    `with_tracer` fluent setter; manual `Debug` on `RuntimeConfig`
    since `dyn Tracer` isn't `Debug`.
  - Wired into all engines: `on_limit` at every limit-check site
    (`run`/`run_fast`/`run_jit`×2), `on_syscall` at both inline
    syscall dispatch sites + `handle_ecall`, `on_jit_dispatch` in
    both `dispatch_jit` flavors, `on_block_compile` from
    `JitBlockCache::get_or_compile` (fires on installed blocks; a
    compile-race loser returns early without firing). When no tracer
    is attached the cost is one `Option` branch per event site.
  - `tests/tracer.rs`: a recording tracer asserts compile/dispatch
    (aarch64), limit-trip, syscall, and no-tracer-by-default.
  - The `mcp-plugin` example gains a `Metering` tracer section
    counting cold-start block compiles + syscalls (fresh Module so
    the cache is cold) — the safeMCP billing/audit use case.
  - **Banked from competitor survey** (polkavm, ckb-vm, libriscv,
    RVVM, rv8). The four gaps to revisit, in priority order:
    1. **Syscall args in the hook** — change `on_syscall(nr)` to
       `on_syscall(nr, &args)` so the capability layer (M13) can
       audit/deny by argument, not just opcode. `extract_args`
       already runs before the fire site; this is mechanical.
    2. **Halt return on hooks** — let a tracer/capability gate
       request the run to abort. CKB-VM's `Debugger::ebreak`
       returns `Result`; libriscv handlers call `machine.stop()`.
       Required to merge tracer + capabilities cleanly; design
       together with M13.
    3. **Zero-cost disabled path via const-generic tracer** —
       polkavm's pattern: `Simulator<…, T: Tracer = ()>` with a
       `const SHOULD_CALL_ON_EVENT: bool`; `impl Tracer for ()`
       sets it to `false` so monomorphization elides every call
       site. Only worth it if we add per-instruction events;
       defer unless profiling shows the `Option<Arc>` branch
       moves the needle.
    4. **Debug / breakpoint surface** — every mature peer has
       one (libriscv `DebugMachine` + GDB RSP, CKB-VM `ebreak`,
       RVVM gdbstub). Stand-alone M12.x or M13 sibling.

- **M12.3 — Send/Sync audit + multi-instance stress (done).**
  Pinned the threading contract:
  - `Module: Send + Sync`. The Arc'd ELF bytes, predecoded slots,
    and JIT block cache are all already shareable; a clone of a
    `Module` observes the **same** JIT cache.
  - `Runtime: Send` but not `Sync` — execution mutates CPU + memory
    in place, so one runtime is thread-affine; spawn one per
    thread to parallelize guests.
  - `RuntimeConfig`, `Limits`, `CancelToken`, `Snapshot`,
    `RunOutcome`, and `Tracer` all `Send + Sync`.
  - `tests/send_sync.rs` — static `assert_send` / `assert_send_sync`
    compile-time checks; if a refactor ever weakens a bound this
    file stops compiling.
  - `tests/multi_instance.rs` — pre-warm the cache, then 8 worker
    threads × 64 calls each sustain the workload through their own
    runtimes from one shared `Arc<Module>`. Verified via a
    `CompileCounter` tracer that workers pay **zero** cold-start
    compiles (the shared cache is genuinely reused), and that
    `Module::clone` shares the JIT cache rather than starting
    fresh.
  - Threading model documented in the `risky-runtime` crate-level
    docstring.

- **M12.4 — Async-friendly run loop (landed, experimental).**
  Gated behind the `experimental-async` Cargo feature on
  `risky-runtime`; off by default. Public surface (`Slice`,
  `run_slice`, `run_async`, `call_async`) is **not yet stable** and
  may change before it graduates — see the gap notes below.
  Runtime-agnostic cooperative slicing — no tokio (or any)
  async-runtime dependency.
  - `Slice` enum: `BudgetExhausted | Done(RunOutcome)`.
  - `Runtime::run_slice(budget) -> Slice` — synchronous primitive.
    Temporarily replaces `Limits.instruction_limit` with
    `min(saved, budget)` for the slice; restores on exit.
    Distinguishes "slice cap tripped" (BudgetExhausted) from "user's
    tighter cap tripped" (Done(LimitReached)) so the async loop
    stops resuming when the user's limit binds.
  - `Runtime::run_async(slice_budget).await` — `async fn` that loops
    `run_slice` and yields via a tiny in-crate `YieldNow` future
    (Pending → wake_by_ref → Ready). Identical shape to
    `tokio::task::yield_now`, zero deps.
  - `Runtime::call_async(module, target, args, slice_budget).await`
    mirrors `call`'s shape: the safeMCP plugin invocation path with
    cooperative yielding.
  - `tests/async_run.rs` (6 tests): slice resumes + makes progress
    against the `_start` infinite loop; zero-budget no-op;
    user-instruction-limit surfaces as Done; `call_async` matches
    `call` bit-for-bit; engine-matrix agreement for the async path;
    two runtimes multiplex on one thread via a hand-rolled
    round-robin poll loop (no `futures` dep — uses `std::pin::pin!`
    + `Waker::noop`).
  - Cumulative-limits gap closed by M12.7 — `instruction_limit`,
    `syscall_limit`, `output_byte_limit`, and `wall_deadline` now
    apply across slices via the cumulative `LimitState` on
    `Runtime`. Still feature-gated as `experimental-async` because
    the public surface isn't locked yet.

- **M12.5 — Typed call API + `declare_calls!` macro (done).**
  - `HostInt` trait covers `u8`/`u16`/`u32`/`u64`, `i8`/`i16`/`i32`/
    `i64`, `usize`/`isize`, `bool`, and `()`. Matches RV64
    sign/zero-extension rules for sub-XLEN args.
  - `HostArgs` tuple trait for arities 0–8 (the register-only fast
    path; pass more by reaching for `Runtime::call` directly).
  - `TypedCallResult<T>` mirrors `CallResult` with a typed
    `Returned(T)` variant; non-return outcomes (Exited, Trapped,
    LimitReached) propagate unchanged so the caller still sees
    them.
  - `Runtime::typed_call(module, name, args)` does the marshalling
    + symbol lookup + result mapping. Generic over backend +
    handler via the same cfg-split as `call`.
  - `declare_calls!` macro (declarative, zero deps) generates one
    typed wrapper per declared signature. Accepts visibility,
    attributes, and the default `()` return. Generated wrappers
    target the default `Runtime<LinuxLike, ContigArena>`; users on
    other handler/backend combos call `typed_call` directly.
  - Floats deliberately omitted (RV64F/D values use `fa0..fa7`,
    not the integer arg registers, and the existing `call` surface
    doesn't stage them).
  - `tests/typed.rs` (6 tests): basic u64 wrappers; void return;
    cross-type returns including `bool`/`i32`; unknown symbol →
    `Err(CallError::UnknownSymbol)`; limit-trip surfaces as
    `TypedCallResult::LimitReached`; `HostInt` sign/zero extension
    behavior; macro accepts `pub` + attrs + arity 0/3.
  - `examples/mcp-plugin/`: rewritten to lead with
    `declare_calls!`. The host-side ABI is now declarative;
    `add_one`/`square` are called as ordinary Rust fns (with
    `&mut Runtime` + `&Module` as the first two args).
  - **Banked** (per the macro_rules!-vs-proc-macro tradeoff):
    `#[risky::call]` attribute proc-macro is a small follow-up if
    the syntax pressure ever justifies the extra
    `risky-runtime-macros` crate + syn/quote deps. The substance
    (`typed_call` + `declare_calls!`) is already shipped, so the
    proc-macro shim would be ~50 lines of token rewriting.

- **M12.6 — Host-driven buffer ABI + real munmap (done).** The
  host calls `sys_mmap` / `sys_munmap` itself — same path a
  guest would take — to allocate a region for each buffer arg.
  No scratch carve-out, no new config knobs, no plugin-side ABI
  symbols. From the guest's view, a buffer was just mmap'd by
  "someone" and handed to it.

  Landed:
  1. **`GuestMemory::read_bytes`/`write_bytes`** — bulk perm-
     checked byte ops with default byte-loop impl. (`mem.rs`.)
  2. **`Runtime::read_guest(addr, len)`/`write_guest(addr,
     bytes)`** — `MemFault` → `Trap` wrappers, generic over
     backend. (`runtime.rs`.)
  3. **`SyscallHandler::host_alloc`/`host_free`** as default-
     methods on the trait (default returns
     `AllocError::Unsupported`) + **`Runtime::host_alloc`/
     `host_free`** generic over `H: SyscallHandler`. `LinuxLike`
     overrides with real mmap-backed allocation. This keeps
     `typed_call` generic over any handler: primitive-only arg
     lists work for every `H`; buffer args (`&[u8]`, `&str`)
     surface `AllocError::Unsupported` cleanly when the handler
     hasn't opted in.
  4. **Real `sys_munmap` (LIFO reclaim)** — `sys_munmap` now
     bumps `mmap_top` back up when the freed region is at the
     current top (most recent allocation). Out-of-order frees
     leak as documented; the typed_call wrapper releases buffer
     args in reverse declaration order, so multi-arg calls
     reclaim fully. Verified by a stress test that runs 10_000
     sequential 8 KiB-buffer calls (~80 MiB of allocation
     pressure) through a default 48 MiB mmap region.
  5. **`HostArg` trait** + **`StagedArgs`** — generalization of
     the typed-call surface. `HostArg::SLOTS` declares the
     register footprint; `HostArg::stage` writes payload bytes
     into guest memory and appends register slots + a release
     entry to the staged buffer. Blanket impl makes every
     `HostInt` a single-slot `HostArg`; explicit impls for
     `&[u8]` and `&str` allocate via `host_alloc` and pass
     `(ptr, len)`.
  6. **`typed_call` reshaped** — stays generic over
     `H: SyscallHandler` (any handler can use primitive-only
     calls; buffer args route through the handler's
     `host_alloc`). Returns `Result<TypedCallResult<R>,
     TypedCallError>` (a new error covering symbol lookup,
     host-alloc failure, guest-memory write fault, and arg-slot
     overflow). `From<CallError>` impl keeps it composable.
     Releases staged allocations even when the guest call errors.
  7. **`declare_calls!` unchanged at the call site** — the
     macro emits the same shape, just with the new
     `TypedCallError` return.
  8. **Guest fixture** — new `sum_bytes(ptr, len) -> u64` in
     `elfs/bench/src/callable.rs`. Sums the bytes at the
     pointer; used by the M12.6 tests + the `mcp-plugin`
     example.
  9. **Example update** — `mcp-plugin` demonstrates the typed
     buffer path: `sum_bytes(&mut rt, &module, b"hello,
     plugin!") = 1296`.

  Tests (`tests/buffer_abi.rs`, 6 cases): read/write round-trip
  through `host_alloc`; LIFO reclaim returns the same slot;
  out-of-order frees document-leak as expected; `declare_calls!`
  with `&[u8]`; 10_000-call sustained workload without
  exhausting the mmap region; `&str` arg via direct
  `typed_call`.

  OOM contract documented: `brk` caps silently, `mmap` returns
  `-ENOMEM`, libc `malloc` returns NULL, guest abort surfaces as
  `Exited`/`Trapped` to the host. Bounded by the guest's mmap
  region (~48 MiB default); for larger payloads, bump
  `mem_size`. When guests link libc, the embedder can also
  drive the guest's own `malloc`/`free` symbols by name via
  `typed_call` — no new ABI needed.

- **M12.7 — Cumulative limits across `run_slice` calls (done).**
  Every `Limits` field (`instruction_limit`, `syscall_limit`,
  `output_byte_limit`, `wall_deadline`) now applies cumulatively
  across the Runtime's lifetime instead of resetting per call.
  - Added `limit_state: LimitState` field on `Runtime`. All four
    run loops (`run` / `run_fast` / `run_jit` x2) start their
    `state` from `self.limit_state.clone()` and persist back at
    every exit via a private `finalize_run_state` helper. 17
    exit sites collapsed onto the helper via replace_all.
  - `LimitState::start` (the wall-clock anchor) is set once at
    instantiate, so `wall_deadline` counts from the Runtime's
    construction across any number of `run_*` calls.
  - `Runtime::limit_state(&self) -> &LimitState` — read-only
    accessor for embedders to inspect cumulative counters.
  - `Runtime::reset_limits(&mut self)` — restart the budget
    without touching CPU/memory (lets you continue past a hit
    `LimitReached` with a freshly-granted budget). `reset(&snap)`
    also resets `limit_state`.
  - `async_run::run_slice_inner` updated for cumulative
    semantics: `slice_cap = cumulative_now + budget`, capped by
    user's overall limit. Done vs BudgetExhausted distinguished
    by `cumulative_after >= user_limit` instead of comparing
    against per-call budget.
  - `tests/cumulative_limits.rs` (3 cases): `retired` persists
    across `run()` calls; `reset_limits()` clears and lets the
    runtime continue; slice loop binds at the user's overall
    cap (~31 slices for a 1000-insn cap with 32-insn budget,
    not infinite).
  - Lifted the cumulative-limits warning from the
    `experimental-async` module docstring; the feature gate
    stays until the public surface settles.

- **M12.8 — `Runtime::builder()` chain (done).** Single
  discoverable construction entry point.
  - `RuntimeBuilder` struct wraps `RuntimeConfig`. Setters drop
    the `with_` prefix and read naturally in chain context:
    `.engine(...)`, `.limits(...)`, `.argv(...)`, `.envp(...)`,
    `.mem_size(...)`, `.mem_base(...)`, `.stack_size(...)`,
    `.linux_stack(...)`, `.hwcap(...)`, `.mode(...)`,
    `.tracer(...)`, `.config(...)` (wholesale replacement),
    `.current_config()` (inspection without consuming).
  - Module passed at the **terminal** step (`.build(&module)`),
    not threaded through setters. Four terminals cover the
    constructor matrix: `build` (LinuxLike + ContigArena),
    `build_with(handler)`, `build_sparse`, `build_sparse_with`.
  - `Runtime::builder()` factory on `impl Runtime<LinuxLike>` is
    the new recommended construction surface; the
    `RuntimeConfig::default().with_*(...)` chain stays available
    for embedders who hold config externally.
  - `RuntimeError` now re-exported from `risky-runtime` so users
    can name the build-result error type.
  - `tests/builder.rs` (7 cases): builder-vs-default equivalence,
    chained engine + limits, argv/envp flow through to guest
    (`echo_argc → Exited(3)`), `mem_size` flow, `build_sparse`,
    `build_with` with a counting handler, `current_config`
    inspection.
  - `mcp-plugin` example reworked to lead with the builder
    pattern (`Runtime::builder().engine(...).build(&module)`).

### Remaining M12 sub-steps

- **M12.9 — Stable-surface `cargo doc` pass (done).** Locked the
  v0.1 embedding surface across the whole workspace.
  - **risky-runtime**: fixed all 7 pre-existing intra-doc-link
    warnings; enabled `#![warn(missing_docs)]` at the crate root
    and added docs for **every** remaining `pub` item — fields,
    enum variants, methods, free functions, traits. 73
    missing-doc warnings drained to zero.
  - **All other workspace crates** (risky-core, risky-memory,
    risky-elf, risky-jit) had 9 leftover intra-doc warnings
    (`pending_trap` / `jit_fault` / `jit_fast_base` / `ir::Block`
    references, ambiguous `crate::decode`, etc.). All fixed.
  - **`RUSTDOCFLAGS="-Dwarnings" cargo doc --no-deps --workspace`**
    now passes in both default and `experimental-async` feature
    configurations.
  - Rewrote `lib.rs` crate-level docstring with a quick-start
    example (compiles via doctest), a **Stability** section
    listing what's stable / experimental / internal-but-pub,
    and a Threading model section. The Stability section is the
    intended v0.1 commitment.
  - No `pub` → `pub(crate)` tightening was needed in this pass —
    the M12 surface stayed clean.

  Surface is now locked enough that breaking changes should bump
  the (still-pre-1.0) minor version. The experimental-async
  module retains its experimental marker.

**Banked items** (smaller follow-ups; pick up opportunistically):

- **Multiple memory backend types** (was M12.7, banked).
  Designed in chat — three layered moves:
  1. **Type-erase the backend choice**. Replace
     `Runtime<H, M: LoaderMemory>` with `Runtime<H>` holding
     `mem` behind a runtime-selectable kind (enum dispatch or
     `Box<dyn LoaderMemory>`). Pick at instantiate via
     `RuntimeConfig::with_memory(MemoryKind::…)`. JIT already
     keys on `BackendKind` so its codegen is unchanged.
  2. **Add backing types incrementally** as use cases land:
     `LazyContigArena` (ContigArena speed without upfront
     RSS), `MmapFileRo` (read-only file-backed segment), and
     `CowSparsePages` (shared RO pages across instances —
     already on roadmap as M17).
  3. **Hold the segmented-address-space design** in reserve.
     Per-segment backings in one VM are genuinely useful but
     cost ~1-2 cycles per variable-address memory op for the
     segment dispatch. Don't build until a workload demands it.

  Pulls back in when a concrete workload (tiny JS, tiny
  Python, or a many-instance host) needs a different memory
  shape than the current ContigArena/SparsePages duo offers.

- M12.2-banks: syscall args in `on_syscall(nr, &args)` (done,
  M12.10); halt return for capability gates (done, M12.11 —
  `CapDecision::Halt` / `RunOutcome::Halted` /
  `halt_on_cap_deny`); const-generic `Tracer = NoopTracer` for
  zero-cost disabled path (deliberately not done — profiling
  shows the `Option<Arc>` branch doesn't move the needle);
  debug/breakpoint surface + GDB RSP (still open).
- M12.5-banks: `#[risky::call]` attribute proc-macro shim
  (~50 lines token rewriting on top of `declare_calls!`).

**Deliverables:**

- **Async-friendly Runtime.** Today `Runtime::run()` blocks the
  host thread. Add an async layer that pumps execution in
  cooperative slices, yielding on I/O syscalls and on long-
  running computation budgets. The plugin host (typically an
  async runtime like tokio) can multiplex many guests on one
  thread.
- **Multi-thread support.** `Runtime` becomes `Send + Sync`-aware
  with explicit thread-affinity rules. `Module` (which already
  holds an `Arc<JitBlockCache>`) is genuinely shareable across
  threads; multiple `Runtime`s on different threads dispatch
  through the same JIT cache.
- **Ergonomic `call`/`spawn`.** Today users wire syscall handlers
  and invoke `run()` until the guest exits. Add:
  - `Module::call(&self, fn_name: &str, args: ...) -> Result<...>`
    for one-shot RPC into a guest function.
  - `Runtime::spawn(fn_name, args)` for long-lived in-process
    plugin instances.
  - ABI auto-derivation via a `#[risky::call]` proc-macro on the
    Rust side that mirrors C/RISC-V calling convention.
- **Observability hooks.** Pluggable tracing callbacks for: block
  compile events, JIT cache hits/misses, syscall dispatch,
  capability checks (M13). Off by default; enable per-`Runtime`
  with `cfg.with_tracer(Box<dyn Tracer>)`.
- **Stable public surface.** Mark all `pub` items with `#[doc]`
  and a stability statement. Lock the API at v0.1 for the
  embedding surface; internal `pub(crate)` items can churn.

**Success criteria:**

- Example crate in `examples/safe-mcp-plugin/` demonstrates the
  full embedding flow: load plugin module from a path, set up
  capabilities, invoke an `mcp_handle` entry point with a JSON
  payload, get a response back. End-to-end <5 ms cold path on
  bench fixtures.
- `cargo doc` cleanly renders the embedding surface; no
  undocumented `pub` items.
- A multi-instance stress test (`spawn 100 plugins, route 10k
  requests`) sustains throughput proportional to host CPU count.
- The `RuntimeConfig` builder pattern reads cleanly:
  `Runtime::builder().module(m).caps(c).tracer(t).build()`.

**Risks:**

- Async API design is opinionated; tokio-coupling vs runtime-
  agnostic is a real choice with downstream consequences.
  Recommended: runtime-agnostic core (`Future`-based primitives),
  optional `tokio-adapter` feature.
- Stable surface commitment slows future internal refactors. Be
  conservative about what's `pub`.
- ABI auto-derivation via proc-macros is fiddly; align with the
  upstream `wit-bindgen` / `cap-std` patterns rather than
  inventing a new shape.

---

## M13 — Fine-grained capability-based sandbox

**Goal:** every guest action that crosses the trust boundary
(syscall, memory map, file open, network call) is gated by a
declarative capability the host supplies at instantiation.
Default-deny; the host explicitly grants.

**Progress:**

- **M13.1 — Capability vocabulary + builder integration (done).**
  Types only; enforcement deferred to M13.2.
  - `Cap` enum with all seven variants from the design
    (`Mem`/`File`/`Net`/`Spawn`/`Time`/`Rng`/`Cycles`).
  - Supporting types: `PathPattern` (`Exact`/`Prefix`/`Glob` +
    `any()` wildcard), `FileOps` struct with `STAT`/`READ`/`ALL`
    constants, `NetTarget` (`Host`/`Cidr`/`Any`), `ModuleHash`
    (`[u8; 32]` sha256), `RngSource` (`HostEntropy` /
    `Deterministic { seed }`).
  - `Caps` collection — `empty()` is the future default-deny
    baseline; `permissive_legacy()` grants every kind with a
    wildcard pattern (the M13.1 default for migration);
    `grant(Cap)` chains; `iter()` / `len()` / `is_empty()` for
    inspection.
  - Wired into `RuntimeConfig` (default = `permissive_legacy`),
    `RuntimeConfig::with_caps`, and
    `RuntimeBuilder::caps(...)`.
  - Re-exported from `risky-runtime`.
  - `tests/caps.rs` (8 cases): empty / permissive
    constructors, chained grants, default config carries
    permissive_legacy, builder setter, PathPattern wildcard,
    FileOps constants, all-variants-construct smoke test.
  - Embedders can already write `.caps(Caps::empty().grant(...))`
    against the API; M13.2 will start enforcing.

- **M13.2 — Mediator trait + first gate (done).** Establishes the
  gating pattern. One end-to-end gate (`host_alloc` against
  `Cap::Mem`) lives in the codebase; future M13.x adds more gates
  per syscall as the surface grows.
  - `Mediator` trait — `fn check(&self, op: CapCheck) -> CapDecision`.
    Pluggable for embedders that want custom policy.
  - `CapCheck` enum — variants per cap-checked operation. M13.2
    ships `MemAlloc { len }` only.
  - `CapDecision { Allow, Deny(DenyReason) }` + `DenyReason`
    (`NotGranted { cap_kind }` / `OutOfScope { detail }`).
  - `CapMediator { caps }` — default impl that interprets a
    granted `Caps` set. `MemAlloc` is allowed iff a `Cap::Mem`
    grant exists (post-hoc range checking deferred).
  - `Runtime` gains a private `mediator: Arc<dyn Mediator>` built
    from `cfg.caps` at instantiate. All three constructors
    (`instantiate_with`, `instantiate_sparse_with`,
    `instantiate_from`) initialize it.
  - **`Runtime::host_alloc` now consults the mediator** before
    forwarding to the syscall handler — denial surfaces as
    `AllocError::Denied`. Buffer args in `declare_calls!`-typed
    calls propagate up as `TypedCallError::HostAlloc(Denied)`.
  - New `AllocError::Denied` variant.
  - `tests/cap_gating.rs` (6 cases): host_alloc allowed with
    Cap::Mem; denied without; typed_call with `&[u8]` denied
    without Cap::Mem; permissive_legacy default keeps backwards
    compat; `CapMediator` direct unit test.
  - **Default still `permissive_legacy`** — flipping to
    `Caps::empty()` is its own follow-up (M13.x) once enough gates
    are wired that the migration burden is meaningful. For now,
    pre-M13 callers continue working unchanged; new callers
    explicitly `.caps(Caps::empty().grant(...))` to opt into
    enforcement.

- **M13.3 — Capability auditing via Tracer (done).** Each
  `Mediator::check` consultation now fires through the M12.2
  Tracer surface, so an embedder can build a complete audit
  trail of which capabilities a plugin touched.
  - New `Tracer::on_cap_check(&self, op: &CapCheck, decision:
    &CapDecision)` with default no-op impl. Fires before the
    gated operation runs, for both Allow and Deny outcomes.
  - Wired into `Runtime::host_alloc` (the M13.2 gate site).
    Future M13.x cap-check sites will all route through the
    same hook — one place to subscribe for full audit.
  - `tests/cap_audit.rs` (4 cases): recording tracer captures
    Allow event for `host_alloc` with `Cap::Mem`; captures
    Deny(NotGranted("Mem")) without; full trail across multiple
    calls; no-tracer path doesn't break gating.
  - `mcp-plugin` example's `Metering` tracer extended to count
    cap allows / denies, demonstrating the safeMCP billing +
    audit pattern in one place.

- **M13.4 — Manifest validation (done).** Plugins declare which
  capabilities they require; the host's granted caps are
  cross-checked at `instantiate` and mismatches fail fast — the
  guest never runs.
  - New `Manifest` struct + fluent API: `Manifest::empty()`,
    `.requires(Cap)`, `.required() -> &Caps`, `.is_empty()`.
  - `Manifest::validate(&Caps) -> Result<(), ManifestError>`.
    **v1: kind-only check** — required cap variant must appear
    in granted caps. Inner-scope subsumption (path-prefix
    overlap, address-range containment) is banked for M13.x
    once gating implementations need it.
  - New `ManifestError::Unsatisfied { cap_kind }` + display
    impl. Bubbles up as `RuntimeError::ManifestUnsatisfied`
    from both `instantiate_with` and `instantiate_sparse_with`.
  - `RuntimeConfig.manifest: Manifest` (default empty),
    `RuntimeConfig::with_manifest`, `RuntimeBuilder::manifest`.
  - `tests/manifest.rs` (7 cases): empty validates against
    empty; missing kind fails with right cap_kind; kind-only
    check passes a scope mismatch (documented limitation);
    multi-requirement validation; `instantiate` fails fast on
    mismatch; succeeds when satisfied; default-empty manifest
    doesn't block pre-M13 callers.
  - `mcp-plugin` example demonstrates fail-fast: plugin
    requires `Cap::Net`, host grants `Caps::empty()` → `build`
    returns `manifest requires \`Cap::Net\` but it was not granted`
    before any guest code runs.
  - **Banked**: TOML sidecar / ELF-embedded manifests (would
    add `toml` dep; defer until concrete use case). Scope
    subsumption — **done in M13.8**: `Manifest::validate` now
    checks kind *and* scope (path coverage via
    `PathPattern::covers`, ops subsets, Mem range containment,
    Net dial/listen coverage, Spawn allowlists, Time/Rng/Cycles
    budgets); mismatches fail with `ManifestError::OutOfScope`.

**Deliverables:**

- **Capability vocabulary.** A small, complete set of
  capabilities the embedder grants:
  - `Cap::Mem { read: Range<u64>, write: Range<u64> }` — guest
    address spans the plugin can read/write.
  - `Cap::File { paths: Vec<PathPattern>, ops: FileOps }` — host
    files the plugin can `open`. Ops include read, write, stat.
  - `Cap::Net { dial: Vec<NetTarget>, listen: Vec<u16> }` —
    network endpoints reachable from the plugin.
  - `Cap::Spawn { children: Vec<ModuleHash> }` — sub-plugins the
    plugin may invoke.
  - `Cap::Time { resolution: Duration }` — clock precision the
    plugin sees (coarse for side-channel mitigation).
  - `Cap::Rng { source: RngSource }` — randomness source (host-
    seeded vs deterministic-from-seed for replay).
  - `Cap::Cycles { max: u64 }` — instruction budget per
    invocation.
- **Mediated I/O.** Every syscall that touches the outside world
  goes through a `Mediator` trait the host implements. The
  default `LinuxLike` from M3 becomes one of N mediators; a
  `RestrictiveLinux` mediator default-denies everything not
  explicitly granted.
- **Capability auditing.** Each gate check logs through the M12
  tracer hook. Plugin invocations produce an audit trail of
  every capability touched.
- **Compile-time capability declarations.** Plugins declare
  required caps in their manifest (e.g. a TOML manifest
  alongside the ELF). The host validates the declared caps
  against the granted set at instantiation, failing fast.
- **Migration path for existing tests.** The conformance suite
  and bench fixtures opt into `Caps::permissive_legacy()` so
  they continue to run. New code uses the restrictive default.

**Success criteria:**

- A plugin granted only `Cap::Mem` + `Cap::Cycles` cannot
  open a file (returns `EPERM` from the mediator); the
  capability denial logs through the tracer.
- A plugin with `Cap::File { paths: ["/tmp/safe/*"] }` can open
  files under that path but `EPERM`s on `/etc/passwd`.
- The audit trail for a real plugin run shows every capability
  touched, with timestamp + reason.
- Migration: all existing `Runtime::instantiate` callers compile
  unchanged (under `Caps::permissive_legacy()`); new callers can
  use the builder to lock down.

**Risks:**

- The capability vocabulary will need iteration. Ship v0.1
  conservatively; expect to re-cut at v0.2 once safeMCP feedback
  arrives.
- Path-pattern matching for files needs care — glob? regex?
  prefix-only? Recommended: prefix + glob suffix; defer regex.
- Performance: every gate check is a host-side syscall round-
  trip. Hot syscall paths (read/write small buffers in tight
  loops) need a fast-path where the capability is pre-validated
  per-fd.

---

## M14 — PolkaVM-style restricted ELF + serverless cold-start

**Goal:** spawn-many serverless-style workloads (plugin per
agent action, ephemeral lifecycle) have ≤ 1 ms cold start. The
mechanism: a pre-laid-out binary format that skips ELF parsing
and predecoding at startup.

**Deliverables:**

- **`.risky` binary format.** A pre-laid-out blob containing:
  - Pre-decoded `Instr` slot table (skip the M2 predecode pass).
  - Memory layout descriptor (heap base, stack top, brk).
  - Capability manifest (M13).
  - Entry-point PC + initial register state.
  - Optional pre-compiled JIT blocks (M11's OnDisk cache
    format inlined).
- **Format compiler.** `risky-compile <module.elf> > module.risky`
  — runs the ELF loader once, predecodes everything, optionally
  pre-JITs hot blocks, serializes.
- **Format loader.** `Module::from_risky(bytes, &cfg)` skips the
  ELF parser and predecoder. `mmap` the blob; the in-memory
  layout matches the runtime data structures byte-for-byte (with
  fixups for absolute pointers).
- **Cold-start benchmark.** `serverless_cold_start` bench measures
  `Module::from_risky → Runtime::instantiate → invoke → drop`.
  Target: < 1 ms p99.
- **Toolchain integration.** A `cargo-risky` subcommand for
  building plugin ELFs and converting to `.risky` in one step.

**Success criteria:**

- A pre-compiled `.risky` plugin cold-starts (from disk to first
  guest instruction retired) in < 1 ms on commodity hardware.
- The `.risky` format is documented; downstream consumers can
  produce it without the `risky-compile` tool if needed.
- File size: pre-compiled `.risky` ≤ 1.5× the corresponding
  stripped ELF (predecode + JIT blocks add bulk but not multiply
  it).
- Backward compat: `Module::from_elf` still works; `.risky` is
  additive.

**Risks:**

- Format ossification — once shipped, breaking changes are
  painful. Lock the format to v0.1 deliberately; reserve
  version bytes for future bumps.
- mmap fixups for absolute pointers are platform-specific. ASLR
  on Linux means the JIT pool entries embedded in `.risky` must
  either be position-independent or fixed-up at load.
- PolkaVM has years of polish in this area; mirror their layout
  decisions where possible rather than re-deriving.

---

## M15 — Real workloads: tiny JS + tiny Python

**Goal:** two scripting-language plugins run end-to-end on risky,
producing correct output. They serve as both validation and the
canonical demo for the embedding API.

**Deliverables:**

- **Tiny JS runtime** (e.g. QuickJS or a hand-written ES5
  subset). Compiled to RV64GC, runs under risky, can:
  - Parse and evaluate ECMAScript expressions.
  - Call into the host via the M12 `call` API (so the host
    routes JS function calls to native handlers).
  - Use M13 capabilities (file read for `require`, net for
    `fetch`).
- **Tiny Python runtime** (e.g. MicroPython). Same surface as
  the JS runtime: parse, evaluate, host-callback.
- **Plugin examples.** Three concrete safeMCP-style plugins
  shipped in `examples/`:
  - `examples/mcp-js-greet/` — JS plugin that takes a name,
    returns a greeting. Demonstrates the most basic call path.
  - `examples/mcp-py-fetch/` — Python plugin that fetches a URL
    (via host-mediated net) and returns parsed JSON.
  - `examples/mcp-cross-call/` — Plugin invokes a sub-plugin via
    `Cap::Spawn` (validates the M13 spawn capability).
- **Toolchain docs.** A `docs/embedding.md` that walks
  step-by-step from `cargo new` to "plugin invoked by host"
  using the JS plugin as the worked example.

**Success criteria:**

- The three example plugins build via `cargo build --target
  riscv64gc-unknown-none-elf` (or appropriate musl target).
- Each runs under risky with reproducible output; CI runs them
  every commit.
- The JS plugin's evaluation of a 100-LOC ES5 program produces
  bit-identical output to running it under Node.js.
- The Python plugin's evaluation of a 50-LOC MicroPython
  program matches `micropython` standalone.

**Risks:**

- Tiny JS/Python runtimes are not trivial to port to bare RV64.
  Plan for stdlib gaps surfacing → roll into M16.
- Filesystem semantics in the runtimes need careful mediation
  through M13 caps. Plugin authors will have opinions about
  defaults.

---

## M16 — Linux syscall ABI completeness

**Goal:** every syscall the M15 plugins reach is supported (or
explicitly denied via M13 capabilities with a tracer log
explaining why).

**Deliverables:**

- **Syscall coverage audit.** Run M15 plugins under
  `LinuxLike` with `tracer=audit-syscalls`; produce a list of
  every syscall they touch.
- **Threading primitives.** `clone`/`futex`/`gettid` — needed
  for any nontrivial runtime. The plugin's threading lives
  inside the guest; risky-side just needs to provide a
  thread-pool driver that respects `Cap::Cycles`.
- **Signal model.** Minimal signal support: `SIGALRM` for
  timer-based interrupts (powers `Cap::Cycles` enforcement),
  `SIGSEGV` for guest-fault reporting. Other signals optional.
- **Async I/O primitives.** `epoll`/`io_uring`-style polling
  surfaces that let plugin runtimes block on multiple FDs
  without occupying a host thread. Pairs with M12's async
  Runtime.
- **`/proc`-style virtual files.** Read-only metadata the plugin
  may need: `/proc/self/maps` (for guest layout), `/proc/cpuinfo`,
  `/dev/urandom` (gated by `Cap::Rng`).

**Success criteria:**

- M15 plugins run with zero "syscall returned ENOSYS" warnings
  in the tracer.
- A `syscalls.md` doc enumerates every supported syscall, its
  mediator policy, and the M13 capability that gates it.
- The audit-syscalls tracer is itself useful — third-party
  embedders can use it to discover what their plugins need.

**Risks:**

- Linux syscall surface is enormous. Bound the scope: cover what
  M15 needs, document the rest as "not supported."
- Threading + signals + async I/O are deeply interdependent on
  Linux. Resist the urge to implement them all simultaneously;
  pick a minimal coherent slice (e.g., single-threaded plugin
  with non-blocking I/O) first.

---

## M17 — SparsePages copy-on-write + many-instance scaling

**Status (2026-07-20):** memory-layer CoW (M17.1), runtime-level
CoW spawn `Runtime::instantiate_sparse_from` (M17.3), and the
JIT store-path CoW safety fix + write-fault bench (M17.4) are
done — spawning a 1 MiB image costs ~5 µs, the first-write page
fault ~1.5 µs (target < 10 µs), and shared pages never advertise
W to the JIT inline-store path. Remaining from the original
scope: page-lifecycle diagnostics on `Module::stats()`, JIT
cache eviction policy, and a `many_plugin` throughput bench.

**Goal:** a host running 100s of plugin instances of the same
module shares the unmodified-pages memory cost. Many-plugin
scenarios (e.g. an agentic framework with one plugin per
agent step) become cheap.

**Deliverables:**

- **COW between Runtime instances.** When `Runtime::instantiate`
  copies an initial memory image into a new `SparsePages`
  backend, the pages are reference-counted instead of cloned.
  First write to a shared page triggers a copy (CoW).
- **Snapshot/reset re-use.** The M3-era snapshot facility gets
  extended: a snapshot can be the COW seed for many fresh
  Runtimes. Restoring from snapshot is the page-share path.
- **Page lifecycle accounting.** Track per-page (and per-pool)
  refcounts, dirty bits, and identify the host that last wrote.
  Diagnostic surface for `Module::stats()`.
- **Concurrent JIT cache.** Multiple Runtime instances of the
  same Module share the JIT cache (already true today via
  `Arc<JitBlockCache>`); add explicit eviction policy when
  many short-lived instances accumulate.

**Success criteria:**

- Instantiating 1000 Runtimes of the same 1 MiB Module costs
  < 100 MiB host RAM (vs ~1 GiB without COW).
- The COW write-fault path is < 10 µs per page (mmap+memcpy of
  4 KiB on commodity hardware).
- A `many_plugin` bench shows linear throughput scaling with
  host CPU count up to ~100 concurrent plugins; saturation
  beyond that bounded by I/O, not memory.

**Risks:**

- COW with the JIT cache is intricate — the JIT-emitted code
  references guest memory by pointer; if that pointer can move
  (CoW relocates the page), generated code breaks. Solution:
  the inline page-walk fast path re-reads `jit_page_host` from
  the arena pointer every access, so the page address can
  change without invalidating compiled code. Verify this holds
  under stress.
- Snapshot restoration needs careful ordering: pages, then JIT
  state, then capabilities, in that order.

---

## What comes after this arc

The syscall/threading/I-O growth this doc's M16 deferred ("add when a
guest's audit shows it") is now planned in **`docs/roadmap-m18-m21.md`**:
M18 files + VFS v2 + fd rights, M19 green-thread clone/futex on a
deterministic scheduler, M20 synthetic signals + virtual timers, M21
epoll + mediated networking + the async bridge.

## What's deliberately past M17

Genuinely speculative items with no current driver:

- **GPU offload** for FP-heavy plugins (CUDA / Metal). Niche.
- **WebAssembly interop** (WASM module → risky guest, or vice
  versa). Possible bridge but not on the safeMCP critical path.
- **Distributed plugin execution** — running plugins on remote
  hosts via a wire protocol. Same as above.
- **Formal verification** of the JIT or interp. Worthwhile but
  enormous; would consume a year+ of effort.

## Status tracker

Each milestone gets its own bench-results doc under `docs/bench/`
following the M5-M10 pattern (`mN-*.md`), with before/after
tables, the optimizations that landed, the bugs caught en route,
and an explicit acknowledgment of any DESIGN-v1 perf-table delta.
