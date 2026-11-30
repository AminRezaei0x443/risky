//! Lower guest instructions into the optimizer IR.
//!
//! [`lower_to_ir`] turns the body of one guest basic block plus a
//! [`TerminatorSpec`] into an [`ir::Block`](crate::ir::Block). The supported
//! body subset is RV64I integer arithmetic, the M extension, integer loads
//! and stores, and the fused `lui`/`auipc`+`addi` constant forms. Any other
//! body instruction makes lowering return `None`, and the caller compiles the
//! block with the direct emitter instead.
//!
//! Lowering folds `x0` operands (for example `add rd, x0, rs2` becomes a copy)
//! and materializes `lui`/`auipc` results as constants. It performs no other
//! optimization; see [`crate::cse`] and [`crate::dce`].

use crate::ir::{Block, Cond, IrOp, LoadKind, StoreSize, Terminator, ValueId};
use risky_core::decode::Instr;

/// Block terminator as decoded by the caller. [`lower_to_ir`] turns it into
/// a [`Terminator`] and, for jumps with a link register, a write-back of the
/// return address.
#[derive(Copy, Clone, Debug)]
pub enum TerminatorSpec {
    /// Conditional branch (`beq`, `bne`, `blt`, `bge`, `bltu`, `bgeu`).
    Branch {
        /// Condition applied as `x[rs1] cond x[rs2]`.
        cond: Cond,
        /// First compared guest register.
        rs1: u8,
        /// Second compared guest register.
        rs2: u8,
        /// Guest PC when the condition holds (branch PC plus offset).
        taken_pc: u64,
        /// Guest PC when it does not (the next instruction).
        fall_pc: u64,
    },
    /// Jump to a constant target (`jal`, or fused `auipc`+`jalr`).
    Jump {
        /// Guest PC to continue at.
        target_pc: u64,
        /// Guest register that receives `link_pc`; 0, or any value of 32
        /// or more, writes nothing.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
    },
    /// Jump to `(x[rs1] + imm) & !1` (`jalr`).
    Indirect {
        /// Guest base register. Read before `link_reg` is written.
        rs1: u8,
        /// Signed offset.
        imm: i64,
        /// Guest register that receives `link_pc`; 0, or any value of 32
        /// or more, writes nothing.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
    },
}

/// Lowering state: tracks the current SSA value of each guest x-reg
/// and which regs have been written so we don't pessimistically flush
/// untouched regs at block exit.
/// The [`TerminatorSpec`] of a block whose last instruction is `instr`, at
/// `pc` and `length` bytes long: a conditional branch, `jal`, fused
/// `auipc`+`jalr`, or `jalr`. `None` for any other instruction, which the IR
/// path does not accept as a terminator.
#[must_use]
pub fn terminator_spec(instr: Instr, pc: u64, length: u64) -> Option<TerminatorSpec> {
    let branch = |cond, rs1, rs2, imm: i64| TerminatorSpec::Branch {
        cond,
        rs1,
        rs2,
        taken_pc: pc.wrapping_add(imm as u64),
        fall_pc: pc.wrapping_add(length),
    };
    Some(match instr {
        Instr::Beq { rs1, rs2, imm } => branch(Cond::EQ, rs1, rs2, imm),
        Instr::Bne { rs1, rs2, imm } => branch(Cond::NE, rs1, rs2, imm),
        Instr::Blt { rs1, rs2, imm } => branch(Cond::LT, rs1, rs2, imm),
        Instr::Bge { rs1, rs2, imm } => branch(Cond::GE, rs1, rs2, imm),
        Instr::Bltu { rs1, rs2, imm } => branch(Cond::LO, rs1, rs2, imm),
        Instr::Bgeu { rs1, rs2, imm } => branch(Cond::HS, rs1, rs2, imm),
        Instr::Jal { rd, imm } => TerminatorSpec::Jump {
            target_pc: pc.wrapping_add(imm as u64),
            link_reg: rd,
            link_pc: pc.wrapping_add(length),
        },
        Instr::FusedAuipcJalr { rd, imm } => TerminatorSpec::Jump {
            target_pc: pc.wrapping_add(imm as u64) & !1,
            link_reg: rd,
            link_pc: pc.wrapping_add(length),
        },
        Instr::Jalr { rd, rs1, imm } => TerminatorSpec::Indirect {
            rs1,
            imm,
            link_reg: rd,
            link_pc: pc.wrapping_add(length),
        },
        _ => return None,
    })
}

struct Lowering {
    current: [Option<ValueId>; 32],
    written: [bool; 32],
    block: Block,
}

impl Lowering {
    fn new(start_pc: u64, end_pc: u64, instr_count: u32) -> Self {
        Self {
            current: [None; 32],
            written: [false; 32],
            block: Block {
                start_pc,
                end_pc,
                instr_count,
                ops: Vec::new(),
                live_out: Vec::new(),
                // Placeholder; replaced before returning.
                terminator: Terminator::Jump { target_pc: end_pc },
            },
        }
    }

    /// Look up the current SSA value of guest reg `r`, inserting a
    /// `ReadXreg` op if this is the first reference. `x0` is wired to
    /// zero and synthesizes a fresh `ConstI64(0)` each time (future
    /// common-subexpression elimination can deduplicate).
    fn read_reg(&mut self, r: u8) -> ValueId {
        if r == 0 {
            return self.block.push(IrOp::ConstI64(0));
        }
        if let Some(v) = self.current[r as usize] {
            return v;
        }
        let v = self.block.push(IrOp::ReadXreg(r));
        self.current[r as usize] = Some(v);
        v
    }

    /// Record that guest reg `r` now holds value `v`. Writes to `x0`
    /// are silently dropped (x0 is hardwired zero in RV64).
    fn write_reg(&mut self, r: u8, v: ValueId) {
        if r == 0 {
            return;
        }
        self.current[r as usize] = Some(v);
        self.written[r as usize] = true;
    }

    /// Snapshot the live-out set: every guest reg that was written in
    /// this block flushes its final SSA value back to `cpu.xregs`.
    fn finalize(mut self) -> Block {
        for r in 1u8..32 {
            if self.written[r as usize] {
                if let Some(v) = self.current[r as usize] {
                    self.block.live_out.push((r, v));
                }
            }
        }
        self.block
    }
}

/// Lower one guest basic block to IR.
///
/// `body` holds the instructions before the terminator as
/// `(pc, instruction, length)`, where `length` is 2, 4, or 8 (8 for a fused
/// pair, which counts as two retired instructions). `start_pc`, `end_pc`,
/// and `instr_count` are copied into the returned [`Block`]; `instr_count`
/// must include the terminator. Loads and stores record the number of
/// instructions retired before them for precise fault accounting.
///
/// Returns `None` if any body instruction is outside the supported subset
/// (see the module documentation). The terminator is always accepted.
///
/// # Panics
///
/// Panics if the block needs more than `u16::MAX + 1` IR values.
#[must_use]
pub fn lower_to_ir(
    start_pc: u64,
    end_pc: u64,
    body: &[(u64, Instr, u64)],
    term: TerminatorSpec,
    instr_count: u32,
) -> Option<Block> {
    let mut lr = Lowering::new(start_pc, end_pc, instr_count);

    // `retired_before` tracks the count of guest instructions that
    // have fully retired before each op — used by the backend to
    // pre-bump cpu.instret so a faulting Load/Store reports a precise
    // retired figure.
    let mut retired_so_far: u32 = 0;
    for &(pc, instr, length) in body {
        if !lower_instr(&mut lr, pc, length, instr, retired_so_far) {
            return None;
        }
        let delta: u32 = if length == 8 { 2 } else { 1 };
        retired_so_far = retired_so_far.saturating_add(delta);
    }

    // Materialize the terminator. For Branch this just records the
    // SSA reads of rs1/rs2; for Jump-with-link and Indirect we also
    // append the link write before the terminator (so the live_out
    // flush in the epilogue handles it — see `emit_ir_jalr_ic`).
    let terminator = match term {
        TerminatorSpec::Branch { cond, rs1, rs2, taken_pc, fall_pc } => {
            let lhs = lr.read_reg(rs1);
            let rhs = lr.read_reg(rs2);
            Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc }
        }
        TerminatorSpec::Jump { target_pc, link_reg, link_pc } => {
            if link_reg != 0 && link_reg < 32 {
                let v = lr.block.push(IrOp::ConstI64(link_pc as i64));
                lr.write_reg(link_reg, v);
            }
            Terminator::Jump { target_pc }
        }
        TerminatorSpec::Indirect { rs1, imm, link_reg, link_pc } => {
            let rs1_val = lr.read_reg(rs1);
            if link_reg != 0 && link_reg < 32 {
                let v = lr.block.push(IrOp::ConstI64(link_pc as i64));
                lr.write_reg(link_reg, v);
            }
            Terminator::Indirect { rs1: rs1_val, imm, link_reg, link_pc }
        }
    };
    lr.block.terminator = terminator;

    Some(lr.finalize())
}

/// Lower one body instruction. Returns `false` if `instr` is outside
/// the IR subset, in which case the caller aborts and falls back to
/// direct codegen.
fn lower_instr(
    lr: &mut Lowering,
    pc: u64,
    length: u64,
    instr: Instr,
    retired_before: u32,
) -> bool {
    let _ = length;
    match instr {
        // ---- Constant materialization (Lui/Auipc + their fusions).
        Instr::Lui { rd, imm } | Instr::FusedLuiAddi { rd, imm } => {
            let v = lr.block.push(IrOp::ConstI64(imm));
            lr.write_reg(rd, v);
        }
        Instr::Auipc { rd, imm } | Instr::FusedAuipcAddi { rd, imm } => {
            let target = pc.wrapping_add(imm as u64);
            let v = lr.block.push(IrOp::ConstI64(target as i64));
            lr.write_reg(rd, v);
        }

        // ---- I-type ALU.
        Instr::Addi { rd, rs1, imm } => {
            let v = if rs1 == 0 {
                lr.block.push(IrOp::ConstI64(imm))
            } else {
                let a = lr.read_reg(rs1);
                lr.block.push(IrOp::AddI(a, imm))
            };
            lr.write_reg(rd, v);
        }
        Instr::Slti { rd, rs1, imm } => {
            let a = lr.read_reg(rs1);
            let v = lr.block.push(IrOp::SltIS(a, imm));
            lr.write_reg(rd, v);
        }
        Instr::Sltiu { rd, rs1, imm } => {
            let a = lr.read_reg(rs1);
            let v = lr.block.push(IrOp::SltIU(a, imm));
            lr.write_reg(rd, v);
        }
        Instr::Xori { rd, rs1, imm } => {
            let a = lr.read_reg(rs1);
            let v = lr.block.push(IrOp::XorI(a, imm));
            lr.write_reg(rd, v);
        }
        Instr::Ori { rd, rs1, imm } => {
            let a = lr.read_reg(rs1);
            let v = lr.block.push(IrOp::OrI(a, imm));
            lr.write_reg(rd, v);
        }
        Instr::Andi { rd, rs1, imm } => {
            let a = lr.read_reg(rs1);
            let v = lr.block.push(IrOp::AndI(a, imm));
            lr.write_reg(rd, v);
        }

        // ---- R-type ALU. x0 folds drop the actual op.
        Instr::Add { rd, rs1, rs2 } => {
            let v = match (rs1, rs2) {
                (0, 0) => lr.block.push(IrOp::ConstI64(0)),
                (0, _) => lr.read_reg(rs2),
                (_, 0) => lr.read_reg(rs1),
                (_, _) => {
                    let a = lr.read_reg(rs1);
                    let b = lr.read_reg(rs2);
                    lr.block.push(IrOp::Add(a, b))
                }
            };
            lr.write_reg(rd, v);
        }
        Instr::Sub { rd, rs1, rs2 } => {
            let v = if rs2 == 0 {
                // `sub rd, rs1, x0` = `mov rd, rs1`.
                lr.read_reg(rs1)
            } else {
                let a = lr.read_reg(rs1);
                let b = lr.read_reg(rs2);
                lr.block.push(IrOp::Sub(a, b))
            };
            lr.write_reg(rd, v);
        }
        Instr::And { rd, rs1, rs2 } => {
            let a = lr.read_reg(rs1);
            let b = lr.read_reg(rs2);
            let v = lr.block.push(IrOp::And(a, b));
            lr.write_reg(rd, v);
        }
        Instr::Or { rd, rs1, rs2 } => {
            let a = lr.read_reg(rs1);
            let b = lr.read_reg(rs2);
            let v = lr.block.push(IrOp::Or(a, b));
            lr.write_reg(rd, v);
        }
        Instr::Xor { rd, rs1, rs2 } => {
            let a = lr.read_reg(rs1);
            let b = lr.read_reg(rs2);
            let v = lr.block.push(IrOp::Xor(a, b));
            lr.write_reg(rd, v);
        }

        // ---- ALU completion in IR (mirrors direct codegen).
        //
        // Shifts (imm + reg, 64- and 32-bit), Slt/Sltu register form,
        // W-form ALU, M-extension. Every variant is pure modulo its
        // produced value — DCE drops dead results, CSE dedupes equal
        // expressions.

        // 64-bit shifts by register.
        Instr::Sll { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Sll),
        Instr::Srl { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Srl),
        Instr::Sra { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Sra),

        // 64-bit shifts by immediate.
        Instr::Slli { rd, rs1, shamt } => lower_shamt(lr, rd, rs1, shamt, IrOp::SllI),
        Instr::Srli { rd, rs1, shamt } => lower_shamt(lr, rd, rs1, shamt, IrOp::SrlI),
        Instr::Srai { rd, rs1, shamt } => lower_shamt(lr, rd, rs1, shamt, IrOp::SraI),

        // Set-less-than register form.
        Instr::Slt { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::SltS),
        Instr::Sltu { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::SltU),

        // W-form (32-bit) shifts.
        Instr::Sllw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::SllW),
        Instr::Srlw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::SrlW),
        Instr::Sraw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::SraW),
        Instr::Slliw { rd, rs1, shamt } => lower_shamt(lr, rd, rs1, shamt, IrOp::SllIW),
        Instr::Srliw { rd, rs1, shamt } => lower_shamt(lr, rd, rs1, shamt, IrOp::SrlIW),
        Instr::Sraiw { rd, rs1, shamt } => lower_shamt(lr, rd, rs1, shamt, IrOp::SraIW),

        // W-form ALU.
        Instr::Addiw { rd, rs1, imm } => {
            let a = lr.read_reg(rs1);
            let v = lr.block.push(IrOp::AddIW(a, imm));
            lr.write_reg(rd, v);
        }
        Instr::Addw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::AddW),
        Instr::Subw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::SubW),

        // M-extension 64-bit.
        Instr::Mul { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Mul),
        Instr::Mulh { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Mulh),
        Instr::Mulhsu { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Mulhsu),
        Instr::Mulhu { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Mulhu),
        Instr::Div { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Div),
        Instr::Divu { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Divu),
        Instr::Rem { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Rem),
        Instr::Remu { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::Remu),

        // M-extension W-form.
        Instr::Mulw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::MulW),
        Instr::Divw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::DivW),
        Instr::Divuw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::DivuW),
        Instr::Remw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::RemW),
        Instr::Remuw { rd, rs1, rs2 } => lower_bin(lr, rd, rs1, rs2, IrOp::RemuW),

        // ---- Memory loads. Each guest load lowers to one IrOp::Load
        // whose `pc` + `retired_before` thread precise-fault state to
        // the backend (it pre-bumps cpu.instret before emitting the
        // potentially-faulting load).
        Instr::Lb { rd, rs1, imm } => lower_load(lr, pc, retired_before, rd, rs1, imm, LoadKind::I8),
        Instr::Lh { rd, rs1, imm } => lower_load(lr, pc, retired_before, rd, rs1, imm, LoadKind::I16),
        Instr::Lw { rd, rs1, imm } => lower_load(lr, pc, retired_before, rd, rs1, imm, LoadKind::I32),
        Instr::Ld { rd, rs1, imm } => lower_load(lr, pc, retired_before, rd, rs1, imm, LoadKind::I64),
        Instr::Lbu { rd, rs1, imm } => lower_load(lr, pc, retired_before, rd, rs1, imm, LoadKind::U8),
        Instr::Lhu { rd, rs1, imm } => lower_load(lr, pc, retired_before, rd, rs1, imm, LoadKind::U16),
        Instr::Lwu { rd, rs1, imm } => lower_load(lr, pc, retired_before, rd, rs1, imm, LoadKind::U32),

        // ---- Memory stores. Push an IrOp::Store; its produced
        // ValueId is typically dead (the store's effect is the write
        // itself), pinned live by DCE via `has_side_effects`.
        Instr::Sb { rs1, rs2, imm } => lower_store(lr, pc, retired_before, rs1, rs2, imm, StoreSize::B),
        Instr::Sh { rs1, rs2, imm } => lower_store(lr, pc, retired_before, rs1, rs2, imm, StoreSize::H),
        Instr::Sw { rs1, rs2, imm } => lower_store(lr, pc, retired_before, rs1, rs2, imm, StoreSize::W),
        Instr::Sd { rs1, rs2, imm } => lower_store(lr, pc, retired_before, rs1, rs2, imm, StoreSize::D),

        // Outside the subset — bail.
        _ => return false,
    }
    true
}

/// Lower an R-type ALU op with two register sources to an IR
/// binary op. `make` is the `IrOp::*(a, b)` constructor.
fn lower_bin(
    lr: &mut Lowering,
    rd: u8,
    rs1: u8,
    rs2: u8,
    make: fn(ValueId, ValueId) -> IrOp,
) {
    let a = lr.read_reg(rs1);
    let b = lr.read_reg(rs2);
    let v = lr.block.push(make(a, b));
    lr.write_reg(rd, v);
}

/// Lower an immediate-shift to an IR shift-by-shamt op.
fn lower_shamt(
    lr: &mut Lowering,
    rd: u8,
    rs1: u8,
    shamt: u8,
    make: fn(ValueId, u8) -> IrOp,
) {
    let a = lr.read_reg(rs1);
    let v = lr.block.push(make(a, shamt));
    lr.write_reg(rd, v);
}

fn lower_load(
    lr: &mut Lowering,
    pc: u64,
    retired_before: u32,
    rd: u8,
    rs1: u8,
    imm: i64,
    kind: LoadKind,
) {
    let base = lr.read_reg(rs1);
    let v = lr.block.push(IrOp::Load {
        base,
        imm,
        kind,
        pc,
        retired_before,
    });
    lr.write_reg(rd, v);
}

fn lower_store(
    lr: &mut Lowering,
    pc: u64,
    retired_before: u32,
    rs1: u8,
    rs2: u8,
    imm: i64,
    size: StoreSize,
) {
    let base = lr.read_reg(rs1);
    let val = lr.read_reg(rs2);
    lr.block.push(IrOp::Store {
        base,
        val,
        imm,
        size,
        pc,
        retired_before,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowers_addi_chain_with_one_readxreg() {
        // addi x5, x6, 10
        // addi x5, x5, 20
        // addi x5, x5, 30
        let body = [
            (0x1000, Instr::Addi { rd: 5, rs1: 6, imm: 10 }, 4),
            (0x1004, Instr::Addi { rd: 5, rs1: 5, imm: 20 }, 4),
            (0x1008, Instr::Addi { rd: 5, rs1: 5, imm: 30 }, 4),
        ];
        let term = TerminatorSpec::Jump {
            target_pc: 0x2000,
            link_reg: 0,
            link_pc: 0,
        };
        let block = lower_to_ir(0x1000, 0x100c, &body, term, 3).expect("lowering");
        // Exactly one ReadXreg(6); three AddIs; live-out flushes x5.
        let n_reads = block
            .ops
            .iter()
            .filter(|o| matches!(o, IrOp::ReadXreg(6)))
            .count();
        assert_eq!(n_reads, 1);
        let n_addis = block
            .ops
            .iter()
            .filter(|o| matches!(o, IrOp::AddI(_, _)))
            .count();
        assert_eq!(n_addis, 3);
        assert_eq!(block.live_out, vec![(5, ValueId(3))]);
    }

    #[test]
    fn lowers_lui_addi_to_const() {
        // lui x10, 0x12345  (imm in Instr is pre-shifted by decoder)
        // addi x10, x10, 0x67
        // (Or as one FusedLuiAddi.)
        let body = [
            (0x1000, Instr::FusedLuiAddi { rd: 10, imm: 0x12345 * 4096 + 0x67 }, 8),
        ];
        let term = TerminatorSpec::Jump {
            target_pc: 0x1008,
            link_reg: 0,
            link_pc: 0,
        };
        let block = lower_to_ir(0x1000, 0x1008, &body, term, 2).expect("lowering");
        assert_eq!(block.ops.len(), 1);
        assert!(matches!(block.ops[0], IrOp::ConstI64(_)));
        assert_eq!(block.live_out, vec![(10, ValueId(0))]);
    }

    #[test]
    fn x0_writes_are_dropped() {
        // addi x0, x1, 5 — RISC-V's "discarded" form, must not flush.
        let body = [
            (0x1000, Instr::Addi { rd: 0, rs1: 1, imm: 5 }, 4),
        ];
        let term = TerminatorSpec::Jump {
            target_pc: 0x1004,
            link_reg: 0,
            link_pc: 0,
        };
        let block = lower_to_ir(0x1000, 0x1004, &body, term, 1).expect("lowering");
        assert!(block.live_out.is_empty());
    }

    #[test]
    fn add_with_x0_folds_to_mov() {
        // add x5, x0, x6 — pure mov.
        let body = [
            (0x1000, Instr::Add { rd: 5, rs1: 0, rs2: 6 }, 4),
        ];
        let term = TerminatorSpec::Jump {
            target_pc: 0x1004,
            link_reg: 0,
            link_pc: 0,
        };
        let block = lower_to_ir(0x1000, 0x1004, &body, term, 1).expect("lowering");
        // Only ReadXreg(6); no Add op.
        assert_eq!(block.ops.len(), 1);
        assert!(matches!(block.ops[0], IrOp::ReadXreg(6)));
        assert_eq!(block.live_out, vec![(5, ValueId(0))]);
    }

    #[test]
    fn unsupported_instr_returns_none() {
        // Csrrw is still outside the IR subset (CSR ops route
        // through direct codegen only). Using it keeps the
        // "lowering bails out cleanly" check on a stable target.
        let body = [
            (0x1000, Instr::Csrrw { rd: 5, rs1: 1, csr: 0x340 }, 4),
        ];
        let term = TerminatorSpec::Jump {
            target_pc: 0x1004,
            link_reg: 0,
            link_pc: 0,
        };
        assert!(lower_to_ir(0x1000, 0x1004, &body, term, 1).is_none());
    }

    #[test]
    fn branch_terminator_reads_rs1_rs2() {
        // addi x5, x0, 1
        // ... then a Bne x5, x6, label
        let body = [
            (0x1000, Instr::Addi { rd: 5, rs1: 0, imm: 1 }, 4),
        ];
        let term = TerminatorSpec::Branch {
            cond: Cond::NE,
            rs1: 5,
            rs2: 6,
            taken_pc: 0x2000,
            fall_pc: 0x1008,
        };
        let block = lower_to_ir(0x1000, 0x1008, &body, term, 2).expect("lowering");
        // x5 read via the previous ConstI64; x6 needs a ReadXreg.
        let has_xreg6 = block
            .ops
            .iter()
            .any(|o| matches!(o, IrOp::ReadXreg(6)));
        assert!(has_xreg6);
        assert!(matches!(block.terminator, Terminator::Branch { cond: Cond::NE, .. }));
    }

    #[test]
    fn jal_with_link_writes_link_reg() {
        let body: [(u64, Instr, u64); 0] = [];
        let term = TerminatorSpec::Jump {
            target_pc: 0x2000,
            link_reg: 1, // ra
            link_pc: 0x1004,
        };
        let block = lower_to_ir(0x1000, 0x1004, &body, term, 1).expect("lowering");
        // Link reg x1 must appear in live_out.
        assert!(block.live_out.iter().any(|(r, _)| *r == 1));
    }
}
