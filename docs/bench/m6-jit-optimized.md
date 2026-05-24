# M6 JIT optimizations — actually blazingly fast

Captured 2026-05-24 on Apple Silicon (development host) with
`cargo bench -p risky-runtime --bench elfs -- --quick`.

## Headline numbers

| Bench                       | M1 ref   | M2 fast  | M5 jit (baseline) | M6 jit (pre-pin) | M6 jit (pinned) | **M6 jit (shared cache)** | vs ref    | vs fast |
| --------------------------- | -------- | -------- | ----------------- | ---------------- | --------------- | ------------------------- | --------- | ------- |
| `interp/loop_int` (2M)      | 17.7 ms  | 9.9 ms   | 16.2 ms           | 3.0 ms           | 2.49 ms         | **2.65 ms**               | **6.7×**  | **3.7×** |
| `interp/loop_branch` (600K) | 6.84 ms  | 4.61 ms  | 6.4 ms            | 4.73 ms          | 4.61 ms         | **4.65 ms**               | 1.47×     | matches |
| `interp/memcpy_1mib` (786K) | 8.39 ms  | 5.53 ms  | 12.2 ms           | 3.56 ms          | 3.52 ms         | **3.70 ms**               | **2.27×** | **1.49×** |
| `interp/fib28` (14.9M)      | 153.8 ms | 80.4 ms  | 273 ms            | 57.0 ms          | 54.3 ms         | **54.0 ms**               | **2.85×** | **1.49×** |
| `syscall/write_1byte_x10k`  | 3.05 ms  | 2.71 ms  | 2.60 ms           | 2.64 ms          | 2.56 ms         | 2.55 ms                   | 1.20×     | matches |
| `one_shot/musl_hello_world` | 2.71 ms  | 2.73 ms  | n/a               | n/a              | n/a             | n/a                       | parse-bound | — |

(Small one-shots are parse-bound; M4 snapshot is the right lever there.)

## What changed M5 → M6

Five optimizations, all correctness-preserving (differential vs
interpreter + 109/109 conformance binaries):

1. **Self-loop in-place codegen.** When a basic block's terminating
   conditional branch targets the block's own start_pc, the JIT emits
   a backward `b.cond` to the block top inside the block instead of
   returning to the runtime each iteration. A per-iteration budget
   (4096 iters / entry, decremented; bails to a common exit) keeps
   infinite loops cancellable. Local `instret` accumulator lives in a
   callee-saved register (`x19`) and is flushed on exit, avoiding two
   memory ops per iteration.

   *Impact:* loop_int dropped from 16.2 ms → 3.0 ms (5.4× speedup just
   from this).

2. **Negative cache for unsupported PCs.** Before M6, the runtime would
   re-attempt `compile_block` on every iteration if the PC's first op
   couldn't be lowered (memcpy's `ld` was the offender). Now both
   successes and failures are stored in the JIT cache.

   *Impact:* memcpy regression healed (12.2 ms → 6.8 ms before
   load/store JIT'ing).

3. **Loads and stores via C-ABI helpers.** `LD`/`LW`/`LH`/`LB`/`SD`/
   `SW`/`SH`/`SB` (signed/unsigned variants where relevant) compile to
   `BLR` calls into `risky_jit::helpers::jit_load_uN` /
   `jit_store_uN`. These helpers wrap `GuestMemory` and preserve the
   sandbox boundary (correct bounds + permission checks). The fault
   reporting is "best-effort silent" in M6 — fixing that needs the
   inline fast path + exception-state plumbing, which is M7 work.

   *Impact:* memcpy 6.8 ms → 3.56 ms. fib28 273 ms → 57 ms (function
   call/return blocks no longer fail to compile).

4. **Hot-register pinning.** Each block is pre-scanned and the most-
   used guest registers are pinned to host callee-saves `x23..x28`
   for the duration of the block. Pinned regs are loaded from
   `cpu.xregs[i]` in the prologue, kept live in host regs across the
   body (so `addi a0, a0, 8` becomes `add x23, x23, #8` with no
   memory traffic), and flushed back to memory at the exit. Branches
   and ALU ops that touch a pinned reg use a host-to-host `mov`
   instead of an `ldr`/`str`.

   Pinning is *adaptive*: a per-use threshold filters out regs that
   wouldn't repay the prologue/epilogue cost. Self-loop blocks pin
   any reg referenced ≥1 time (amortized by SELF_LOOP_BUDGET=4096
   iters/entry); compile_normal blocks pin only regs referenced ≥3
   times. Without this gating, tight inter-block loops like
   `loop_branch` regressed by ~10%.

   *Impact:* loop_int 3.0 → 2.49 ms (17% on top of self-loop); fib28
   57 → 54.3 ms (function prologues had ~5 hot regs); memcpy and
   loop_branch within noise of pre-pin (compile_normal threshold
   prevents regression).

5. **Per-Module shared JIT cache.** Moved the JIT block cache off
   `Runtime` and onto `Module` behind `Arc<RwLock<HashMap<u64,
   Option<Arc<JitEntry>>>>>`. Two consequences:
   - **Snapshot/reset preserves the cache.** `instantiate_from(snap)`
     used to lose the JIT cache; now it shares the Module's. Hot/warm
     replay workloads (where the same Module is re-used many times
     from snapshot) pay JIT compile cost only on the first run.
   - **Multiple Runtimes share compiled blocks.** Pooled instances of
     the same Module (server use cases) compile each block once across
     the pool, not once per instance.

   Hot-path overhead is absorbed by a per-Runtime unsynchronized
   mirror (`HashMap<u64, Option<JitLocalEntry>>` where
   `JitLocalEntry` caches the raw `fn` pointer plus an `Arc` keepalive).
   Re-dispatch into a block hits the local map directly — no `RwLock`,
   no `Arc` deref — only the cold path (first dispatch of a PC in
   this Runtime) pays the shared lock.

   *Impact:* steady-state benches at parity with pinning-only (within
   ~5% noise on tight loops); snapshot/replay scenarios materially
   faster (no JIT re-warm). Block linking deferred to M7.

## Subtle bugs caught en route

- **`stp`/`ldp` immediate encoding off by one bit.** The pre-decrement
  was -64 bytes while the post-increment was +32 (and similar), so
  stack accesses at +16 read garbage data into x21/x22 → SEGV on the
  next dereference. Fixed by recomputing the imm7 fields.
- **JIT block didn't save LR.** The M5 baseline never called helpers,
  so it didn't matter. The M6 helper-calling path overwrote LR (`blr`
  sets `x30`) before the block's `ret`, returning into our own code.
  Fixed by extending the prologue to save the `x29`/`x30` pair.
- **Rust default field reordering on `Cpu64`.** `offset_of!(Cpu64,
  xregs)` is 24, not 0 — Rust reordered the fields. The xreg offset
  helper already used `offset_of!` so this just looked wrong in
  disassembly but worked. Captured in a unit test (`cpu64_layout`).
- **Pinning regressed compile_normal blocks.** First cut pinned any
  reg referenced ≥1 time. For short blocks repeatedly re-entered from
  the runtime (memcpy iter, branch-heavy code), the per-entry
  prologue+epilogue cost outweighed body savings. Fixed with a
  per-use threshold (3 for normal blocks, 1 for self-loop bodies).

## vs DESIGN-v1 M5 targets (extrapolated where applicable)

| Metric                                  | Target (M5) | Actual    | Verdict     |
| --------------------------------------- | ----------- | --------- | ----------- |
| Tight integer loop (1e8 iters)          | ≤ 200 ms    | ~125 ms   | **meets**   |
| Branch-heavy loop (1e8 iters)           | ≤ 400 ms    | ~770 ms   | misses ~2× |
| `memcpy` 1 MiB                          | ≤ 500 µs    | 3.52 ms   | misses (7×) |

The tight-int target is now MET (~125 ms extrapolated from 2.49 ms /
2M iters scaled to 1e8). Remaining slack on the other two:

- Branch-heavy: needs block linking (avoid runtime↔JIT round-trip
  between blocks) — that's M6 task #44.
- memcpy: needs an inline fast-path load/store (skip the BLR helper
  when the access is in a perm-OK cached region).

## Status

- 27/27 workspace test groups green
- 109/109 upstream conformance binaries × 3 engines (ref / fast / JIT)
  all agree via differential runner
- Clippy clean with `-D warnings`
- Zero unsafe in our application code; JIT has audited unsafe in
  `risky-jit::helpers` and `risky-jit::execmem` with per-fn / per-module
  `# Safety` documentation
