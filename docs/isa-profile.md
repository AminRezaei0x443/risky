# Risky ISA profile

This document states which parts of the RISC-V ISA Risky implements and which
execution choices it makes. Conformance tests and proofs should be checked
against it.

It describes the source tree as of 2026-11-23: workspace version 0.9.0, based
on commit `ac5577e`, plus the uncommitted assurance changes in that tree. Code
is cited by function name rather than line number. Claims marked "observed"
were also confirmed by running probe programs on an x86-64 host on all three
engines. Every departure from the RISC-V specification also appears in
[Open deviations](#open-deviations).

The project does not pin a version of the RISC-V Unprivileged or Privileged
specification. The conformance references are riscv-tests `3df703c`,
riscv-arch-test 3.10.0, and the Sail RISC-V 0.16 model.

## Verification target

The first verification milestone uses this configuration:

| Item | Value |
| --- | --- |
| Engine | Reference interpreter: `risky_core::step` ([`interp.rs`](../crates/risky-core/src/interp.rs)), driven by `Runtime::run` |
| Harts | One `Cpu64` per `Runtime`. No inter-hart communication exists. |
| Memory | `ContigArena`: one contiguous window `[mem_base, mem_base + mem_size)` ([`arena.rs`](../crates/risky-memory/src/arena.rs)) |
| Host calls | Disabled: the `risky_core::host::Deny` handler, which is the default handler when the `linux` feature is off |
| Run mode | `RunMode::Userspace`, or `RunMode::TestRunner` for riscv-tests and riscv-arch-test programs |

Wherever another engine or backend behaves differently, this document says so.
Treat those differences as outside the milestone.

## Base ISA and extensions

| Property | Value |
| --- | --- |
| XLEN | 64 ([`xlen.rs`](../crates/risky-core/src/xlen.rs)). There is no RV32 mode and no `misa.MXL` switching. |
| Endianness | Little-endian for data and instruction fetch ([`mem.rs`](../crates/risky-core/src/mem.rs)) |
| IALIGN | 16. Compressed instructions are always enabled. |
| Instruction length | Two bytes if `bits[1:0] != 0b11`, otherwise four bytes. Longer encodings (`bits[4:2] == 0b111`) are fetched as 32-bit words and decode as illegal. |
| Approximate ISA string | `RV64IMAFDC_Zicsr_Zifencei`, with the deviations listed below |

| Extension | Status | Notes |
| --- | --- | --- |
| I (RV64I) | Implemented | All RV64I instructions except the system instructions in [System instructions](#system-instructions), which have custom behavior. |
| M | Implemented | Division by zero and signed overflow follow the spec. |
| A | Implemented | LR/SC and all AMO `.W`/`.D` forms. The `aq`/`rl` bits are decoded and ignored. See [LR/SC reservations](#lrsc-reservations). |
| F | Implemented, with deviations | Only round-to-nearest-even is implemented, and exception flags are best effort. See [Floating point](#floating-point). `mstatus.FS` is not modeled, so FP is always enabled. |
| D | Implemented, with deviations | Same as F |
| C (Zca + Zcd) | Implemented | Includes `c.fld`, `c.fsd`, `c.fldsp`, and `c.fsdsp`. Zcb is not implemented: quadrant 0, funct3 `100` is illegal. HINT encodings run as no-ops (see [RVC HINTs](#rvc-hints-and-reserved-encodings)). |
| Zicsr | Implemented, permissive | Any 12-bit CSR number is accepted. See [CSRs](#csrs). |
| Zicntr | Partial | `cycle` and `instret` read the retired-instruction count. `time` always reads 0. |
| Zifencei | Decoded as a no-op | Does not invalidate predecoded or JIT code. See [FENCE and FENCE.I](#fence-and-fencei). |
| Zihintpause | Implicit | `PAUSE` is a `FENCE` encoding and runs as a no-op. |
| Zihpm | No | `hpmcounter*` reads return 0 or the last value written. |

The following are not implemented, and their encodings trap as illegal
instructions: B (Zba, Zbb, Zbc, Zbs), V, H, Q, Zfh, Zfa, Zicond, Zcb, Zacas,
Zabha, Zawrs, Zicbo*, and the scalar crypto extensions.

The following privileged features are not modeled: S-mode and U-mode as
separate privilege levels, `satp` and Sv39/Sv48 paging, PMP, interrupts, and
`SFENCE.VMA`, which decodes as illegal (observed).

When the Linux environment builds a stack, `AT_HWCAP` defaults to
`HWCAP_IMAC` (`LoadOptions::default` in
[`load.rs`](../crates/risky-elf/src/load.rs), and `RuntimeConfig::default`).
That value advertises I, M, A, and C but not F or D. `HWCAP_IMAFDC` exists but
is used only if the embedder sets it.

### Decoder strictness

The decoder is `decode` in [`decode.rs`](../crates/risky-core/src/decode.rs).
The following encodings are rejected as `Instr::Illegal`:

- unassigned `funct3` and `funct7` combinations in every integer and FP group;
- `JALR` with `funct3 != 0`;
- `SLLIW`, `SRLIW`, and `SRAIW` with `shamt[5] = 1`;
- `LR` with `rs2 != 0`;
- FP formats other than S and D, which rejects H and Q;
- CSR `funct3 = 100`;
- `ECALL`, `EBREAK`, `MRET`, `SRET`, and `WFI` with nonzero `rd` or `rs1`;
- other `funct3 = 000` SYSTEM encodings, including `SFENCE.VMA`, `URET`, and `DRET`.

The following fields are not validated. The instruction executes normally
whatever they contain:

- the FENCE `fm`, `pred`, `succ`, `rs1`, and `rd` fields. FENCE.TSO and PAUSE
  therefore decode as `FENCE`. The spec allows this.
- the FP rounding-mode field (`funct3`) of arithmetic, FMA, square root, and
  conversion instructions (`decode_op_fp`, `decode_fma`). The spec requires
  reserved values to trap, so this is a deviation.

### RVC HINTs and reserved encodings

`decompress` in [`rvc.rs`](../crates/risky-core/src/rvc.rs) handles HINTs and
reserved encodings as follows:

- HINT encodings expand to instructions that write only `x0`, and so run as
  no-ops: `c.nop` with an immediate, `c.addi` with a zero immediate, `c.li x0`,
  `c.lui x0` with a nonzero immediate, `c.mv x0, rs2`, `c.add x0, rs2`,
  `c.slli x0`, and zero shift amounts. Observed: `0x8006` (`c.mv x0, x1`) runs
  as a no-op.
- Reserved encodings expand to 0, which decodes as illegal:
  - `0x0000`;
  - `c.addi4spn` with a zero immediate;
  - `c.addiw`, `c.lwsp`, or `c.ldsp` with `rd = 0`;
  - `c.addi16sp` with a zero immediate;
  - `c.lui` with a zero immediate, including `rd = x0`. Observed: `0x6001`
    traps with `raw = 0x6001`.
  - `c.jr x0`;
  - the reserved quadrant 1 register-register forms;
  - quadrant 0, funct3 `100`.

## Execution environment

### Privilege model

Risky does not model a privilege level. Guest code runs with no restrictions:

- every CSR is readable and writable, including machine-mode CSRs;
- `MRET` and `SRET` are accepted from any code;
- no instruction traps for insufficient privilege.

The only trap vectoring is `ECALL` in `TestRunner` mode (see [ECALL](#ecall)).

### System instructions

| Instruction | Behavior (in `execute`, [`interp.rs`](../crates/risky-core/src/interp.rs)) |
| --- | --- |
| `ECALL` | Returns `Trap::EnvCall { pc }`. The run loop then handles it; see [ECALL](#ecall). |
| `EBREAK`, `C.EBREAK` | `Trap::Breakpoint { pc }`. The run ends. |
| `MRET` | `pc = mepc` (CSR `0x341`). `mstatus` and privilege are not changed. `mepc[0]` is not cleared. |
| `SRET` | `pc = sepc` (CSR `0x141`). Otherwise the same as `MRET`. |
| `WFI` | No-op |
| `FENCE`, `FENCE.I` | No-op |
| `SFENCE.VMA`, `URET`, `DRET`, other SYSTEM encodings | Illegal instruction |

The JIT runs `MRET` and `SRET` through `jit_mret` and `jit_sret` in
[`helpers.rs`](../crates/risky-jit/src/helpers.rs), which have the same
semantics.

## Engines

| Engine | Entry point | Coverage | Fallback |
| --- | --- | --- | --- |
| Reference interpreter | `Runtime::run` and `risky_core::step` | Every decoded instruction. It fetches and decodes from guest memory on each step. | None |
| Predecoded interpreter | `Runtime::run_fast` | Runs the interpreter's `execute` on slots that `PredecodedRegion::from_bytes` decodes once, when the module loads, from the file bytes of executable `PT_LOAD` segments. It also applies [macro-op fusion](#macro-op-fusion). | Runs `step` when the PC is outside the predecoded slots, such as code in data pages. |
| Baseline JIT, x86-64 | `Runtime::run_jit`, with the `jit` feature | The `classify` function in [`x86_64.rs`](../crates/risky-jit/src/x86_64.rs) accepts these. **Native:** integer ALU (including `MUL` and `MULW`), branches, `JAL`, `JALR`, and the fused ops. **Inline with a helper fallback:** loads and stores. **Helpers:** LR/SC and AMOs. **Interpreter's `execute`, via `fp_step_impl` and `csr_step_impl`:** FP and CSR instructions. | Exits for one `step` on `MULH*`, `DIV*`, `REM*`, `FENCE`, `FENCE.I`, `ECALL`, `EBREAK`, and illegal encodings. PCs without predecoded slots also run through `step`. |
| Baseline JIT, AArch64 | Same | The `classify_emit` function in [`codegen.rs`](../crates/risky-jit/src/codegen.rs) adds native `MULH*`, `DIV*`, and `REM*`. It also emits native FP for `FADD`, `FSUB`, `FMUL`, `FDIV`, and `FSQRT` (S and D), `FSGNJ*.D`, `FMV.X.W`, `FMV.W.X`, `FMV.X.D`, and `FMV.D.X`. | Same, plus `FusedZext32` and `FusedSext32` |
| Any other host, or `jit` disabled | `Engine::Jit` | Not available | `run_engine` uses the predecoded interpreter instead |
| Cranelift tiers (experimental) | x86-64 with the `cranelift` feature. A block tier handles IR blocks of at least `RISKY_CLIF_MIN_INSTRS` instructions (default 8). `RISKY_TRACE` enables a trace JIT. `ModuleConfig::with_aot_image` enables AOT images. | The block tier accepts only integer IR without loads or stores. | Falls back to the baseline JIT. This profile makes no claims about these tiers. |

On x86-64, the baseline JIT's inline memory path (`emit_contig_load_fast`,
`emit_contig_store_fast`, `emit_contig_bounds_check`) sends three kinds of
access to the checked helper:

- misaligned accesses;
- accesses not wholly inside the cached window, checked against the last byte;
- stores to the 8-byte granule of an outstanding LR reservation.

The AArch64 JIT does the same in `emit_contig_window_check`,
`emit_inline_align_check`, `emit_inline_load`, and `emit_inline_store`. Its IR
path uses the same emitters. The x86-64 IR path, and the Cranelift block tier,
reject blocks that contain loads or stores.

The only engine differences that remain open are
[self-modifying code](#fence-and-fencei),
[limit precision](#instruction-counting-and-limits), and AArch64
[native FP](#native-fp-on-aarch64).

### Macro-op fusion

`PredecodedRegion::fuse` in
[`predecode.rs`](../crates/risky-core/src/predecode.rs) combines pairs of
adjacent 4-byte instructions:

- `AUIPC rd` + `ADDI rd, rd`;
- `LUI rd` + `ADDI rd, rd`;
- `SLLI rd, rs, 32` + `SRLI rd, rd, 32`;
- `SLLI rd, rs, 32` + `SRAI rd, rd, 32`;
- `AUIPC rX` + `JALR rX, rX`. This is only the `call` form, where the link
  register and the AUIPC destination are the same register, so the fused op's
  single write produces the architectural result. The `tail` form
  (`jalr x0, rX`) is not fused, and the AUIPC write to `rX` remains visible
  (observed).

Each fused pair counts as two retired instructions. A branch to the second
instruction of a pair still executes it alone.

## Memory model

### Addressing and layout

- Guest addresses are absolute 64-bit addresses. Address arithmetic wraps
  modulo 2^64.
- `ContigArena` is backed by one host allocation covering
  `[base, base + size)`. Permissions are kept per mapped region, and region
  boundaries can fall on any byte. An access must lie inside a single region
  (`check_access`). Unmapped addresses, including addresses outside the
  window, report `PermissionDenied`.
- `SparsePages`, behind the `sparse` feature, uses 4 KiB pages with per-page
  permissions. Accesses may cross pages. A store checks every page it touches
  before writing any byte (`write_from`).
- The ELF loader rounds each `PT_LOAD` segment out to page boundaries (0x1000
  by default). `page_permissions` in
  [`load.rs`](../crates/risky-elf/src/load.rs) then gives each page the union
  of the permissions of the segments that cover it. As a result:
  - Segments that only touch keep their own permissions. Observed: a store into
    RX text that is followed by a page-aligned RW data segment faults with
    `StoreFault`.
  - A page shared by two segments gets both segments' permissions. Observed:
    text and data on one page make that page RWX.
- The loader rejects a segment with `p_filesz > p_memsz`
  (`LoadError::InvalidLayout`).
- In `RunMode::TestRunner`, `load_memory` in
  [`environment.rs`](../crates/risky-runtime/src/runtime/environment.rs) sets
  `LoadOptions::uniform_permissions = Some(Perm::RWX)`. Every segment is then
  mapped RWX, which matches the bare-metal assumptions of riscv-tests and
  riscv-arch-test.

### Permissions

| Access | Permission required | Violation |
| --- | --- | --- |
| Loads, `LR`, `FLW`, `FLD` | R | `Trap::LoadFault { pc, addr }` |
| Stores, `SC` (if it would succeed), `FSW`, `FSD` | W | `Trap::StoreFault { pc, addr }` |
| AMO read half | R | `Trap::LoadFault` (observed on a write-only page). The spec requires a store/AMO access fault; see [D5](#open-deviations). |
| AMO write half | W | `Trap::StoreFault` (observed on a read-only page) |
| Instruction fetch | X only; R is not required, so execute-only pages work (observed) | `Trap::InstructionFault { pc }` |

`addr` is the effective address of the access, not the first byte that failed.
A store that faults leaves memory unchanged. In the arena the whole access is
checked against one region before any write.

### Alignment

These rules apply to every engine. Misaligned `LW` and `SW`, and odd-PC fetch,
were observed on the reference interpreter, the predecoded interpreter, and the
x86-64 JIT. JIT misaligned access is also covered by `native_semantics.rs`. The
LR/SC and AMO rows are from code reading of both the interpreter and the JIT
helpers.

| Access | Behavior | Source |
| --- | --- | --- |
| Integer and FP loads and stores | Must be naturally aligned. Otherwise `MisalignedLoad` or `MisalignedStore` with `addr`. Neither backend emulates misaligned access. | `GuestMemory` impls in `arena.rs` and `sparse.rs` |
| `LR.W`, `LR.D` | Must be naturally aligned, otherwise `MisalignedLoad` | `execute`, and `lr_w_impl` in the JIT |
| `SC.W`, `SC.D`, AMOs | Must be naturally aligned, otherwise `MisalignedStore`. This is checked before the access. | `execute` (`amo_w!` and `amo_d!`), and `sc_*_impl`/`amo_*_impl` in the JIT |
| Instruction fetch | Must be 2-byte aligned. An odd PC gives `InstructionFault`, not `MisalignedFetch`. A 32-bit fetch at a 2-mod-4 address is allowed. | `fetch_u16`, `fetch_u32`, and `step` |

Alignment is checked before permissions, so a misaligned access to unmapped
memory reports the misaligned trap.

`Trap::MisalignedFetch` is never raised in practice. `JAL` and branch offsets
are always even, and `JALR` clears bit 0 of the target, so the checks in
`execute` can never fire. An odd PC can still come from `MRET` or `SRET` with
an odd `mepc` or `sepc`, from an odd entry point, or from an embedder setting
`cpu.pc` directly. In those cases the run ends with `InstructionFault`
(observed). See [D6](#open-deviations).

`ContigArena` cannot fetch a 32-bit instruction that spans two separately
mapped regions, even when both are executable (observed: `PermissionDenied`).
`SparsePages` can fetch across a page boundary.

### LR/SC reservations

The reservation lives in `Cpu64` ([`cpu.rs`](../crates/risky-core/src/cpu.rs))
and is managed through `set_reservation`, `clear_reservation`, and
`invalidate_reservation_if_overlaps`.

- A reservation records the address and size (4 or 8) of the last `LR`.
  Another `LR` replaces it.
- `SC` succeeds only when its address and size exactly match the reservation.
  On success it writes `rd = 0`; on failure it writes `rd = 1` and does no
  memory access. A failing SC therefore never faults on permissions.
- After a successful or failing SC, the reservation is cleared. An SC whose
  store faults keeps it.
- Any store, `FSW`, `FSD`, or AMO that overlaps the reserved bytes clears the
  reservation on every engine. In the JIT this is done by the store helpers
  `store_u*_impl` and by sending inline stores in the reservation's 8-byte
  granule to those helpers. Observed: an `SC.W` after an intervening `SW`, and
  an `SC.D` after an `SB` into its doubleword, both fail on all three engines.
- The run loops clear the reservation on `ECALL`. Other traps end the run and
  leave it in place.
- There is no forward-progress guarantee to reason about, because only one
  hart exists.

### Memory ordering

There is one hart, and guest memory is not shared with other harts. The
`aq`/`rl` bits and every `FENCE` are no-ops. Execution follows program order.

### FENCE and FENCE.I

`FENCE.I` does nothing. Code outside the predecoded segments is always fetched
from memory, so self-modifying code there works on every engine. That is how
`rv64ui-p-fence_i` passes: it writes code into its data segment.

Code inside a predecoded executable segment is different. If that segment is
writable, the predecoded interpreter and the JIT keep running the old
instructions after a store, with or without `FENCE.I`. The reference
interpreter runs the new ones. The segment is writable in two cases:

- always in `TestRunner` mode, where everything is RWX;
- in Userspace mode, when the text shares a page with a writable segment, or
  when a segment is itself both writable and executable.

This was observed in both modes. It is also the one riscv-arch-test deviation
that differs between engines: Zifencei `Fencei` fails on the predecoded
interpreter and the JIT. See [D2](#open-deviations).

## Traps and exits

### Trap reporting

[`Trap`](../crates/risky-core/src/trap.rs) is returned by value as
`StepOutcome::Trapped`. A run that ends on a trap returns
`RunOutcome::Trapped(trap)`. No trap is ever delivered to a guest handler
except `ECALL` in `TestRunner` mode. `mtvec`, `stvec`, `medeleg`, and similar
CSRs are stored but have no effect otherwise.

| Variant | Raised by | Payload |
| --- | --- | --- |
| `IllegalInstruction { pc, raw }` | `Instr::Illegal` | `raw` is the 32-bit instruction word, or the 16-bit halfword zero-extended for a compressed encoding. Every engine reports the same value (observed). |
| `LoadFault { pc, addr }` | Load, LR, or the AMO read half: unmapped or missing R | Effective address |
| `StoreFault { pc, addr }` | Store, successful SC, or the AMO write half: unmapped or missing W | Effective address |
| `InstructionFault { pc }` | Fetch from an unmapped, non-X, or odd PC | Faulting PC |
| `MisalignedLoad { pc, addr }`, `MisalignedStore { pc, addr }` | See [Alignment](#alignment) | Effective address |
| `MisalignedFetch { pc }` | Never raised (see [Alignment](#alignment)) | n/a |
| `EnvCall { pc }` | `ECALL`. The run loop consumes it. | PC of the `ECALL` |
| `Breakpoint { pc }` | `EBREAK`, `C.EBREAK` | PC of the `EBREAK` |

For `raw`, the predecoded interpreter refetches the encoding from guest memory
(`illegal_encoding`, called from `step_with_instr`). It reports 0 only if that
refetch fails. The JIT's `unknown_stop` also reports `raw: 0`, but only for an
unrecognized stop code, which does not happen in normal operation. Because the
spec's `mtval` does not exist here, the choice of `raw` is
implementation-defined.

Traps are precise. `cpu.pc` still holds the trapping instruction's address.
`rd`, memory, and `instret` are unchanged, and `instret` counts exactly the
instructions retired before the trapping one, including inside JIT blocks. The
differential runner and `engine_diff` compare the complete trap value and CPU
state across engines.

### ECALL

`step` never handles `ECALL` itself. The run loops (`run`, `run_fast`, and
`run_jit`, the last through `handle_ecall`) handle it in
[`runtime.rs`](../crates/risky-runtime/src/runtime.rs):

| Run mode | Behavior |
| --- | --- |
| `Userspace` (`run_syscall`) | Syscall number from `a7`, arguments from `a0`-`a5`. The capability gate is consulted first. On allow, `SyscallHandler::dispatch` runs; on `Continue` the run sets `pc += 4`. On cap deny, the run sets `a0 = -1` and `pc += 4`. With `halt_on_cap_deny`, the run ends with `RunOutcome::Halted` and `pc` stays at the `ECALL`. |
| `TestRunner { tohost_addr }` | Writes `mepc = pc`, `mcause = 11`, and `mtval = 0`, then sets `pc = mtvec & !3`. Only direct mode is supported. `mstatus` and privilege are not changed. |

With the `Deny` handler used in the milestone, every syscall returns
`a0 = -1`, which is `-EPERM` and not `-ENOSYS`, and the guest continues
(observed). The guest has no way to exit, so a run ends only on a trap,
`EBREAK`, a limit, a `tohost` signal in `TestRunner` mode, or a return to
`CALL_RETURN_SENTINEL` through `Runtime::call`.

### Run outcomes

`RunOutcome` has these variants:

- `Exited(code)`: requires a handler that returns `SyscallOutcome::Exit`.
- `Trapped(Trap)`
- `LimitReached(name)`
- `TestSignal { raw }`: a nonzero 64-bit read from `tohost`. A value of 1
  means pass.
- `Halted(DenyReason)`

The `tohost` location is polled at different rates by each engine:

- reference interpreter: after every retired instruction;
- predecoded interpreter: every 256 instructions;
- JIT: once per dispatch.

## CSRs

All CSR behavior is in `Cpu64::read_csr` and `Cpu64::write_csr`
([`cpu.rs`](../crates/risky-core/src/cpu.rs)). Every engine uses them, because
the JIT runs CSR instructions through the interpreter's `execute`.

| CSR | Read | Write |
| --- | --- | --- |
| `fflags` (`0x001`) | `fcsr[4:0]` | Sets `fcsr[4:0]` |
| `frm` (`0x002`) | `fcsr[7:5]` | Sets `fcsr[7:5]`. Any value from 0 to 7 is stored. |
| `fcsr` (`0x003`) | `fcsr` (8 bits) | `val & 0xff` |
| `cycle` (`0xC00`), `instret` (`0xC02`) | `cpu.instret` | Silently ignored |
| `time` (`0xC01`) | 0 | Silently ignored |
| `mhartid` (`0xF14`) | 0 | Silently ignored |
| Any other number (`0x000`-`0xFFF`) | Last written value, or 0 | Stored as-is |

The last row covers `mstatus`, `misa`, `mtvec`, `mepc`, `mcause`, `satp`,
`mcycle`, `minstret`, `hpmcounter*`, `mvendorid`, and every unassigned number.

The Zicsr read and write rules match the spec:

- `CSRRW` and `CSRRWI` skip the read when `rd = 0`;
- `CSRRS`, `CSRRC`, `CSRRSI`, and `CSRRCI` skip the write when `rs1` or
  `uimm` is 0.

Reads and writes have no side effects. The departures from the spec are:

- No CSR access ever traps. This includes unimplemented numbers, writes to
  read-only CSRs (`csr[11:10] = 0b11`), and machine-mode CSRs accessed from
  guest code. Observed: writing 77 to `0xC03` and `0xF11` reads back 77, and
  writing `cycle` is ignored.
- `minstret` (`0xB02`) and `mcycle` (`0xB00`) are not tied to the counter.
  They read 0 until written.
- `misa` reads 0 until written. A value of 0 is a legal "not implemented"
  answer under the spec. Writes are stored and have no effect.
- `mepc` and `sepc` keep bit 0 as written. The spec's WARL rule would clear it.

Inside a JIT block, `cycle` and `instret` read the exact count, the same as in
the interpreter. Before the CSR helper runs, x86-64's `emit_csr_helper` and the
AArch64 block emitter bring `cpu.instret` up to date (observed on x86-64:
9 and 10 on all engines).

## Floating point

The FP code is in [`interp.rs`](../crates/risky-core/src/interp.rs):
`execute`, `f32_arith`, `f64_arith`, `f32_fma`, `f64_fma`, `fcvt_flags`,
`int_cvt_nx`, and `f64_to_f32_flags`. It uses Rust's host `f32`/`f64`
operations and `libm`, not a softfloat library.

| Topic | Behavior |
| --- | --- |
| Register file | 32 × 64-bit `fregs` |
| NaN-boxing on write | Every single-precision result is written as `0xFFFFFFFF_xxxxxxxx`. |
| NaN-boxing on read | A single-precision operand that is not properly NaN-boxed reads as the canonical NaN `0x7FC00000` (`Cpu64::read_f32_bits`). `FMV.X.W` and `FSW` use the raw low 32 bits, as the spec requires. |
| Canonical NaN | Every arithmetic, min/max, sqrt, and FMA NaN result, and `FCVT.S.D`/`FCVT.D.S` of a NaN, produce `0x7FC00000` or `0x7FF8000000000000`. Observed: a payload qNaN input to `FADD.D` gave the canonical NaN. |
| `FMIN`/`FMAX` | Follow the spec (2019 and later): -0 < +0, a single NaN input returns the other operand, and an sNaN input raises NV. |
| Compares | `FEQ` raises NV only for sNaN. `FLT` and `FLE` raise NV for any NaN. |
| FMA signs | `FNMADD` computes `-(a·b) - c` and `FNMSUB` computes `-(a·b) + c`, each with a single rounding. An exact zero result has the sign of that sum. Observed: `fnmadd(+0, 1, +0) = -0` and `fnmsub(+0, 1, +0) = +0`. |
| Integer conversions | Out-of-range and NaN inputs saturate to the spec values. `.W`/`.WU` results are sign-extended. |
| Rounding | Only round-to-nearest-even is implemented. See below. |

Rounding modes are not implemented:

- Both the static `rm` field and `frm` are ignored. Observed: `FDIV.S` with
  `rtz`, and with `dyn` while `frm = RDN`, both gave the RNE result
  `0x3EAAAAAB`.
- FP-to-integer conversion always truncates toward zero, whatever `rm` says.
  Observed: `FCVT.W.S 1.5, rne` gave 1, where the spec gives 2.
- Reserved `rm` values 5 and 6, and `dyn` with an invalid `frm`, execute
  instead of trapping (observed).

### Exception flags

These flag cases follow the spec. Each was observed, and most are also pinned
by `fp_flags.rs` against Sail:

- **Division:** DZ only for a finite nonzero value divided by 0. `inf / 0`
  raises no flags.
- **FP-to-integer conversion:** flags are computed from the exact
  double-precision value (`fcvt_flags`). NV is raised at and beyond the range
  bounds 2^31, 2^32, 2^63, and 2^64. NX is raised for fractional in-range
  values. Observed: `fcvt.w.d 2147483647.5` raises NX, and `fcvt.l.d 2^63`
  raises NV.
- **FMA:** NV for `0 × ∞` and for `∞ - ∞` in the addition (observed).
- **Integer-to-FP conversion:** NX when the value is not representable
  (`int_cvt_nx`). Observed: `fcvt.s.w 16777217` raises NX.
- **`FCVT.S.D`:** NX, OF, and UF, with tininess detected after rounding
  (`f64_to_f32_flags`). Observed: `1e300` raises OF and NX.

The remaining flag errors are the riscv-arch-test fflags entries in
[`known-deviations.tsv`](../tools/arch-test/known-deviations.tsv). 438 entries
carry the `fflags` category, 44 of them together with `rounding-mode`, and they
apply to every engine. Counted by individual defect (some tests list several):

| Defect | Count | Where |
| --- | --- | --- |
| Spurious NX on an exact result | 247 | Mostly `fmsub.d` and `fnmsub.d` (239), plus `fmadd.d` and `fnmadd.d`. `f64_fma` sets NX whenever the product or the sum loses bits, even when the combined result is exact. |
| OF not raised on overflow | 165 | All FMA variants, S and D (`f32_fma` and `f64_fma` never set OF) |
| NX missed on an inexact result | 48 | FMA variants, `fadd.s`, `fsub.s`, `fdiv.d`, `fmul.d`, and `fsqrt.d` |
| UF not raised for a tiny result | 25 | FMA variants, `fmul.d`, and `fdiv.d` (`f64_arith` never sets UF). Observed: `fmul.d 1e-200 × 1e-200` raised no flags, where the spec gives UF and NX. |
| Spurious NX for `x / ±inf` | 7 | `fdiv.d` |
| Spurious NX for `sqrt(+inf)` | 4 | `fsqrt.d` |

### Native FP on AArch64

The following is from code reading only. It was not run, because no AArch64
host was available.

The native arithmetic in [`codegen.rs`](../crates/risky-jit/src/codegen.rs)
(`emit_fop_s`, `emit_fop_d`, `emit_fsqrt_s`, and `emit_fsqrt_d`) reads
single-precision operands from the low 32 bits without the NaN-box check. The
source comment beside these functions acknowledges this. It also stores host
NaN results without canonicalizing them, and no default-NaN setting of `FPCR`
was found. It takes fflags from `FPSR`, so they can differ from the
interpreter's best-effort flags. Rounding follows `FPCR`, which is RNE, the
same as the interpreter.

The x86-64 JIT sends all FP through the interpreter, so its results match the
interpreter (observed in every FP probe).

## Instruction counting and limits

- `cpu.instret` goes up by 1 for each instruction that completes without a
  trap, and by 2 for a fused pair. Trapping instructions do not count.
- A handled `ECALL`, in either run mode, counts toward the run's retired total
  (`LimitState::retired`). `cpu.instret` does not include it until the run
  ends, when `finalize_run_state` replaces `cpu.instret` with the run's total.
- Guest-visible `instret` therefore leaves out ECALLs within a run. Observed
  on all three engines: `rdinstret`, then `ecall`, then `rdinstret` read 0 and
  3, and the final `instret` was 5.
- `Runtime::reset_limits` sets the retired total back to 0. The next run's end
  then also sets the guest-visible `instret` back to a small value, so it can
  go backwards.
- `Limits::instruction_limit` (default 1,000,000,000; 0 means unlimited) is
  checked against the retired total.

| Engine | Precision of the limit check (observed with a 3-instruction loop) |
| --- | --- |
| Reference interpreter | Exact. The check runs before every instruction. Limit 10 ran 10; limit 1000 ran 1000. |
| Predecoded interpreter | Checked every 256 retired instructions (`BATCH` in `run_fast`). Limit 10 ran 256; limit 1000 ran 1024. |
| Baseline JIT | Checked once per runtime dispatch. Linked block chains can run up to `JIT_LINK_BUDGET = 4096` blocks before returning. Limit 10 ran 16,384, and so did limit 1000. |

The wall-clock deadline and the cancellation token are checked at the same
points as the instruction limit.

## Open deviations

These are places where Risky's behavior departs from the RISC-V specification,
is implementation-defined, or differs between engines.

| ID | Kind | Behavior | Location |
| --- | --- | --- | --- |
| D1 | Spec deviation, FP | Rounding modes are not implemented. Static `rm` and `frm` are ignored, and only RNE is used. FP-to-integer conversion always truncates. Reserved `rm` values and an invalid `frm` do not trap. riscv-arch-test lists 123 entries for this (79 rounding-mode only, plus 44 that also have flag errors). | `execute` (F/D arms), `decode_op_fp`, `decode_fma` |
| D2 | Engine divergence | Predecoded and JIT code is never invalidated. After a store into a writable predecoded segment, with or without `FENCE.I`, those engines still run the old instructions (observed in TestRunner and Userspace modes; arch-test Zifencei `Fencei`). | `Instr::Fence \| Instr::FenceI` in `execute`, and `PredecodedRegion` |
| D3 | Spec deviation, FP | The flag gaps in [Exception flags](#exception-flags): FMA OF, FMA spurious and missed NX, D-precision UF, and `x / inf` and `sqrt(inf)` NX | `f32_fma`, `f64_fma`, `f32_arith`, `f64_arith`, and the `FsqrtD` arm |
| D4 | Spec deviation | CSR accesses never trap: writes to read-only CSRs, unimplemented CSRs, and machine-mode CSRs without privilege all succeed. `minstret` and `mcycle` are not tied to the counter. `time` is always 0. `cycle` equals `instret`. | `Cpu64::read_csr`, `Cpu64::write_csr`, and the Zicsr arms of `execute` |
| D5 | Spec deviation | When the read half of an AMO is denied, Risky raises `LoadFault`. The spec requires a store/AMO access fault. The JIT helpers do the same. | `amo_w!` and `amo_d!` in `execute`; `amo_w_impl` and `amo_d_impl` |
| D6 | Spec deviation | `mepc` and `sepc` keep bit 0. `MRET` and `SRET` jump to the stored value without changing `mstatus` or privilege. An odd PC gives `InstructionFault`, and `MisalignedFetch` is never raised. | `Instr::Mret` and `Instr::Sret` in `execute`, `jit_mret`, `jit_sret`, and `step` |
| D7 | Implementation-defined | `ECALL` is not counted in guest-visible `instret` until the run ends, and is counted after that. `reset_limits` can move `instret` backwards. | `run`, `run_fast`, `handle_ecall`, `run_syscall`, and `finalize_run_state` |
| D8 | Implementation-defined | `instruction_limit` is exact only in the reference interpreter. The predecoded interpreter can overshoot by up to 255 instructions, and the JIT by up to 4096 linked blocks. | `run_fast` (`BATCH`), `JIT_LINK_BUDGET` in [`lib.rs`](../crates/risky-core/src/lib.rs) |
| D9 | Implementation-defined | Bare-metal mode maps all memory RWX. In Userspace mode a page shared by two segments gets the union of their permissions. | `page_permissions`, and `load_memory` in `environment.rs` |
| D10 | Implementation-defined | `ContigArena` faults on a 32-bit fetch that spans two separately mapped executable regions (observed). | `ContigArena::check_access` |
| D11 | Documentation and environment | `AT_HWCAP` defaults to IMAC even though F and D are implemented. | `LoadOptions::default`, `RuntimeConfig::default` |
| D12 | AArch64 only; not run | Native FP skips the NaN-box check on single-precision inputs, does not canonicalize NaN results, and takes fflags from `FPSR`. | `emit_fop_s`, `emit_fop_d`, `emit_fsqrt_*` |

## Conformance evidence

The results below were recorded on x86-64 Linux on 2026-11-23, using the
working tree described at the top of this document.

| Evidence | Scope | Result |
| --- | --- | --- |
| riscv-tests ([`upstream_riscv_tests.rs`](../crates/risky-runtime/tests/upstream_riscv_tests.rs)): `RISKY_REQUIRE_ISA=1 cargo test --locked -p risky-runtime --features linux,jit --test upstream_riscv_tests` | Revision `3df703c`, physical-mode `rv64ui`, `um`, `ua`, `uc`, `uf`, and `ud`, in `TestRunner` mode on the reference, predecoded, and JIT engines | 109/109 on each engine. `rv64ui-p-ma_data` is skipped because misaligned accesses trap. |
| riscv-arch-test ([`arch_test.rs`](../crates/risky-runtime/tests/arch_test.rs)): `RISKY_REQUIRE_ARCH_TEST=1 cargo test --locked -p risky-runtime --features jit --test arch_test -- --nocapture` | Version 3.10.0 signatures, compared with Sail RISC-V 0.16 on every engine. The corpus is in `.local/arch-test`, built by [`build-arch-tests.sh`](../scripts/build-arch-tests.sh). Known deviations are checked exactly: a listed test that starts passing fails the run. | See the table below. 0 unexpected failures and 0 fixed-but-listed entries. |
| Sail integer signature ([`sail_integer.rs`](../crates/risky-runtime/tests/sail_integer.rs) and [`check-sail-integer.sh`](../scripts/check-sail-integer.sh)) | 20 RV64IM register-register operations over 8 operand pairs. The engines must match Sail's signature word for word. | Run in CI (`ci.yml`). It was not rerun for this document because `sail_riscv_sim` is not installed locally. |
| FP flag vectors ([`fp_flags.rs`](../crates/risky-core/tests/fp_flags.rs)) | Result and `fflags` for each instruction, with expected values produced on Sail 0.16 (RNE, plus RTZ for FP-to-integer conversion). Covers: DZ and overflow; double-to-word flags taken from the exact value; NV at the range bounds; FMA invalid operations; integer-to-FP NX; `FCVT.S.D` flags; and the signed zero of negated FMAs. | 7/7 pass |
| Differential runner ([`differential.rs`](../crates/risky-runtime/tests/differential.rs)) | The riscv-tests corpus and the local fixtures. The predecoded interpreter and the JIT must match the reference interpreter in the complete outcome, including trap fields, final CPU state, guest memory, and captured stdout, for every outcome kind. | 8/8 pass, including `diff_musl_hello` |
| `engine_diff` fuzz target ([`engine_diff.rs`](../fuzz/fuzz_targets/engine_diff.rs)) | Random guest code plus one writable data page. Whenever the reference interpreter stops within its instruction limit, the predecoded interpreter and the JIT must stop with the same outcome, registers, PC, `instret`, `fcsr`, and memory. | A 60 s run from an empty corpus did 22,427 executions with no findings. This shows only that no crash or divergence was found. |
| Unit and regression tests: [`illegal_encoding.rs`](../crates/risky-core/tests/illegal_encoding.rs), [`predecode_fusion.rs`](../crates/risky-core/tests/predecode_fusion.rs), [`rvc_encodings.rs`](../crates/risky-core/tests/rvc_encodings.rs), [`interp_smoke.rs`](../crates/risky-core/tests/interp_smoke.rs), [`native_semantics.rs`](../crates/risky-jit/tests/native_semantics.rs) | These check: identical illegal `raw` on every entry point; fused pairs matching unfused execution; RVC HINTs and reserved encodings; and JIT window, alignment, reservation, `rdinstret`, faulting-op instret, W-form division, and store-to-load forwarding cases on the host backend. | All pass on x86-64 (2, 3, 3, 8, and 13 tests) |

riscv-arch-test results by suite. Each engine got the same counts except where
noted.

| Suite | Tests | Pass (all engines) | Known deviations |
| --- | --- | --- | --- |
| I | 51 | 51 | 0 |
| M | 13 | 13 | 0 |
| A | 18 | 18 | 0 |
| C | 34 | 34 | 0 |
| F | 360 | 172 | 188 (128 fflags, 40 rounding mode, 20 both) |
| D | 706 | 377 | 329 (266 fflags, 39 rounding mode, 24 both) |
| Zifencei | 1 | 1 on the reference interpreter; 0 on the predecoded interpreter and the JIT | 1 (self-modifying code; predecoded interpreter and JIT only) |

[`exclusions.tsv`](../tools/arch-test/exclusions.tsv) lists 60 selected tests
that are deliberately not run. Each one needs architectural M-mode trap
delivery, PMP, or privilege switching, which Risky does not model:

- 41 PMP tests;
- 18 privilege tests: misaligned branches and accesses delivered to a handler,
  `ebreak`, and `ecall` trap state;
- `cebreak-01`.

### Not covered

- Trap delivery to guest handlers, privilege, and PMP. These are excluded by
  design.
- Rounding modes other than RNE. The arch-test cases are listed as known
  deviations.
- Self-modifying code in the predecoded interpreter and the JIT. This is a
  known deviation, not a test gap.
- AArch64 native FP, the AArch64 inline memory path, and the AArch64 rows of
  `native_semantics.rs`. These were not run for this document; CI's
  coverage of AArch64 was not checked.
- `SparsePages` against the conformance corpora. The harnesses use
  `ContigArena`.
- The Cranelift block tier, the trace JIT, and AOT images. `engine_diff` does
  not cover them either.
- Precision of instruction-limit enforcement on the predecoded interpreter and
  the JIT. This is by design: the fuzz target gives those engines a larger
  limit.
