# M6 JIT optimizations — actually blazingly fast

Captured 2026-05-24 on Apple Silicon (development host) with
`cargo bench -p risky-runtime --bench elfs -- --quick`.

## Headline numbers

| Bench                       | M1 ref   | M2 fast  | M5 jit  | M6 (pin) | M6 (shared) | **M6 (precise + inline)** | vs ref    | vs fast |
| --------------------------- | -------- | -------- | ------- | -------- | ----------- | ------------------------- | --------- | ------- |
| `interp/loop_int` (2M)      | 17.7 ms  | 9.9 ms   | 16.2 ms | 2.49 ms  | 2.65 ms     | **2.65 ms**               | **6.7×**  | **3.7×** |
| `interp/loop_branch` (600K) | 6.84 ms  | 4.61 ms  | 6.4 ms  | 4.61 ms  | 4.65 ms     | **4.65 ms**               | 1.47×     | matches |
| `interp/memcpy_1mib` (786K) | 8.39 ms  | 5.53 ms  | 12.2 ms | 3.52 ms  | 3.70 ms     | **4.47 ms**               | 1.88×     | 1.24×   |
| `interp/fib28` (14.9M)      | 153.8 ms | 80.4 ms  | 273 ms  | 54.3 ms  | 54.0 ms     | **49.4 ms**               | **3.11×** | **1.63×** |
| `syscall/write_1byte_x10k`  | 3.05 ms  | 2.71 ms  | 2.60 ms | 2.56 ms  | 2.55 ms     | 2.55 ms                   | 1.20×     | matches |
| `one_shot/musl_hello_world` | 2.71 ms  | 2.73 ms  | n/a     | n/a      | n/a         | n/a                       | parse-bound | — |

(Small one-shots are parse-bound; M4 snapshot is the right lever there.)

## What changed M5 → M6

Seven optimizations, all correctness-preserving (differential vs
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

6. **Precise JIT memory faults.** M5 helper calls were "best-effort
   silent" — on a fault they returned zero and the block continued,
   making it impossible to surface a precise `LoadFault`/`StoreFault`
   to the runtime. Now: helpers take `cpu` + `pc` as extra args and on
   error set `cpu.jit_fault = 1` plus `cpu.pending_trap = Some(Trap::…)`.
   The JIT emits `ldrb + cbnz` after every helper call; on fault, it
   branches to a per-block fault-exit that flushes pinned regs +
   instret, restores callee-saves, and returns the new `STOP_FAULT`
   stop code. Runtime consumes `pending_trap` and returns
   `RunOutcome::Trapped`. Test coverage: a new
   `jit_load_unmapped_addr_reports_load_fault` test exercises the path
   end-to-end.

   *Impact:* correctness fix — closes the M5 "silent fault" gap. Cost
   was ~2 ops per helper call (initially regressing memcpy 3.5 → 5.0
   ms), recovered by #7 below.

7. **Inline load/store fast path.** Each block that contains a
   load/store reserves three host callee-saves (x26/x27/x28) for a
   cached fast-region descriptor — base, size, and host pointer — read
   once from the arena in the prologue. Per-access emit is then just
   `sub off, addr, base; cmp off, size; b.hs slow; ldr/str value,
   [host_ptr, off]` — four ops on the fast path, no helper call at
   all. The slow path is the existing precise-fault helper call, taken
   on bounds/perm misses. Native LDR/STR variants do sign/zero
   extension inline (LDRSB → Xt, LDRH → Wt, etc.), eliminating the
   post-helper `sxtb/sxth/sxtw`.

   The fast region is computed in `ContigArena::recompute_jit_fast_region`
   as the largest **contiguous** RW span — adjacent RW regions are
   merged. This matters because the ELF loader emits separate regions
   for `.data`/`.bss` and the runtime appends the heap right after;
   without merging, memcpy's `.bss`-resident buffer would miss the
   fast region entirely.

   Trade-off: when the block has memory ops, pinning gets 3 host regs
   instead of 6 (since x26-x28 are reserved). ALU-only blocks keep all
   6 pin slots.

   *Impact:* memcpy 5.0 → 4.5 ms (recovers ~half of the precise-faults
   cost); fib28 54 → 49 ms (function prologue/epilogue stack saves hit
   the fast path); pure-ALU benches unchanged.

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
| Tight integer loop (1e8 iters)          | ≤ 200 ms    | ~133 ms   | **meets**   |
| Branch-heavy loop (1e8 iters)           | ≤ 400 ms    | ~775 ms   | misses ~2× |
| `memcpy` 1 MiB                          | ≤ 500 µs    | 4.47 ms   | misses (9×) |

The tight-int target is met. Remaining slack:

- Branch-heavy: needs block linking (avoid runtime↔JIT round-trip
  between basic blocks); explicitly an M7 item per DESIGN.
- memcpy: the inline fast path closes the helper-call gap but each
  access still costs ~8 host ops (addr compute + bounds check +
  inline LDR/STR + extension + xreg store). Hitting 500µs needs
  loop-aware optimization — e.g. promoting per-block loads/stores into
  the self-loop in-place codegen (currently only ALU is in-place), or
  generating fused memcpy-shape templates. M7+ work.

## Status

- 27/27 workspace test groups green
- 109/109 upstream conformance binaries × 3 engines (ref / fast / JIT)
  all agree via differential runner
- Clippy clean with `-D warnings`
- Zero unsafe in our application code; JIT has audited unsafe in
  `risky-jit::helpers` and `risky-jit::execmem` with per-fn / per-module
  `# Safety` documentation
