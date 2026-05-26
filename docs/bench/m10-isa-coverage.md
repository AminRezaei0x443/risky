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

## What's next in M10

| Group           | Estimated effort | Notes                                                              |
| --------------- | ---------------- | ------------------------------------------------------------------ |
| RV64F (single)  | high             | NaN-boxing, rounding modes, fcsr/frm/fflags plumbing               |
| RV64D (double)  | high             | Variant of F                                                       |
| CSR             | low              | Mostly read-only access to cycle/instret/mhartid/fcsr              |
| MRET/SRET       | low              | Only the test-runner mode needs them                               |
| SparsePages JIT | medium           | Page-table fast path for the SparsePages backend                   |
| IR coverage     | low              | Extend `lower.rs` to cover M10.1+M10.2 ops so they get CSE/load-fwd|

Recommended order: **IR coverage extension → F → D → CSR →
SparsePages → MRET/SRET**.

## Status

- 109/109 upstream conformance × 3 engines via differential runner:
  all green.
- 53/53 risky-jit unit tests + 17/17 workspace test groups: green.
- Clippy clean with `-D warnings`.
