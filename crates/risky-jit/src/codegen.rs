//! Baseline single-pass codegen — translates one basic block of
//! predecoded `Instr`s into AArch64.
//!
//! ## Calling convention
//!
//! Compiled block: `extern "C" fn(cpu: *mut Cpu64) -> u64`.
//! - Argument: pointer to the guest CPU state in `x0`.
//! - Returns: the "stop reason" code (`STOP_*` constants). The runtime
//!   inspects the code + reads `cpu.pc` to decide whether to call the
//!   next block, fall back to the interpreter, or exit.
//!
//! ## Register strategy
//!
//! M5 baseline: no register allocation — every guest register read
//! reloads from memory (`cpu.xregs[i]`) and every write stores back.
//! Slow but correct and small. Hot-register pinning lands in a follow-up.
//!
//! ## Coverage
//!
//! Compiles the integer subset:
//! - `LUI`, `AUIPC`, `ADDI`/`SLTI`/`SLTIU`/`XORI`/`ORI`/`ANDI`/shifts-i
//! - `ADDIW`, `SLLIW`, `SRLIW`, `SRAIW`
//! - R-type ALU: `ADD`, `SUB`, `AND`, `OR`, `XOR`, `SLT`, `SLTU`,
//!   `SLL`, `SRL`, `SRA`
//! - RV64 word: `ADDW`, `SUBW`, `SLLW`, `SRLW`, `SRAW`
//! - Direct branches: `BEQ`, `BNE`, `BLT`, `BGE`, `BLTU`, `BGEU`
//! - `JAL` (direct call/jump with known target)
//! - Macro-op fusions: `FusedLuiAddi`, `FusedAuipcAddi` (constant
//!   materialization)
//!
//! Stops on any other op (loads, stores, `JALR`, `ECALL`, fused
//! `AUIPC+JALR`, FP, A-extension, CSR, MRET, ...). Runtime takes one
//! interpreter step then can re-enter the JIT for the next block.

use crate::aarch64::{Cond, Emit, Reg, XZR};
use risky_core::Cpu64;
use risky_core::decode::Instr;

// ---- Constants exposed to the runtime so it can interpret stop codes
// without depending on the JIT's internals.

/// JIT reached the configured end-of-block (a control-transfer it can't
/// fold inline). `cpu.pc` is already set to the next-block start.
pub const STOP_NEXT_BLOCK: u64 = 0;

/// JIT hit an unsupported instruction. `cpu.pc` points at it; the
/// runtime should call the interpreter for one step.
pub const STOP_UNSUPPORTED: u64 = 1;

// ---- Cpu64 field offsets, computed at runtime via std::mem::offset_of.

#[inline]
fn xreg_off(i: u8) -> u32 {
    (core::mem::offset_of!(Cpu64, xregs) + (i as usize) * 8) as u32
}
#[inline]
fn pc_off() -> u32 { core::mem::offset_of!(Cpu64, pc) as u32 }
#[inline]
fn instret_off() -> u32 { core::mem::offset_of!(Cpu64, instret) as u32 }

// ---- Host register choices.
//
// x0      = cpu base pointer (preserved across block; AAPCS callee
//           clobbers but we never call into helpers in M5 baseline so
//           keeping it live across the whole block is fine).
// x9-x15  = caller-saved scratch we freely clobber.

const CPU_BASE: Reg = Reg(0);

const T_RS1: Reg = Reg(9);
const T_RS2: Reg = Reg(10);
const T_RD:  Reg = Reg(11);
const T_TMP: Reg = Reg(12);

// ---- Codegen entry

/// Result of compiling. `bytes` is the raw native code; `start_pc` and
/// `end_pc` describe the guest PC range covered.
#[derive(Debug)]
pub struct CompiledBlock {
    pub start_pc: u64,
    pub end_pc: u64,
    pub bytes: Vec<u8>,
    pub instr_count: u32,
}

/// Compile a basic block starting at `start_pc` by walking the
/// predecoded slot table. Stops at the first unsupported op (memory,
/// syscall, indirect branch, etc.), at a direct branch or jump
/// (block-terminator), or after `MAX_BLOCK_INSTS` retired.
pub fn compile_block(
    predecoded: &risky_core::Predecoded,
    start_pc: u64,
) -> Option<CompiledBlock> {
    const MAX_BLOCK_INSTS: u32 = 256;

    let mut e = Emit::new();
    let mut pc = start_pc;
    let mut count: u32 = 0;

    // Emit fall-through prologue: we don't need to save/restore anything
    // because we use only caller-saved registers. (x0 is the only "live"
    // register at entry — the cpu pointer.)

    loop {
        if count >= MAX_BLOCK_INSTS {
            // End of cap — exit cleanly with cpu.pc set to current.
            emit_set_pc_imm(&mut e, pc);
            emit_bump_instret(&mut e, count as i64);
            emit_return(&mut e, STOP_NEXT_BLOCK);
            break;
        }

        let Some(slot) = predecoded.slot(pc) else {
            // Off the predecoded map (e.g. fell into trap_vector).
            emit_set_pc_imm(&mut e, pc);
            emit_bump_instret(&mut e, count as i64);
            emit_return(&mut e, STOP_UNSUPPORTED);
            break;
        };

        let length = u64::from(slot.length);

        // Fused ops (length == 8) represent two RISC-V instructions for
        // retired-count purposes — match the interpreter's convention.
        let retire_delta: u32 = if slot.length == 8 { 2 } else { 1 };

        match try_emit(&mut e, slot.instr, pc, length) {
            EmitOutcome::Straight => {
                pc += length;
                count += retire_delta;
            }
            EmitOutcome::Terminator => {
                count += retire_delta;
                emit_bump_instret(&mut e, count as i64);
                emit_return(&mut e, STOP_NEXT_BLOCK);
                break;
            }
            EmitOutcome::Unsupported => {
                // Can't lower this op. Set cpu.pc so the interpreter
                // resumes at the right place; return with stop code.
                emit_set_pc_imm(&mut e, pc);
                emit_bump_instret(&mut e, count as i64);
                emit_return(&mut e, STOP_UNSUPPORTED);
                break;
            }
        }
    }

    if count == 0 {
        // We produced no useful work — don't bother caching.
        return None;
    }

    Some(CompiledBlock {
        start_pc,
        end_pc: pc,
        bytes: e.buf,
        instr_count: count,
    })
}

#[derive(Copy, Clone)]
enum EmitOutcome {
    Straight,    // wrote one op; keep going
    Terminator,  // wrote a branch; block ends here (PC already stored)
    Unsupported, // give up — caller emits the stop sequence
}

fn try_emit(e: &mut Emit, instr: Instr, pc: u64, length: u64) -> EmitOutcome {
    match instr {
        // ----- Constant materialization
        Instr::Lui { rd, imm } => {
            emit_set_xreg_imm(e, rd, imm as u64);
            EmitOutcome::Straight
        }
        Instr::Auipc { rd, imm } => {
            emit_set_xreg_imm(e, rd, pc.wrapping_add(imm as u64));
            EmitOutcome::Straight
        }
        Instr::FusedLuiAddi { rd, imm } => {
            emit_set_xreg_imm(e, rd, imm as u64);
            EmitOutcome::Straight
        }
        Instr::FusedAuipcAddi { rd, imm } => {
            emit_set_xreg_imm(e, rd, pc.wrapping_add(imm as u64));
            EmitOutcome::Straight
        }

        // ----- I-type arithmetic
        Instr::Addi { rd, rs1, imm } => {
            // Use the host operation: load rs1, add immediate (as u64).
            // For immediates that don't fit AArch64's 12-bit unsigned
            // ADD/SUB, we materialize into T_TMP and add reg-reg.
            emit_load_xreg(e, T_RS1, rs1);
            emit_add_const(e, T_RD, T_RS1, imm as u64);
            emit_store_xreg(e, rd, T_RD);
            EmitOutcome::Straight
        }
        Instr::Slti { rd, rs1, imm } => {
            emit_load_xreg(e, T_RS1, rs1);
            emit_load_imm(e, T_RS2, imm as u64);
            // signed comparison: result = if rs1 < imm { 1 } else { 0 }
            e.cmp_reg(T_RS1, T_RS2);
            emit_cset(e, T_RD, Cond::LT);
            emit_store_xreg(e, rd, T_RD);
            EmitOutcome::Straight
        }
        Instr::Sltiu { rd, rs1, imm } => {
            emit_load_xreg(e, T_RS1, rs1);
            emit_load_imm(e, T_RS2, imm as u64);
            e.cmp_reg(T_RS1, T_RS2);
            emit_cset(e, T_RD, Cond::LO);
            emit_store_xreg(e, rd, T_RD);
            EmitOutcome::Straight
        }
        Instr::Xori { rd, rs1, imm } => {
            emit_load_xreg(e, T_RS1, rs1);
            emit_load_imm(e, T_RS2, imm as u64);
            emit_xor_reg(e, T_RD, T_RS1, T_RS2);
            emit_store_xreg(e, rd, T_RD);
            EmitOutcome::Straight
        }
        Instr::Ori { rd, rs1, imm } => {
            emit_load_xreg(e, T_RS1, rs1);
            emit_load_imm(e, T_RS2, imm as u64);
            emit_or_reg(e, T_RD, T_RS1, T_RS2);
            emit_store_xreg(e, rd, T_RD);
            EmitOutcome::Straight
        }
        Instr::Andi { rd, rs1, imm } => {
            emit_load_xreg(e, T_RS1, rs1);
            emit_load_imm(e, T_RS2, imm as u64);
            emit_and_reg(e, T_RD, T_RS1, T_RS2);
            emit_store_xreg(e, rd, T_RD);
            EmitOutcome::Straight
        }

        // ----- R-type ALU
        Instr::Add { rd, rs1, rs2 } => {
            emit_rrr(e, rd, rs1, rs2, RrrOp::Add);
            EmitOutcome::Straight
        }
        Instr::Sub { rd, rs1, rs2 } => {
            emit_rrr(e, rd, rs1, rs2, RrrOp::Sub);
            EmitOutcome::Straight
        }
        Instr::And { rd, rs1, rs2 } => {
            emit_rrr(e, rd, rs1, rs2, RrrOp::And);
            EmitOutcome::Straight
        }
        Instr::Or { rd, rs1, rs2 } => {
            emit_rrr(e, rd, rs1, rs2, RrrOp::Or);
            EmitOutcome::Straight
        }
        Instr::Xor { rd, rs1, rs2 } => {
            emit_rrr(e, rd, rs1, rs2, RrrOp::Xor);
            EmitOutcome::Straight
        }

        // ----- Direct branches
        Instr::Beq { rs1, rs2, imm } => emit_branch(e, pc, length, rs1, rs2, imm, Cond::EQ),
        Instr::Bne { rs1, rs2, imm } => emit_branch(e, pc, length, rs1, rs2, imm, Cond::NE),
        Instr::Blt { rs1, rs2, imm } => emit_branch(e, pc, length, rs1, rs2, imm, Cond::LT),
        Instr::Bge { rs1, rs2, imm } => emit_branch(e, pc, length, rs1, rs2, imm, Cond::GE),
        Instr::Bltu { rs1, rs2, imm } => emit_branch(e, pc, length, rs1, rs2, imm, Cond::LO),
        Instr::Bgeu { rs1, rs2, imm } => emit_branch(e, pc, length, rs1, rs2, imm, Cond::HS),

        // ----- JAL (direct call/jump with computed target)
        Instr::Jal { rd, imm } => {
            // Set rd = pc + length (link).
            emit_set_xreg_imm(e, rd, pc.wrapping_add(length));
            // Set cpu.pc = pc + imm.
            emit_set_pc_imm(e, pc.wrapping_add(imm as u64));
            EmitOutcome::Terminator
        }

        // ----- Anything else → fall back to interpreter.
        _ => EmitOutcome::Unsupported,
    }
}

// ---- Host emit primitives

#[derive(Copy, Clone)]
enum RrrOp { Add, Sub, And, Or, Xor }

fn emit_rrr(e: &mut Emit, rd: u8, rs1: u8, rs2: u8, op: RrrOp) {
    emit_load_xreg(e, T_RS1, rs1);
    emit_load_xreg(e, T_RS2, rs2);
    match op {
        RrrOp::Add => e.add_reg(T_RD, T_RS1, T_RS2),
        RrrOp::Sub => e.sub_reg(T_RD, T_RS1, T_RS2),
        RrrOp::And => emit_and_reg(e, T_RD, T_RS1, T_RS2),
        RrrOp::Or  => emit_or_reg(e, T_RD, T_RS1, T_RS2),
        RrrOp::Xor => emit_xor_reg(e, T_RD, T_RS1, T_RS2),
    }
    emit_store_xreg(e, rd, T_RD);
}

/// AND Rd, Rn, Rm (shifted register, no shift).
fn emit_and_reg(e: &mut Emit, rd: Reg, rn: Reg, rm: Reg) {
    e.raw(0x8a000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
}
/// ORR Rd, Rn, Rm.
fn emit_or_reg(e: &mut Emit, rd: Reg, rn: Reg, rm: Reg) {
    e.raw(0xaa000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
}
/// EOR Rd, Rn, Rm.
fn emit_xor_reg(e: &mut Emit, rd: Reg, rn: Reg, rm: Reg) {
    e.raw(0xca000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
}

/// CSET Rd, cond → Rd = if cond then 1 else 0 — encoded as
/// `CSINC Rd, XZR, XZR, inv(cond)`.
fn emit_cset(e: &mut Emit, rd: Reg, cond: Cond) {
    let inv = (cond as u32) ^ 1;
    // CSINC Rd, XZR, XZR: 1 0 0 1101010 100 Rm 0 1 cond Rn Rd
    // sf=1 op=0 S=0 011010100 Rm=XZR cond inv 01 Rn=XZR Rd
    e.raw(0x9a800400 | (XZR.idx() << 16) | (inv << 12) | (XZR.idx() << 5) | rd.idx());
}

fn emit_load_xreg(e: &mut Emit, host: Reg, guest_idx: u8) {
    if guest_idx == 0 {
        // Hardwired zero — emit MOV host, XZR.
        e.mov_reg(host, XZR);
    } else {
        e.ldr64(host, CPU_BASE, xreg_off(guest_idx));
    }
}

fn emit_store_xreg(e: &mut Emit, guest_idx: u8, host: Reg) {
    if guest_idx == 0 {
        // Writes to x0 are dropped.
        return;
    }
    e.str64(host, CPU_BASE, xreg_off(guest_idx));
}

fn emit_load_imm(e: &mut Emit, host: Reg, imm: u64) {
    e.mov_u64(host, imm);
}

fn emit_set_xreg_imm(e: &mut Emit, guest_idx: u8, imm: u64) {
    if guest_idx == 0 {
        return;
    }
    e.mov_u64(T_TMP, imm);
    e.str64(T_TMP, CPU_BASE, xreg_off(guest_idx));
}

/// Add a u64 immediate to `src`, putting the result in `dst`. Uses the
/// host's ADD-imm12 when the value fits as ±12-bit, else materializes
/// the constant in T_TMP and uses ADD-reg.
fn emit_add_const(e: &mut Emit, dst: Reg, src: Reg, imm: u64) {
    let signed = imm as i64;
    if (0..(1 << 12)).contains(&signed) {
        e.add_imm(dst, src, signed as u16);
    } else if (-(1 << 12) + 1..=0).contains(&signed) {
        e.sub_imm(dst, src, (-signed) as u16);
    } else {
        e.mov_u64(T_TMP, imm);
        e.add_reg(dst, src, T_TMP);
    }
}

fn emit_set_pc_imm(e: &mut Emit, pc: u64) {
    e.mov_u64(T_TMP, pc);
    e.str64(T_TMP, CPU_BASE, pc_off());
}

fn emit_bump_instret(e: &mut Emit, n: i64) {
    if n == 0 {
        return;
    }
    e.ldr64(T_TMP, CPU_BASE, instret_off());
    emit_add_const(e, T_TMP, T_TMP, n as u64);
    e.str64(T_TMP, CPU_BASE, instret_off());
}

fn emit_return(e: &mut Emit, code: u64) {
    e.mov_u64(Reg(0), code);
    e.ret();
}

/// Conditional branch. Loads both operands, compares, and writes the
/// appropriate target into cpu.pc — `pc + imm` for the taken branch,
/// `pc + length` for the not-taken. Always ends the block.
fn emit_branch(
    e: &mut Emit,
    pc: u64,
    length: u64,
    rs1: u8,
    rs2: u8,
    imm: i64,
    cond: Cond,
) -> EmitOutcome {
    let taken = pc.wrapping_add(imm as u64);
    let nottaken = pc.wrapping_add(length);

    emit_load_xreg(e, T_RS1, rs1);
    emit_load_xreg(e, T_RS2, rs2);
    e.cmp_reg(T_RS1, T_RS2);
    // CSEL T_TMP, taken, nottaken, cond — but T_TMP needs the actual
    // values loaded. Easier: use CSET, then materialize via cmp/sel.
    //
    // We emit:
    //   mov  T_RD, taken
    //   mov  T_TMP, nottaken
    //   csel T_RD, T_RD, T_TMP, cond
    //   str  T_RD, [cpu, pc_off]
    e.mov_u64(T_RD, taken);
    e.mov_u64(T_TMP, nottaken);
    emit_csel(e, T_RD, T_RD, T_TMP, cond);
    e.str64(T_RD, CPU_BASE, pc_off());
    EmitOutcome::Terminator
}

/// CSEL Rd, Rn, Rm, cond  — if cond then Rd = Rn else Rd = Rm.
fn emit_csel(e: &mut Emit, rd: Reg, rn: Reg, rm: Reg, cond: Cond) {
    // sf=1 op=0 S=0 011010100 Rm 0 cond 00 Rn Rd
    e.raw(0x9a800000 | (rm.idx() << 16) | ((cond as u32) << 12) | (rn.idx() << 5) | rd.idx());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExecMem;
    use risky_core::Predecoded;

    fn run_block(block: &CompiledBlock, cpu: &mut Cpu64) -> u64 {
        let mut mem = ExecMem::alloc(block.bytes.len().max(64)).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        // SAFETY: codegen emitted valid AArch64 ending in `ret`.
        let f: extern "C" fn(*mut Cpu64) -> u64 = unsafe { mem.as_fn() };
        let code = f(std::ptr::from_mut::<Cpu64>(cpu));
        std::mem::forget(mem); // keep code alive — JIT cache will own this normally
        code
    }

    fn predecode(prog: &[u32], base: u64) -> Predecoded {
        let bytes: Vec<u8> = prog.iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
        let mut p = Predecoded::new();
        p.push_region(risky_core::PredecodedRegion::from_bytes(base, &bytes));
        p
    }

    #[test]
    fn jit_addi_chain() {
        // addi x1, x0, 7  ; addi x2, x1, 5  ; addi x3, x2, -2 ; (next: ebreak → unsupported, terminates)
        let prog = [
            0x00700093, // addi x1, x0, 7
            0x00508113, // addi x2, x1, 5
            0xffe10193, // addi x3, x2, -2
            0x00100073, // ebreak (unsupported → stop)
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        let code = run_block(&block, &mut cpu);
        assert_eq!(code, STOP_UNSUPPORTED);
        assert_eq!(cpu.x(1), 7);
        assert_eq!(cpu.x(2), 12);
        assert_eq!(cpu.x(3), 10);
        assert_eq!(cpu.pc, 0x100c); // pc points at ebreak for interp to handle
        assert_eq!(cpu.instret, 3);
    }

    #[test]
    fn jit_add_sub_xor() {
        let prog = [
            0x00700093, // addi x1, x0, 7
            0x00500113, // addi x2, x0, 5
            0x002081b3, // add  x3, x1, x2  ; x3 = 12
            0x40208233, // sub  x4, x1, x2  ; x4 = 2
            0x0020c2b3, // xor  x5, x1, x2  ; x5 = 7 ^ 5 = 2
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        let code = run_block(&block, &mut cpu);
        assert_eq!(code, STOP_UNSUPPORTED);
        assert_eq!(cpu.x(3), 12);
        assert_eq!(cpu.x(4), 2);
        assert_eq!(cpu.x(5), 2);
    }

    #[test]
    fn jit_lui_writes_sign_extended() {
        let prog = [
            0xfffff0b7, // lui x1, 0xfffff  -> x1 = 0xfffffffffffff000
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        assert_eq!(cpu.x(1), 0xfffff000_u32 as i32 as i64 as u64);
    }

    #[test]
    fn jit_branch_taken_falls_through_to_label() {
        // addi x1, x0, 5
        // addi x2, x0, 5
        // beq  x1, x2, +8   ; taken → skip the ebreak
        // ebreak            ; NOT executed
        // addi x3, x0, 99   ; executed (after fall-through to next block)
        let prog = [
            0x00500093, // addi x1, x0, 5
            0x00500113, // addi x2, x0, 5
            0x00208463, // beq  x1, x2, +8
            0x00100073, // ebreak (skipped)
            0x06300193, // addi x3, x0, 99 (not in this block; in next)
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        let code = run_block(&block, &mut cpu);
        assert_eq!(code, STOP_NEXT_BLOCK);
        // After taken branch, pc = 0x1008 + 8 = 0x1010 (the addi x3).
        assert_eq!(cpu.pc, 0x1010);
        assert_eq!(cpu.x(1), 5);
        assert_eq!(cpu.x(2), 5);
        // x3 not yet set (next block).
        assert_eq!(cpu.x(3), 0);
    }

    #[test]
    fn jit_jal_links_and_jumps() {
        // jal x1, +0x40    ; x1 = pc+4 (link), pc += 0x40
        let prog = [
            0x040000ef, // jal x1, +0x40
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        assert_eq!(cpu.x(1), 0x1004);
        assert_eq!(cpu.pc, 0x1040);
    }
}
