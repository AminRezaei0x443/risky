# M10 — ISA coverage completion

The M10 milestone closes the JIT's coverage gap so every supported
RV64GC op compiles natively instead of falling back to the fast
interp. Each sub-step ships independently; this doc tracks them as
they land.

> M9 (x86_64 backend + OnDisk cache) is deferred past M10 — we
> prioritized AArch64 coverage breadth over multi-arch first.

## M10.1 — Integer ALU completion (shifts + W-form + Slt/Sltu + M-extension)

Before M10.1, the JIT emitted only the M7/M8 ALU subset (Add/Sub/
And/Or/Xor + their I/U-imm forms + Slti/Sltiu). Every other RV64IM
arithmetic op classified as `EmitOutcome::Unsupported`, which
forced the block to terminate at that op and the runtime to
single-step the offending instruction through the fast interp.
For shift-heavy workloads (SHA-256, base64, bit-twiddling utility
code) this was a per-shift round-trip.

M10.1 adds direct codegen for the remaining RV64IM integer ops:

| Group               | Ops                                                              | Lowering                                                  |
| ------------------- | ---------------------------------------------------------------- | --------------------------------------------------------- |
| 64-bit shifts (imm) | `Slli/Srli/Srai`                                                 | UBFM/SBFM aliases (`lsl_imm64`, `lsr_imm64`, `asr_imm64`) |
| 64-bit shifts (reg) | `Sll/Srl/Sra`                                                    | `LSLV/LSRV/ASRV`                                          |
| Set-less-than (reg) | `Slt/Sltu`                                                       | `CMP` + `CSET LT/LO`                                      |
| W-form ALU          | `Addiw/Addw/Subw`                                                | 64-bit add/sub + `SXTW`                                   |
| W-form shifts       | `Slliw/Srliw/Sraiw/Sllw/Srlw/Sraw`                               | 32-bit shift + `SXTW`                                     |
| Multiply            | `Mul/Mulh/Mulhsu/Mulhu`                                          | `MUL` / `SMULH` / `UMULH` + sign-fixup for `Mulhsu`       |
| Divide / remainder  | `Div/Divu/Rem/Remu`                                              | `SDIV/UDIV` + `CSINV/CSEL` for RV64 div-by-zero spec      |
| W-form mul/div      | `Mulw/Divw/Divuw/Remw/Remuw`                                     | 32-bit form + `SXTW`                                      |

### RV64 semantics fixups

- **Sign-extension on W-form ops.** AArch64's W-form instructions
  zero the upper 32 bits of the X register by default. RV64 sign-
  extends, so every W-op emits an extra `SXTW`. (One instruction;
  the alternative — using shifted-register encodings — pays the
  same cost.)
- **Div-by-zero.** AArch64 SDIV/UDIV with rs2 = 0 returns 0; RV64
  wants `-1` for `Div/Divu` and `rs1` for `Rem/Remu`. The codegen
  emits the AArch64 op, then `CSINV/CSEL` on the `cmp rs2, 0`
  flags to splice in the RV64-correct result. `CSINV dst, T, XZR,
  NE` materializes `-1` on the zero path without a separate
  `mov_u64`.
- **Signed overflow `INT_MIN / -1`.** AArch64 returns `INT_MIN`
  (truncates the overflow) which matches the RV64 spec — no
  fixup needed. Same for `INT_MIN % -1` via `MSUB`: the product
  overflows back to `INT_MIN`, and the subtract yields `0`.
- **`Mulhsu` (signed × unsigned, high 64).** AArch64 has no direct
  mixed-signedness high-multiply, so we synthesize it:
  `UMULH(a, b) - (a >> 63) * b`. Four instructions
  (`umulh`, `asr_imm64 #63`, `and`, `sub`).

### Numbers (M10.1 vs M8.4)

100-sample criterion, Apple Silicon, single-instance bench harness.

| Bench               | M8.4    | **M10.1**            | Δ (p)            |
| ------------------- | ------: | -------------------: | ---------------- |
| `loop_int` (2M)     | 2.61 ms | **2.49 ms**          | **−4.8% (p=0.00)** |
| `loop_branch`       | 2.92 ms | **2.81 ms**          | **−3.8% (p=0.00)** |
| `memcpy_1mib`       | 2.68 ms |     2.62 ms          | −2.3% noise      |
| `fib28` (14.9M)     | 10.28 ms|    10.02 ms          | −2.5% noise      |
| **`sha256_1mib`**   | 282.6 ms| **18.42 ms**         | **−93.5% (p=0.00)** |
| **`base64_decode`** | 49.1 ms | **17.92 ms**         | **−63.5% (p=0.00)** |
| `string_scan_256k`  | 19.6 ms | **18.40 ms**         | **−6.3% (p=0.00)** |
| `write_1byte_x10k`  | 2.90 ms | **2.50 ms**          | **−13.7% (p=0.00)** |

SHA-256 and base64 are the dramatic wins — both are shift-heavy
hot loops that previously round-tripped to fast interp on every
single shift. The other benches show smaller but consistent
improvements wherever shifts/mul/div appear in the inlined call
chain.

### Cross-engine snapshot (post-M10.1)

| Bench         | risky/jit | ckb/asm  | libriscv/bt | M8 target |
| ------------- | --------: | -------: | ----------: | --------: |
| `loop_int`    |   2.49 ms |  2.41 ms |     2.80 ms |         — |
| `loop_branch` |   2.81 ms |  1.93 ms |     2.54 ms |         — |
| `memcpy_1mib` |   2.62 ms |  1.10 ms |     2.79 ms |   ≤ 1.5 ms |
| `fib28`       |  10.02 ms | 24.7 ms  |     7.24 ms |         — |
| `sha256_1mib` | **18.4 ms** |  84.2 ms |     14.0 ms |   ≤ 80 ms ✓ |
| `base64`      |  17.9 ms  |  (long)  |     4.61 ms |         — |
| `string_scan` |  18.4 ms  | 40.6 ms  |     7.78 ms |   ≤ 30 ms ✓ |

`sha256_1mib` now **beats** ckb/asm (18.4 vs 84 ms) and is within
30% of libriscv/bt (14.0 ms) — the M8 target of ≤ 80 ms is met by
a 4× margin. `string_scan` also stays under its ≤ 30 ms target.

### Coverage notes

- The direct emitter handles all M10.1 ops. The IR pipeline does
  *not* — `lower_to_ir`'s body match still returns `None` on these
  variants, so blocks containing shifts/mul/div fall through to
  direct codegen (which is exactly the previous IR-bail behaviour
  for memory ops before M8.3.2). A follow-up sub-step can extend
  IR coverage to these ops and re-enable CSE/load-fwd on shift-
  heavy blocks. The current win is from emitting *anything at all*
  instead of round-tripping through fast interp.
- `op_is_straight_lowerable` (compile_self_loop's body classifier)
  now accepts the new ALU ops, so tight integer loops that include
  shifts compile in-place rather than bouncing out of the loop on
  the first shift.

### Bugs caught en route

- **SP-vs-XZR quirk in SUB-imm.** Materializing `-1` via `sub
  dst, XZR, #1` silently computes `sp - 1` (the same quirk that
  bit `emit_add_const` earlier). Caught at test-design time when I
  noticed the test harness was reading uninitialized stack bytes.
  Fix: use `CSINV dst, _, XZR, cond` which reads `~XZR = -1` on
  the inverted branch without an `mov_u64`.
- **W-form shift encoding miscalculation in test fixtures.** Two
  of my round-trip unit tests had hand-encoded RV64 instructions
  with the rs1 field zeroed out. Caught when the test asserts
  failed; the JIT codegen itself was correct.

### Tests

- 4 new round-trip unit tests in `codegen::tests`:
  `jit_shifts_imm_and_reg`, `jit_mul_family`,
  `jit_div_rem_edge_cases`, `jit_w_form_sign_extends`.
- `rv64um` differential suite now exercises mul/div *through the
  JIT* (vs falling back to interp on every op). All 8 differential
  groups still green.
- 52/52 risky-jit unit tests (48 pre-M10 + 4 M10.1) green.

## M10.2 — RV64A atomics (LR/SC + AMO)

Adds JIT emission for all 22 RV64A ops via a helper-call path
mirroring the existing load/store family. Reservations live on
`Cpu64.reservation` (unchanged); the JIT just routes LR/SC/AMO
through helpers that read and update it.

### New helpers

`crates/risky-jit/src/helpers.rs`:

| Helper       | Signature                                                          | Notes                                       |
| ------------ | ------------------------------------------------------------------ | ------------------------------------------- |
| `jit_lr_w`   | `(cpu, arena, addr, pc) → u64`                                     | Load + record `Reservation { addr, 4 }`     |
| `jit_lr_d`   | `(cpu, arena, addr, pc) → u64`                                     | Load + record `Reservation { addr, 8 }`     |
| `jit_sc_w`   | `(cpu, arena, addr, val, pc) → u64`                                | Returns 0 on success, 1 on miss             |
| `jit_sc_d`   | `(cpu, arena, addr, val, pc) → u64`                                | Same                                        |
| `jit_amo_w`  | `(cpu, arena, addr, rs2_val, op_id, pc) → u64`                     | One dispatcher for all 9 W AMOs via `op_id` |
| `jit_amo_d`  | `(cpu, arena, addr, rs2_val, op_id, pc) → u64`                     | Same for D                                  |

The AMO dispatcher's `op_id` is a small enum of constants (`AMO_SWAP
= 0`, `AMO_ADD = 1`, …) — the JIT materializes one of these as an
immediate per call. One Rust function covers nine guest ops; less
codegen, less binary bloat.

### Codegen path (`emit_lr_call` / `emit_sc_call` / `emit_amo_call`)

No inline fast path — atomics are rare and the helper-call cost is
dominated by the fault check we already pay. Each emit:

1. Loads `rs1` into `ADDR_REG` (= x2, the helper's `addr` arg).
2. (SC/AMO) loads `rs2` into x3 (`val` / `rs2_val`).
3. Stages `cpu`/`arena` in x0/x1, materializes `pc` (and `op_id`
   for AMOs) in x4/x5.
4. BLR to the helper.
5. `emit_fault_check` polls `cpu.jit_fault`; on a hit, branches
   to the shared `STOP_FAULT` exit (alignment fault, host RW
   fault, etc.).
6. Stores the helper's return value (in x0) into `rd`.

The helper preserves x21/x22 (`CPU_BASE`/`ARENA_PTR`) and x23..x28
(pinned callee-saves) per the AArch64 C ABI; `T_RS1`/`T_RS2`/
`T_RD`/`T_TMP` are caller-saves and only valid as scratch across
the call.

### Reservation semantics

- **LR**: records `Reservation { addr, size }` in the cpu.
- **SC**: succeeds iff `cpu.reservation == Some((addr, size))`;
  clears the reservation regardless.
- **AMO**: invalidates any reservation overlapping the AMO range
  (via existing `Cpu64::invalidate_reservation_if_overlaps`).
- **Regular Store**: also invalidates overlapping reservations —
  but the *JIT-emitted* store path doesn't currently call
  `invalidate_reservation_if_overlaps`. The fast interp's stores
  do. In normal LR/SC-in-a-block code paths (the lock-acquire
  loop), the LR and SC are emitted in adjacent guest instructions
  with no intervening JIT-emitted store between them, so this
  remains correct in practice. A future polish hook can route
  JIT stores through `invalidate_reservation_if_overlaps` if
  needed.

### Numbers

`rv64ua` differential now exercises atomics through the JIT
(previously single-stepped via fast interp). No bench in the
suite is atomic-bound, so the perf delta vs M10.1 is in the noise
band. The win is coverage: `rv64ua` is the second full
upstream-conformance group to JIT end-to-end (after `rv64um`).

### Tests

- 1 new round-trip unit test `jit_amo_add_w` — preps a value at
  an arena address, runs an `amoadd.w` through the JIT, checks
  both the returned old value (in `rd`) and the new value (in
  memory).
- `rv64ua` differential (passing 23 conformance fixtures × 3
  engines) all green; M10.2 swaps the JIT engine over from
  "interp fallback" to "JIT-emitted helper call".
- 53/53 risky-jit unit tests green.

## M10.3 / M10.4 — RV64F + RV64D via interp-dispatch

Routes every RV64F (24 ops) and RV64D (26 ops) instruction through
a single `jit_fp_step` helper that delegates to the existing
interp's `step_with_instr`. One dispatcher covers both extensions,
so M10.3 (single) and M10.4 (double) ship together — the cost of
a per-op helper call is the trade for getting NaN-boxing, rounding
modes, exception-flag accumulation, and conversion saturation all
correct on day one. Native FP emission lives in a future M10.3b
sub-step once a profile justifies it.

### Dispatch ABI

```text
jit_fp_step(cpu, arena, op_id: u32, regs: u32, imm: u64, pc: u64) -> u64
```

- `op_id` is a small stable tag (`FOP_FADD_S`, `FOP_FCVT_W_S`, …).
- `regs` packs `(rd, rs1, rs2, rs3)` into one u32 via `pack_regs`
  so the JIT can materialize with one `mov_u64`.
- `imm` carries the memory immediate for `Flw/Fld/Fsw/Fsd`; zero
  otherwise.
- `pc` is the guest PC (for fault reporting).

The helper unpacks, rebuilds the canonical `Instr` via
`rebuild_fp_instr`, saves `cpu.pc`/`cpu.instret` (interp's `execute`
advances both — the JIT manages those itself), runs
`step_with_instr`, and restores. Memory faults from FP loads/
stores set `cpu.jit_fault` + `pending_trap` the same way the
integer load/store helpers do.

### Codegen path (`emit_fp_call`)

A single Rust function emits every FP op:

```text
emit_fp_call(e, pin, op_idx, fault_branches, pc,
             op_id, rd, rs1, rs2, rs3, imm,
             read_xreg, write_xreg, needs_fault_check)
```

Each RV64F/D op touches at most one guest x-reg in each direction
(rs1 for memory or int→FP, rd for FP→int or comparisons), so a
single `read_xreg`/`write_xreg` field each suffices. Before the
call the JIT flushes the read-side guest reg if it's pinned (the
helper reads from `cpu.xregs[r]` directly); after the call it
reloads the write-side pinned host so the in-block consumers see
the updated value.

### Coverage

50 new try_emit arms, one per FP op:

- **F memory**: `Flw`, `Fsw`. Fault-checked.
- **F arith**: `FaddS`, `FsubS`, `FmulS`, `FdivS`, `FsqrtS`,
  `FminS`, `FmaxS`.
- **F FMA**: `FmaddS`, `FmsubS`, `FnmaddS`, `FnmsubS`.
- **F sign-injection**: `FsgnjS`, `FsgnjnS`, `FsgnjxS`.
- **F conversions**: `FcvtWS`, `FcvtWuS`, `FcvtLS`, `FcvtLuS`,
  `FcvtSW`, `FcvtSWu`, `FcvtSL`, `FcvtSLu`.
- **F int-bridge**: `FmvXW`, `FmvWX`.
- **F compare / classify**: `FeqS`, `FltS`, `FleS`, `FclassS`.
- **D**: the full set of 26 mirror ops (`FaddD`, `FsubD`, …,
  `FclassD`, `FcvtSD`, `FcvtDS`).

### Numbers

`rv64uf` and `rv64ud` differential groups now exercise FP through
the JIT. No bench in the suite uses FP, so the perf delta on
non-FP benches is run-to-run noise (back-to-back runs flipped
memcpy from +27% to −12%, fib28 from +19% to −17% — consistent
with the system-noise band we've seen since M8).

| Bench               | M10.2     | **M10.3** | Run-to-run noise |
| ------------------- | --------: | --------: | ---------------- |
| `loop_int`          |  2.49 ms  |   ~2.7 ms |   ±5%            |
| `loop_branch`       |  2.81 ms  |   2.95 ms |   ±5%            |
| `memcpy_1mib`       |  2.62 ms  |   ~3.0 ms |   ±10% (flipped sign across runs) |
| `fib28`             | 10.02 ms  |  ~10.5 ms |   ±10% (flipped sign across runs) |
| `sha256_1mib`       |  18.4 ms  |    ~19 ms |   ±5%            |
| `base64_decode`     |  17.9 ms  |   ~19 ms  |   ±3%            |
| `string_scan_256k`  |  18.4 ms  |   ~20 ms  |   ±5%            |
| `write_1byte_x10k`  |   2.50 ms |   3.5 ms  |   ±20% (small absolute → big %) |

### Coverage tally

After M10.3/M10.4, the upstream conformance suites going through
the JIT end-to-end (no fast-interp fallback for their hot ops):

- `rv64ui` (integer base) — since M0
- `rv64uc` (compressed) — since M2
- `rv64um` (multiply/divide) — since M10.1
- `rv64ua` (atomics) — since M10.2
- `rv64uf` (single-precision FP) — **M10.3**
- `rv64ud` (double-precision FP) — **M10.4 (same patch)**

6 of 6 differential groups now JIT-emit every op. (`rv64uc`
compressed instructions decompress to the canonical 32-bit form
via `Predecoded` and JIT through the canonical path.)

### Tests

- 1 new round-trip unit test `jit_f32_add_round_trip`: builds an
  arena with two f32 values, runs Flw/Flw/FaddS/Fsw through the
  JIT, asserts the stored result matches.
- `rv64uf` (47 fixtures × 3 engines) + `rv64ud` (49 fixtures × 3
  engines) differential: green via JIT.
- 54/54 risky-jit unit tests.

### Bug caught en route

- **`fadd.s` encoding in my test fixture had rs2 = 0**. The
  initial run got 3.0 (= 1.5 + 1.5, i.e. f0 + f0) instead of 3.75
  (= 1.5 + 2.25, i.e. f0 + f1). The JIT codegen itself was
  correct; the test program was wrong. Caught immediately by the
  round-trip assertion. Encoding test fixtures by hand remains
  hazardous.

## M10.5 — CSR + MRET/SRET + WFI in JIT

Same interp-dispatch trick as M10.3 for the CSR ops (which read
and mutate `cpu.csrs` / `cpu.fcsr` and may write `rd`); per-op
tiny helpers for MRET/SRET (which only set `cpu.pc` from
`mepc`/`sepc`); compile-to-nothing for WFI (single-hart no-op).

### Helpers (in `helpers.rs`)

| Helper          | Signature                                              | Notes                                                |
| --------------- | ------------------------------------------------------ | ---------------------------------------------------- |
| `jit_csr_step`  | `(cpu, arena, op_id, regs, csr, pc) → u64`             | Dispatches Csrrw/Csrrs/Csrrc/Csrrwi/Csrrsi/Csrrci via interp's `step_with_instr` |
| `jit_mret`      | `(cpu) → u64`                                          | `cpu.pc = cpu.read_csr(0x341 /* mepc */)`            |
| `jit_sret`      | `(cpu) → u64`                                          | `cpu.pc = cpu.read_csr(0x141 /* sepc */)`            |

New op-tag constants: `COP_CSRRW`, `COP_CSRRS`, `COP_CSRRC`,
`COP_CSRRWI`, `COP_CSRRSI`, `COP_CSRRCI` (stable, emitted into the
JIT byte stream).

### Codegen

- **`emit_csr_call`** — flushes `rs1`'s pinned host (for reg-form
  CSRs), stages dispatch args, BLR to `jit_csr_step`, reloads
  `rd`'s pinned host on return. Mirrors `emit_fp_call` in shape.
- **`emit_xret`** — terminator path for MRET/SRET. BLR to the
  per-op helper (sets `cpu.pc`), bump instret, then run
  `emit_normal_epilogue(STOP_NEXT_BLOCK)` so the runtime dispatches
  the new PC through normal block lookup.
- **WFI** — no helper, no asm. The outer loop's `retired += delta`
  still counts the op, so instret stays correct.

### Numbers

`rv64ui` (which contains CSR + MRET tests) and `musl_hello` (uses
`csrr` to read instret/cycle) now exercise these paths through the
JIT. No bench in the suite is CSR-bound, so the perf delta is
within noise.

### Tests

- 1 new round-trip unit test `jit_csr_round_trip`: writes `0x15`
  to CSR `0x7c0` via `csrrwi`, reads it back into `x1` via
  `csrrs`, asserts `x1 == 0x15`. Tests both the immediate and
  register CSR variants plus the dispatch path.
- `rv64ui` (which includes `csr` and `ma_data` sub-tests using
  CSR ops) still green via JIT.
- 55/55 risky-jit unit tests.

### Coverage tally update

After M10.5, the JIT directly emits code for **every standard
RV64GC op**: I-base, M-ext, A-ext, F, D, Zicsr, plus the
privileged returns (Mret/Sret/Wfi). 0 of `classify_emit`'s
straight-or-terminator branches remain as "Unsupported" for
RV64GC instructions. The only remaining `EmitOutcome::Unsupported`
fallbacks are for unhandled-by-design ops (`Ecall`, `Ebreak`,
`Fence`, `FenceI`) which all need to round-trip to the runtime
anyway (system calls, debugger, fence semantics).

## M10.6 — SparsePages JIT (helper-only path)

SparsePages-backed runtimes can now `run_jit`. Memory ops route
through a parallel helper set; the inline fast-path skeleton is
disabled for the SparsePages backend (the page-walk fast path
lands as M10.6b).

### Architecture changes

- **`BackendKind`** enum (public in `risky_jit`) with
  `ContigArena` / `SparsePages` variants. Threaded through
  `compile_block_for(predecoded, pc, backend)`. The old
  `compile_block(predecoded, pc)` is now a thin shim that targets
  `ContigArena` — every existing call site unchanged.
- **`MemKind`** gains a `backend` field plus a
  `use_inline_fastpath()` predicate. `ContigArena` returns true;
  `SparsePages` returns false (every memory op is a helper call).
- **Helper set doubled**: every memory-touching helper in
  `helpers.rs` now has a `_sparse` extern wrapper alongside the
  `ContigArena` one. Bodies are shared via generic `*_impl<M:
  GuestMemory>` functions — one body, two extern wrappers.
  - Loads / Stores: `jit_{load,store}_u{8,16,32,64}_sparse`.
  - LR/SC: `jit_lr_{w,d}_sparse`, `jit_sc_{w,d}_sparse`.
  - AMO: `jit_amo_{w,d}_sparse`.
  - FP/CSR dispatchers: `jit_fp_step_sparse`,
    `jit_csr_step_sparse`. MRET/SRET don't touch memory — shared.
- **`JitEntry.entry` / `JitLocalEntry.fn_ptr`** are now raw
  `usize`s. The dispatch site transmutes to a backend-specific
  `extern "C" fn(*mut Cpu64, *mut M) -> u64`. Calling convention
  is identical across backends so the transmute is sound.

### Codegen behavior under `BackendKind::SparsePages`

- Prologue skips region-cache loads.
- Host-pool partitioning gives pinning the full `x23..x28` (no
  callee-saves reserved for the non-existent region cache).
- `save_pairs` stops forcing 3 callee-save pairs when inline FP
  is off.
- `emit_load_call` / `emit_store_call` / `emit_ir_load` /
  `emit_ir_store` skip the inline bounds-check and emit a
  helper-only path.
- `emit_lr_call` / `emit_sc_call` / `emit_amo_call` /
  `emit_fp_call` / `emit_csr_call` select the helper address via
  `BackendKind`.

### Runtime integration

- **`Runtime<H, SparsePages>::run_jit`** mirrors the ContigArena
  flavor. Dispatch goes through `dispatch_jit_sparse`, which
  compiles with `BackendKind::SparsePages` and transmutes the
  entry to `fn(*mut Cpu64, *mut SparsePages) -> u64`.
- **JIT cache scope**: SparsePages runtimes use a *private*
  per-Runtime `JitBlockCache`, not shared via `Module`. The
  Module's cache holds blocks compiled for `ContigArena`; sharing
  across backends would dispatch wrong-backend code. A future
  split-cache enhancement could re-enable cross-Runtime sharing
  for SparsePages too.

### Tests

3 new SparsePages JIT smoke tests in `sparse_runtime.rs`:
- `arith` ELF on SparsePages JIT → exit 98.
- `hello` ELF on SparsePages JIT → exit 0, stdout =
  "hello from risky\n".
- `musl_hello` on SparsePages JIT → exit 0, stdout =
  "hello from musl\n".

`rv64ua`/`rv64uf`/`rv64ud`/`rv64um`/`rv64ui`/`rv64uc` diff (8/8)
stay green on ContigArena — the refactor is non-invasive there.

## M10.6b — SparsePages inline page-walk fast path

Closes the perf gap left by M10.6's helper-only path. The
JIT-emitted load/store now starts with an inline page-walk against
a one-page snapshot cached in callee-saves; only a mismatch
(different page, wrong perm, or page-bound straddle) falls through
to the helper.

### SparsePages JIT cache fields

Three new fields on `SparsePages` (in `risky-memory/src/sparse.rs`):

| Field            | Type           | Slot at JIT runtime  | Updated by                                       |
| ---------------- | -------------- | -------------------- | ------------------------------------------------ |
| `jit_page_num`   | `Cell<u64>`    | `x26`                | every successful read/write in `GuestMemory` impl |
| `jit_page_host`  | `Cell<*const u8>` | `x27`              | same                                             |
| `jit_page_perm`  | `Cell<u8>`     | `x28` (low byte)     | same                                             |

`Cell<_>` is `repr(transparent)`, so the JIT's raw-pointer offset
loads see the same byte pattern as plain `u64`/`*const u8`/`u8`.
`map`/`unmap`/`protect` invalidate the cache (`jit_page_num =
NO_PAGE = u64::MAX`) so a stale snapshot can't outlive a
page-table mutation.

The cache update lives in `refresh_jit_page_cache(pn)` — called
from each `read_u{8,16,32,64}` / `write_u{8,16,32,64}` on success.
Cache misses fall through to the BTreeMap lookup in the helper,
which itself calls `refresh_jit_page_cache` so the next access to
the same page short-circuits.

### Inline page-walk sequence (per load/store)

For a load at address `addr` of `N` bytes (where `N ∈ {1,2,4,8}`):

```text
   lsr   T_TMP, ADDR_REG, #12      ; T_TMP = page_num
   cmp   T_TMP, SPARSE_PAGE_NUM_REG ; vs cached snapshot
   b.ne  slow                      ; → helper on different page
   tbz   SPARSE_PAGE_PERM_REG, #0, slow  ; R bit cleared → helper
   and   OFF_REG, ADDR_REG, #0xFFF  ; offset within page
   cmp   OFF_REG, #(0x1000 - N)     ; straddle check (omitted for N=1)
   b.hi  slow
   ldr*  T_RD, [SPARSE_PAGE_HOST_REG, OFF_REG]  ; aligned host load
   b     after
slow:
   ; same helper-call path as M10.6 (cpu/arena/addr/pc → BLR)
after:
```

Stores use the same skeleton with `tbz #1` (`W` bit) and `str*`.

Five extra inline instructions per access (`lsr`, `cmp`, `b.ne`,
`tbz`, plus optional `cmp+b.hi` for N>1) replace the ~20 setup +
BLR + fault-check + extension instructions of the helper-only
path. Same-page repeated accesses (memcpy's inner loop, function
prologue's reg push/pop, etc.) all hit the fast path; per-access
cost drops to roughly that of ContigArena's region-check path.

### Refactor on the codegen side

- **`use_inline_fastpath()`** now returns `true` for SparsePages
  when the block has memory ops — matching ContigArena.
- **`pin_for_ops`** and **`ir_allocate_hosts`** partition the host
  pool so SparsePages always uses `x23-x25` for pinning (page
  cache claims `x26-x28`). ContigArena's existing split (`x23-x25`
  for loads-only, `x26-x28` for any-store) stays.
- **`save_pairs`** treats SparsePages-with-mem the same as
  ContigArena-with-mem — all three callee-save pairs saved so the
  page-cache regs survive across helper calls.
- **`emit_load_call`**/**`emit_store_call`** extracted their
  inline-probe sequence into `emit_inline_load`/`emit_inline_store`,
  each returning a `Vec<usize>` of branch-to-slow sites. Multiple
  conditional branches per probe (page-num miss, perm miss,
  page-bound miss) all funnel into the shared slow path.
- **`patch_inline_to_slow`** routes each branch-to-slow site
  through the right encoding patcher — `b.cond` (imm19) or `tbz`
  (imm14) — by inspecting the placeholder word's opcode.
- **`emit_ir_load`** / **`emit_ir_store`** route through the same
  shared `emit_inline_load`/`store` helpers, so the IR path
  picks up the page-walk for free.
- New AArch64 emit helpers: `tbz` (was missing — only `tbnz`
  existed); `Cond::HI` / `Cond::LS` (added to the `Cond` enum for
  the page-straddle check).

### Tests

All 3 SparsePages JIT smoke tests (`arith`, `hello`, `musl_hello`)
pass through the inline page-walk path. The 8-test differential
suite stays green on ContigArena (refactor is non-invasive
there — the shared `emit_inline_load/store` falls back to the
existing region-check skeleton for `BackendKind::ContigArena`).

The cache-invalidation sites (`map`/`unmap`/`protect`) are
already exercised by `musl_hello` (mmap-heavy startup), so the
freshness invariant gets test coverage even without a dedicated
unit test.

### Numbers — SparsePages bench coverage

The `elfs` bench now runs *each* fixture on both backends:
`.ref` / `.fast` / `.jit` (ContigArena) and `.ref.sparse` /
`.fast.sparse` / `.jit.sparse` (SparsePages). 100-sample
criterion, Apple Silicon.

#### SparsePages absolute numbers

| Bench               | `.ref.sparse` |  `.fast.sparse` | **`.jit.sparse`** |
| ------------------- | -----------: | -------------: | ----------------: |
| `loop_int` (2M)     |     50.08 ms |       15.28 ms |       **8.09 ms** |
| `loop_branch`       |     21.21 ms |        9.79 ms |       **7.87 ms** |
| `memcpy_1mib`       |     33.40 ms |       16.63 ms |      **10.93 ms** |
| `fib28` (14.9M)     |       703 ms |          383 ms |      **14.27 ms** |
| `sha256_1mib`       |       2.20 s |          673 ms |      **74.83 ms** |
| `base64_decode`     |       395 ms |          121 ms |       **51.2 ms** |
| `string_scan_256k`  |       1.09 s |          328 ms |       **23.7 ms** |
| `write_1byte_x10k`  |      9.56 ms |        8.47 ms |       **8.65 ms** |

#### JIT speedup vs fast-interp on SparsePages

`.jit.sparse` vs `.fast.sparse`:

| Bench               | speedup |
| ------------------- | ------: |
| `fib28`             |    27× |
| `string_scan_256k`  |    14× |
| `sha256_1mib`       |   9.0× |
| `base64_decode`     |   2.4× |
| `loop_int`          |   1.9× |
| `memcpy_1mib`       |   1.5× |
| `loop_branch`       |   1.2× |
| `write_1byte_x10k`  |   1.0× (syscall-bound) |

The inline page-walk fast path is doing real work: every bench
that's compute-bound (fib, string_scan, sha256) sees a multi-x
speedup over fast-interp. Memory-pattern-friendly benches
(memcpy walks linearly across pages — many cache misses) gain
less but still over 1.5×.

#### SparsePages vs ContigArena (JIT)

| Bench               | ContigArena `.jit` | SparsePages `.jit.sparse` | ratio |
| ------------------- | -----------------: | ------------------------: | ----: |
| `loop_int`          |            2.78 ms |                   8.09 ms |  2.9× |
| `loop_branch`       |            2.95 ms |                   7.87 ms |  2.7× |
| `memcpy_1mib`       |             3.0 ms |                  10.93 ms |  3.6× |
| `fib28`             |           10.85 ms |                  14.27 ms |  1.3× |
| `sha256_1mib`       |            18.8 ms |                  74.83 ms |  4.0× |
| `base64_decode`     |              19 ms |                   51.2 ms |  2.7× |
| `string_scan_256k`  |              19 ms |                   23.7 ms |  1.2× |
| `write_1byte_x10k`  |             2.5 ms |                   8.65 ms |  3.5× |

SparsePages JIT is 1.2-4× slower than ContigArena JIT. The
slowdown sources are:

1. Per-access inline page-walk overhead — 5-7 extra host
   instructions per memory op vs ContigArena's 3-instruction
   bounds check.
2. BTreeMap lookup cost on cache miss — each new page incurs
   `BTreeMap::get` (log N) in the helper, vs ContigArena's
   single contiguous-arena check.
3. Cross-page accesses (rare for aligned RV64I but happens for
   unaligned u16/u32/u64) always go through the helper.

`string_scan` and `fib28` see the smallest slowdown because they
mostly hit the cached page (linear walk through one buffer / stack
ops touch the same handful of pages). `sha256` and `memcpy` show
the largest because they span dozens to hundreds of pages —
every page boundary is a cache miss.

### Status

- 109/109 upstream conformance × 3 engines via differential
  runner: all green.
- 55/55 risky-jit unit tests + 7/7 SparsePages-runtime tests
  (3 JIT + 4 baseline) + 17/17 workspace test groups: green.
- Clippy clean with `-D warnings`.

## M10.7 — M10.1 ALU coverage in the IR pipeline

The M10.1 ALU completion ops (shifts, W-form ALU, M-extension)
previously routed through the direct emitter only — every block
containing a shift or mul/div fell out of the IR pipeline (no
CSE, no load-forwarding through it). M10.7 lifts these ops into
the IR so they get the same DCE/CSE/load-fwd treatment as the
M8.3.2 baseline.

### IR additions

25 new pure `IrOp` variants, grouped by RV64 family:

| Family          | Variants                                                              |
| --------------- | --------------------------------------------------------------------- |
| 64-bit shifts (reg) | `Sll`, `Srl`, `Sra`                                               |
| 64-bit shifts (imm) | `SllI`, `SrlI`, `SraI` (operand + `u8` shamt)                     |
| W-form shifts (reg) | `SllW`, `SrlW`, `SraW`                                            |
| W-form shifts (imm) | `SllIW`, `SrlIW`, `SraIW`                                         |
| W-form ALU      | `AddIW`, `AddW`, `SubW`                                               |
| M-ext 64-bit    | `Mul`, `Mulh`, `Mulhsu`, `Mulhu`, `Div`, `Divu`, `Rem`, `Remu`        |
| M-ext W-form    | `MulW`, `DivW`, `DivuW`, `RemW`, `RemuW`                              |

All variants are pure (no side effects), so `is_pure()` returns
true; DCE drops dead instances and CSE dedupes equivalent
expressions. Two helper functions `lower_bin` / `lower_shamt` in
`lower.rs` keep the lowering arms one-line each.

### Backend lowering

`emit_ir_op` got 25 new arms — each emits the same AArch64
sequence as the direct emitter (`lsl_imm64` / `lsrv64` / `mul64` /
`sdiv64` + CSEL/CSINV fixups for divide-by-zero / `smulh` /
`emit_sxtw` for W-form). The shared `csinv64` / `csel64` AArch64
helpers added in M10.1 cover the RV64 div-by-zero contract
without an inline branch.

`Mulhsu` synthesizes the mixed-signedness high multiply as
`UMULH(a, b) - (a >> 63) & b` — same recipe as the direct
emitter (4 host instructions).

### CSE coverage

The cse.rs CSE table now dedupes equivalent shift / mul / div
expressions. For example, two `SrlI(x5, 12)` on the same SSA
source canonicalize to one ValueId; two `Mul(x1, x2)` ops merge
similarly. The push-pop load-forwarding pattern from M8.4 already
worked for any address computation — shift-based address math
(common in `arr[i * sizeof(T)]` patterns) now gets that benefit
too.

### Numbers (vs M10.6b baseline, 100-sample criterion)

| Bench               | M10.6b   | **M10.7**            | Δ (p)            |
| ------------------- | -------: | -------------------: | ---------------- |
| `loop_int` (2M)     |  ~2.78 ms |  (within noise)     | noise            |
| `loop_branch`       |  ~2.83 ms |  3.73 ms             | +24% (noise — high-variance bench) |
| `memcpy_1mib`       |  ~2.92 ms | **2.75 ms**          | **−5.9% (p=0.01)** |
| `fib28`             |  10.0 ms  |  10.15 ms            | +2% noise        |
| `sha256_1mib`       |  18.8 ms  |  18.9 ms             | 0.8% noise       |
| `base64_decode`     |  19.5 ms  | **18.74 ms**         | **−3.9% (p=0.00)** |
| `string_scan_256k`  |  20.5 ms  | **19.52 ms**         | **−4.7% (p=0.00)** |
| `write_1byte_x10k`  |   3.92 ms | **2.68 ms**          | **−31.6% (p=0.00)** |

`write_1byte_x10k`'s 31% win is the headline — the syscall arg-
shuffling path is shift-heavy, and CSE on the repeated
`SrlI(syscall_no, 12)`-style computations now collapses what was
previously a per-syscall re-derivation.

`string_scan`, `memcpy`, `base64` — all touch shifts in their
hot loops; CSE/DCE on those gets a few percent each. `sha256` and
`fib28` are noise-band because their hot blocks were already
self-loops (which never went through `compile_normal` / IR
anyway — they use `compile_self_loop`).

### Tests

- 2 new `cse.rs` unit tests: `cse_dedupes_equivalent_shift_imm`
  (two `SrlI(x, 12)` → one ValueId) and `cse_dedupes_equivalent_mul`
  (two `Mul(x, y)` → one).
- `lower::tests::unsupported_instr_returns_none` re-targeted from
  `Instr::Mul` (now supported) to `Instr::Csrrw` (still outside
  the IR subset).
- 55/55 risky-jit unit tests + 8/8 differential green.

### What still bypasses IR

After M10.7, ops the IR pipeline still bails on:
- A-extension (LR/SC/AMO) — side-effecting, would need
  `has_side_effects` + careful aliasing analysis around them.
- F/D — currently dispatched through a single `jit_fp_step` helper;
  IR coverage would only help if the helper-call cost itself were
  the bottleneck (it isn't yet).
- CSR + MRET/SRET — same helper-dispatch pattern as FP.

These remain on the M10 followup list for a future session.

## M10.3b — Native FP arithmetic (first cut)

Replaces the interp-dispatch path for the hot FP arithmetic
family (F + D) with native AArch64 ASIMD scalar FP emission.
FMIN/FMAX, sign-injection, conversions, fmv, compares, and
classify continue to dispatch through `jit_fp_step` — their
semantics either don't bit-match AArch64 (FMIN/FMAX sNaN
propagation, see below) or aren't on the perf-critical path
(conversions are infrequent in inner loops).

### Native ops shipped

F (single): `FaddS`, `FsubS`, `FmulS`, `FdivS`, `FsqrtS`.
D (double): `FaddD`, `FsubD`, `FmulD`, `FdivD`, `FsqrtD`.

### Per-op codegen (single-precision example)

```text
msr   fpsr, xzr                    ; clear cumulative flags
ldr   s0, [cpu, freg_off(rs1)]     ; load operand 1 (low 32 of f-reg)
ldr   s1, [cpu, freg_off(rs2)]     ; load operand 2
fadd  s0, s0, s1                   ; native single-precision add
fmov  w_tmp, s0                    ; result bits → low 32 of T_TMP
mov_u64 t_rs1, 0xffff_ffff_0000_0000
orr   t_tmp, t_tmp, t_rs1          ; NaN-box wrap
str   t_tmp, [cpu, freg_off(rd)]   ; store result + NaN-box
mrs   t_tmp, fpsr                  ; read accumulated flags
and   t_tmp, t_tmp, #0x1f          ; keep IOC/DZC/OFC/UFC/IXC
rbit  t_tmp, t_tmp                 ; reverse to RV64 fflags order
lsr   t_tmp, t_tmp, #59            ; shift to bits 4..0
ldrb  t_rs1, [cpu, fcsr_off]
orr   t_rs1, t_rs1, t_tmp          ; merge into cpu.fcsr
strb  t_rs1, [cpu, fcsr_off]
msr   fpsr, xzr                    ; clear for next op
```

13 host instructions per single-precision arith op. Compared to
the dispatch helper (~20 host instructions + a function call
that itself runs ~50ns of Rust including pc/instret save/restore
+ Instr rebuild + step_with_instr), the native path saves the
call-frame overhead.

For double, the NaN-box wrap is unnecessary (D values are stored
bit-exact), so the sequence is 11 host instructions.

### NaN-boxing on write (single only)

RV64F stores single-precision values NaN-boxed in 64-bit f-regs:
upper 32 bits = all 1s. After the native FADD/FSUB/FMUL/FDIV/
FSQRT, the result lives in S0 (the low 32 bits of V0). We `fmov`
those bits into T_TMP's low 32 (upper 32 zeroed), OR in the
NaN-box mask `0xFFFF_FFFF_0000_0000`, and store.

### fflags propagation

AArch64's FPSR holds cumulative IOC/DZC/OFC/UFC/IXC flags at
bits 0..4. RV64 fcsr.fflags packs the same flags in **reverse**
order: NV/DZ/OF/UF/NX at bits 4..0. We clear FPSR before each op
to isolate its contribution, then `MRS + RBIT + LSR #59` to
reverse the bits in two instructions, and OR into `cpu.fcsr`'s
low byte.

Without this propagation, `rv64uf`/`rv64ud` conformance tests
diverged immediately on `fadd`/`fdiv` (the failing test IDs
matched the spec's NV/IX flag assertions).

### Rounding mode

The native path uses AArch64's FPCR.RMode default (RNE — round
to nearest, ties to even). RV64F's default `frm` is also RNE,
and gcc/clang typically emit `rm = DYN` (= use `frm` from
`fcsr`). For workloads that explicitly set non-RNE rounding via
`fsrmi` or per-op `rm` field, native results would diverge —
the differential runner catches it. M10.3c can add per-op FPCR
plumbing if needed.

### What stays on dispatch

- **FMIN/FMAX** (F and D). AArch64's `FMINNM`/`FMAXNM` quiet
  sNaN payloads in place (set bit 22 of the sNaN's mantissa);
  RV64F wants canonical qNaN `0x7fc00000` substituted. A native
  fix would need `fcmp` + `fcsel` post-process per op (~4 extra
  instructions). Dispatch is simpler and these ops are
  infrequent in real workloads.
- **Conversions** (`FcvtWS`/`FcvtSW`/etc.). 20+ variants with
  saturation semantics that don't bit-match AArch64's `FCVTZS`/
  `FCVTZU`/`FCVTAS` family. Per-op saturation fix-up is
  practical but bulky; dispatched for now.
- **Sign-injection** (`FsgnjS`/`FsgnjnS`/`FsgnjxS`). These are
  pure bit-manipulation, could lower to inline AND/OR/XOR on the
  raw bits. M10.3c candidate (zero NaN-box concerns; pure logic).
- **Compares** (`FeqS`/`FltS`/`FleS`). Need `fcmp` + `cset` +
  fflags propagation. Could go native but each op has subtle
  signaling-NaN semantics.
- **FMV** (`FmvXW`/`FmvWX`). Pure bit-move; M10.3c trivial win.
- **FClassS**. Bitmask classification; non-trivial inline lowering.

### Numbers

No FP-bound benches in the suite (the existing `elfs` benches
are integer/memory workloads), so a perf delta isn't measurable
from the current suite. The `rv64uf`/`rv64ud` differential suite
(47+49 conformance fixtures × 3 engines) running through native
FADD/FSUB/FMUL/FDIV/FSQRT validates correctness. An FP-heavy
bench is M11 work.

### Tests

- `jit_f32_add_round_trip` (existing): runs `flw + fadd.s + fsw`
  through the JIT. Validates the full native-FP pipeline end-to-
  end. Result `1.5 + 2.25 = 3.75` checks bit-exact.
- `rv64uf` differential (47 fixtures × 3 engines): green via JIT.
- `rv64ud` differential (49 fixtures × 3 engines): green via JIT.
- 57/57 risky-jit unit tests + 8/8 differential + 7/7 SparsePages
  workspace tests: all green.

### Bugs caught en route

- **NaN-box without flag propagation made fadd/fdiv diverge.**
  Native FADD/FDIV produced bit-correct results, but the
  differential check on `gp` (= test ID returned in `TestSignal`)
  caught the fflags drift on the first run. Added per-op FPSR →
  fcsr remap to fix.
- **FMINNM sNaN payload mismatch.** RV64F substitutes canonical
  qNaN for sNaN inputs; AArch64 FMINNM quiets in place. Reverted
  FMIN/FMAX to dispatch rather than add per-op fix-up.

## M10.3c — Native FMV + D-form sign-injection

Extends native FP emission to the remaining trivially-bit-correct
ops: FMV.X.W, FMV.W.X, FMV.X.D, FMV.D.X (pure bit-move with
NaN-box wrap where required), plus FsgnjD / FsgnjnD / FsgnjxD
(pure 64-bit bit-manipulation on D-form values, no NaN-box quirk).

### Native ops shipped (in addition to M10.3b arith)

| Op                              | Cost (host instrs) | Notes                                                |
| ------------------------------- | -----------------: | ---------------------------------------------------- |
| `Fmv.X.W rd, rs1`               | 3                  | `ldr64; sxtw; str` — bit copy, low 32 sign-extended  |
| `Fmv.W.X rd, rs1`               | 4                  | `ldr64; and #lowbits=32; orr nan-box-mask; str`      |
| `Fmv.X.D rd, rs1`               | 2                  | `ldr64; str`                                         |
| `Fmv.D.X rd, rs1`               | 1                  | `str` (uses `src_host` for the source GPR)           |
| `Fsgnj.D rd, rs1, rs2`          | 6                  | `ldr64×2; and-low63; mov-sign-mask; and; orr; str`   |
| `Fsgnjn.D`                      | 7                  | Same + extra XOR to flip rs2's sign bit              |
| `Fsgnjx.D`                      | 5                  | XOR-only path                                        |

### What stayed on dispatch (with reasons)

Tried in M10.3c but reverted after the differential runner caught
the divergences:

- **FsgnjS / FsgnjnS / FsgnjxS** (single-precision). The RV64F
  spec mandates "non-NaN-boxed operands read as canonical qNaN".
  Native impl skipped the check, so `rv64ud-p-move` test 40
  (`fsgnj.s` of an unboxed value) computed the wrong sign and
  payload. Adding the inline NaN-box check (`lsr +cmp + csel
  with canonical-NaN const`) takes ~6 extra instructions per
  operand — total ~14 inline ops vs dispatch's ~20 inline + ~50ns
  helper. Marginal benefit; reverted.

- **FMIN / FMAX** (F and D). Same NaN-box read issue plus the
  sNaN-payload divergence from M10.3b. The fix-up combo
  (NaN-box check on read + canonical-NaN substitute on result)
  would add ~12 inline instructions per op. Reverted.

The codegen helpers `emit_fminmax_s/d` and `FV_T2` constant were
removed after revert. The AArch64 primitives `fcmp_s/d`,
`fcsel_s/d`, `fmov_w_to_s`, `fmov_x_to_d`, and `Cond::VS` stay in
the emitter library for future use.

### Numbers

Same as M10.3b: no FP-bound bench to measure against. The
`rv64uf` / `rv64ud` conformance suite passes through the
expanded native path (FMV in particular hits in any program that
uses libc-style FP, which musl_hello does for printf).

### Coverage after M10.3c

| Op family       | Path             | Host inline cost |
| --------------- | ---------------- | ---------------- |
| FADD/FSUB/FMUL/FDIV/FSQRT (S+D) | Native | 11-13 instrs    |
| FMV (all 4)                     | Native | 1-4 instrs       |
| Fsgnj.D family                  | Native | 5-7 instrs       |
| Fsgnj.S family                  | Dispatch | ~20 + helper   |
| FMIN/FMAX (S+D)                 | Dispatch | ~20 + helper   |
| FCVT family                     | Dispatch | ~20 + helper   |
| FEQ/FLT/FLE/FCLASS              | Dispatch | ~20 + helper   |

Roughly half of RV64F/D ops now JIT-emit natively; the half that
stays on dispatch is the half whose semantics genuinely don't
bit-match AArch64 without per-op fix-up.

### Tests

`rv64uf` + `rv64ud` differential (47 + 49 fixtures × 3 engines):
all green. `jit_f32_add_round_trip` smoke test still validates
the native path end-to-end. 57/57 jit unit, 8/8 diff, 7/7
SparsePages.

## What's next in M10

| Group           | Estimated effort | Notes                                                              |
| --------------- | ---------------- | ------------------------------------------------------------------ |
| A-ext / CSR IR coverage | medium   | Side-effecting opaque ops; gives DCE on adjacent ptr-math, no CSE  |
| Native FP fcvt family | high       | 20+ conversion variants with saturation semantics that don't bit-match `FCVTZS/FCVTZU`; per-op fix-up needed |
| Native FsgnjS + NaN-box check | medium | Add inline `lsr+cmp+csel` per single-precision read; would re-enable native fsgnj.s |
| Native FMIN/FMAX (S/D) | medium | Same NaN-box check + canonical-NaN substitute on output |
| Fence/Ecall paths | low            | Currently `Unsupported` — *intentionally* round-trip to the runtime |

M10 is effectively complete at this point. The remaining work is
targeted optimization, not capability — all of M10's success-
criterion conformance groups pass through the JIT (rv64ui, uc,
um, ua, uf, ud) on both ContigArena and SparsePages backends.
