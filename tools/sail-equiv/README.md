# Sail equivalence

The crate [`risky-sail-equiv`](../../crates/risky-sail-equiv) checks Risky's
reference interpreter (`risky_core::step`) against the
[Sail RISC-V model](https://github.com/riscv/sail-riscv), one instruction
form at a time. For each form, Kani proves that Risky agrees with the Sail
execution path that applies, for all values of the opcode's immediate
fields, all register values, every instruction address, and all memory
contents. Most multiplications and divisions are proved for bounded operands
(see [Scope](#scope)).

## How it works

1. **Traces.** [Isla](https://github.com/rems-project/isla) executes the
   Sail model symbolically (`isla-footprint`) on an opcode whose register
   fields are concrete and whose immediate fields are symbolic. It reports
   one trace per execution path: the path condition, the registers and
   memory it reads and writes, and the `ExecutionResult` of `execute`.
2. **Specifications.** [`gen.py`](gen.py) translates every trace into a
   straight-line Rust function over bit-vectors. It returns `None` when its
   path condition fails, and otherwise records the path's effects.
   The output is
   [`generated.rs`](../../crates/risky-sail-equiv/src/generated.rs),
   with one `check_<form>` function and one Kani proof per form.
3. **Comparison.** [`check.rs`](../../crates/risky-sail-equiv/src/check.rs)
   runs Risky's decoder and interpreter on a memory that records every
   access. Every encoding of a form must decode to the same instruction, or
   to `Illegal` if the encoding is reserved. The proof then runs
   `step_with_instr` on that instruction: this is `step` after the fetch,
   and it keeps Kani from encoding every other instruction. The random test
   also runs `step` itself and requires identical results. Exactly one
   Sail path must hold for each input (so the paths cover every input and
   are disjoint), and it must agree with Risky:
   - **Retire:** the same integer registers, next PC, and sequence of memory
     reads and writes (address, size, and stored value).
   - **Exception:** the same trap, for the same instruction (its PC) and
     address, with no change to registers or memory. Sail's `Trap(..)`,
     which only `ECALL` returns here, must be Risky's `EnvCall`.

`cargo test -p risky-sail-equiv` runs the same checks on 20,000
pseudo-random inputs per form (2,000 in debug builds), biased toward
boundary values. It takes about 20 seconds in a release build. Four bugs
planted in the interpreter were each caught by that test: a wrong `SRAW`
shift mask, `BLTU` comparing with `<=`, `MULHSU` treating `rs2` as signed,
and a wrong `REMU` result.

## Scope

278 forms. Each instruction is checked with three register patterns:
distinct registers (`rd = x1, rs1 = x2, rs2 = x3`), `rd = x0`, and all
registers equal (`x5`).

- **RV64I**, including `ECALL`, `EBREAK`, `FENCE`, `FENCE.TSO`, and
  `FENCE.I`. `FENCE` is checked for every `pred` (with `succ` = rw) and
  every `succ` (with `pred` = rw), as two forms. With both fields symbolic,
  the proof needs more memory than a CI runner has.
- **M.** `MUL` and `MULW` are proved for all values. The other
  multiplications, divisions, and remainders are proved for bounded
  operands. Kani's SAT backend cannot prove two 64-bit (or 32-bit)
  dividers or multipliers equal, and Sail's and Risky's are separate
  circuits. In these 33 proofs, the low 64 bits of each operand (the low
  32 bits for the word forms) are a sign-extended 8-bit value or one of
  `MIN`, `MIN + 1`, `MAX - 1`, `MAX`. The upper 32 bits of word-form
  operands, every other register, and the instruction address are
  unbounded, so register selection, operand truncation, result extension,
  and the zero-divisor and overflow cases are all covered. The random test,
  riscv-tests, and riscv-arch-test exercise the full operand range.
- **A:** the 18 AMOs. `aq`/`rl` are symbolic in the first register pattern
  and zero in the others; on a single hart they only add ordering, which
  neither side models.
- **C:** the integer instructions, each with fixed registers (see
  `COMPRESSED` in `gen.py`).

Not covered:

- **F and D.** Risky's floating point is checked against the x86 SSE and
  FMA3 oracle and the architecture tests instead (see
  [SECURITY.md](../../SECURITY.md)).
- **Zicsr and `LR`/`SC`.** CSR state and the reservation set are outside
  this comparison.
- **The JIT engines.** The JIT is checked against this interpreter
  separately.

## Assumptions

- **Memory.** Loads, stores, and AMOs address the Sail platform's RAM
  (`0x8000_0000..0x1_0000_0000`). Outside RAM, the Sail model has device
  memory and access faults; Risky's memory backends decide those instead.
  Writes succeed, and every read returns the same value to both sides.
  The configuration ([`isla.toml`](isla.toml)) disables PMP and removes
  what device memory it can; the device paths that remain lie outside RAM.
  The access-fault paths of these instructions, which arise only outside
  RAM, are left out of the specifications. If one were needed for an input
  in RAM, no remaining path would hold for it and the check would fail.
- **Machine state.** `satp`, `mstatus`, and `misa` are zero, so address
  translation is off in every privilege mode.
- **Misaligned loads and stores.** Risky's interpreter leaves them to the
  memory backend, which may perform them or fault. The configuration
  (`__isla_always_aligned`) makes Sail perform them as single accesses, so
  both sides agree, and a backend's alignment policy is outside the proof.
  AMOs check alignment in the interpreter, and their misaligned paths are
  compared with Sail's `E_SAMO_Addr_Align`.
- **Reserved compressed encodings** (for example, `C.LUI` and `C.ADDI16SP`
  with a zero immediate). Risky must raise illegal-instruction for these.
  They are not compared with Sail: this model version executes them as the
  base instruction.
- **`EBREAK`.** This model version returns `Memory_Exception(PC,
  E_Breakpoint)`, which is matched with Risky's `Breakpoint` trap at the
  same PC.

## Trusted components

- **Isla's symbolic execution** and the Z3 solver. If a trace were missing,
  the coverage requirement would fail, but a wrong trace would not be
  detected.
- **`gen.py`.** Both the proofs and the random test run its output.
  It translates SMT-LIB operations one-to-one into helpers in
  [`spec.rs`](../../crates/risky-sail-equiv/src/spec.rs), with two
  rewrites that unit tests check against the general helpers:
  - Remainders and divisions by a constant power of two become bit
    operations (`srem_pow2_matches_srem`).
  - Sail divides 128-bit integers. When both operands fit in 64 or 32 bits,
    as for every RISC-V division, the generator divides at that width
    instead (`narrow_division_matches_wide`).
- **[`patch_ir.py`](patch_ir.py)**, which makes two changes to the model:
  - It records `execute`'s result in a new register. This does not change
    the model's behavior.
  - It replaces the body of `shift_right_arith` with Isla's `arith_shiftr`.
    The model's version builds an intermediate value whose width depends on
    the shift amount, which Isla cannot execute symbolically. The two agree
    for every shift amount RISC-V can produce (`0 <= s < width`). This
    rewrite is the only change to the model's semantics.

## Pinned versions

| Input | Version |
| --- | --- |
| Sail model | `riscv_model_rv64d.ir` from [isla-snapshots](https://github.com/rems-project/isla-snapshots) `d8b3101`, SHA-256 `f775491d…` |
| Isla | `e9b5d94` |
| Z3 | 4.12.6 |

## Running

```sh
scripts/sail-equiv.sh            # build the tools, regenerate generated.rs
scripts/sail-equiv.sh --check    # fail if generated.rs is out of date
scripts/sail-equiv.sh --kani -j 6              # every proof (about 1h45 on 6 cores)
scripts/sail-equiv.sh --kani add sraw amoadd_w # selected forms
cargo test -p risky-sail-equiv --release       # random inputs
```

The script downloads and builds the pinned tools into `.local/toolchains`
(Linux x86-64). It needs Rust, Python 3, and the RISC-V binutils
(`binutils-riscv64-linux-gnu`), which Isla requires although the opcodes
are given in binary. Isla's output is cached in `.local/sail-equiv-cache`, keyed
by the model, the configuration, and the opcode. Without the cache, a full
regeneration takes about ten minutes. The proofs take two minutes each on
average, up to seven for the AMOs, and about 6 GB of memory at most. CI
runs them one at a time in eight shards. The Assurance workflow runs `--check` and every proof.
