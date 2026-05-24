//! Reference interpreter for RV64I.
//!
//! One instruction per [`step`] call. Engines for whole-program execution
//! live in `risky-runtime`; this stays a pure step function so the
//! reference engine can be reused by tests, fuzzers, and differential
//! harnesses.

use crate::cpu::Cpu64;
use crate::decode::{Instr, decode};
use crate::mem::{GuestMemory, MemFault};
use crate::trap::Trap;

/// What happened in this step.
#[derive(Clone, Debug)]
pub enum StepOutcome {
    /// Stepped one instruction; CPU state advanced.
    Ok,
    /// Architectural trap. CPU PC points at the trapping instruction.
    Trapped(Trap),
}

/// Step one RV64I instruction.
pub fn step<M: GuestMemory>(cpu: &mut Cpu64, mem: &mut M) -> StepOutcome {
    let pc = cpu.pc;
    let Ok(raw) = mem.fetch_u32(pc) else {
        return StepOutcome::Trapped(Trap::InstructionFault { pc });
    };
    let instr = decode(raw);
    execute(cpu, mem, pc, raw, instr)
}

#[inline]
fn execute<M: GuestMemory>(
    cpu: &mut Cpu64,
    mem: &mut M,
    pc: u64,
    raw: u32,
    instr: Instr,
) -> StepOutcome {
    // Default to PC += 4; control-flow ops overwrite.
    let mut next_pc = pc.wrapping_add(4);

    macro_rules! ld {
        ($m:ident . $f:ident ($addr:expr), $promote:expr) => {
            match $m.$f($addr) {
                Ok(v) => $promote(v),
                Err(e) => return StepOutcome::Trapped(load_fault(pc, $addr, e)),
            }
        };
    }
    macro_rules! st {
        ($m:ident . $f:ident ($addr:expr, $val:expr)) => {
            match $m.$f($addr, $val) {
                Ok(()) => {}
                Err(e) => return StepOutcome::Trapped(store_fault(pc, $addr, e)),
            }
        };
    }

    match instr {
        Instr::Lui { rd, imm } => cpu.set_x(rd, imm as u64),
        Instr::Auipc { rd, imm } => cpu.set_x(rd, pc.wrapping_add(imm as u64)),

        Instr::Jal { rd, imm } => {
            cpu.set_x(rd, next_pc);
            next_pc = pc.wrapping_add(imm as u64);
            if next_pc & 0x3 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedFetch { pc: next_pc });
            }
        }
        Instr::Jalr { rd, rs1, imm } => {
            let target = cpu.x(rs1).wrapping_add(imm as u64) & !1u64;
            cpu.set_x(rd, next_pc);
            next_pc = target;
            if next_pc & 0x3 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedFetch { pc: next_pc });
            }
        }

        Instr::Beq { rs1, rs2, imm } => {
            if cpu.x(rs1) == cpu.x(rs2) {
                next_pc = pc.wrapping_add(imm as u64);
            }
        }
        Instr::Bne { rs1, rs2, imm } => {
            if cpu.x(rs1) != cpu.x(rs2) {
                next_pc = pc.wrapping_add(imm as u64);
            }
        }
        Instr::Blt { rs1, rs2, imm } => {
            if (cpu.x(rs1) as i64) < (cpu.x(rs2) as i64) {
                next_pc = pc.wrapping_add(imm as u64);
            }
        }
        Instr::Bge { rs1, rs2, imm } => {
            if (cpu.x(rs1) as i64) >= (cpu.x(rs2) as i64) {
                next_pc = pc.wrapping_add(imm as u64);
            }
        }
        Instr::Bltu { rs1, rs2, imm } => {
            if cpu.x(rs1) < cpu.x(rs2) {
                next_pc = pc.wrapping_add(imm as u64);
            }
        }
        Instr::Bgeu { rs1, rs2, imm } => {
            if cpu.x(rs1) >= cpu.x(rs2) {
                next_pc = pc.wrapping_add(imm as u64);
            }
        }

        // ---- loads
        Instr::Lb { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u8(addr), |b: u8| (b as i8) as i64 as u64);
            cpu.set_x(rd, v);
        }
        Instr::Lh { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u16(addr), |h: u16| (h as i16) as i64 as u64);
            cpu.set_x(rd, v);
        }
        Instr::Lw { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u32(addr), |w: u32| (w as i32) as i64 as u64);
            cpu.set_x(rd, v);
        }
        Instr::Ld { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u64(addr), |d: u64| d);
            cpu.set_x(rd, v);
        }
        Instr::Lbu { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u8(addr), |b: u8| b as u64);
            cpu.set_x(rd, v);
        }
        Instr::Lhu { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u16(addr), |h: u16| h as u64);
            cpu.set_x(rd, v);
        }
        Instr::Lwu { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u32(addr), |w: u32| w as u64);
            cpu.set_x(rd, v);
        }

        // ---- stores
        Instr::Sb { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u8(addr, cpu.x(rs2) as u8));
        }
        Instr::Sh { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u16(addr, cpu.x(rs2) as u16));
        }
        Instr::Sw { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u32(addr, cpu.x(rs2) as u32));
        }
        Instr::Sd { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u64(addr, cpu.x(rs2)));
        }

        // ---- OP-IMM
        Instr::Addi { rd, rs1, imm } => cpu.set_x(rd, cpu.x(rs1).wrapping_add(imm as u64)),
        Instr::Slti { rd, rs1, imm } => {
            cpu.set_x(rd, ((cpu.x(rs1) as i64) < imm) as u64);
        }
        Instr::Sltiu { rd, rs1, imm } => {
            cpu.set_x(rd, (cpu.x(rs1) < (imm as u64)) as u64);
        }
        Instr::Xori { rd, rs1, imm } => cpu.set_x(rd, cpu.x(rs1) ^ (imm as u64)),
        Instr::Ori { rd, rs1, imm } => cpu.set_x(rd, cpu.x(rs1) | (imm as u64)),
        Instr::Andi { rd, rs1, imm } => cpu.set_x(rd, cpu.x(rs1) & (imm as u64)),
        Instr::Slli { rd, rs1, shamt } => cpu.set_x(rd, cpu.x(rs1) << shamt),
        Instr::Srli { rd, rs1, shamt } => cpu.set_x(rd, cpu.x(rs1) >> shamt),
        Instr::Srai { rd, rs1, shamt } => {
            cpu.set_x(rd, ((cpu.x(rs1) as i64) >> shamt) as u64);
        }

        // ---- OP-IMM-32 (word ops, sign-extend bit 31)
        Instr::Addiw { rd, rs1, imm } => {
            let v = (cpu.x(rs1) as u32).wrapping_add(imm as u32) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Slliw { rd, rs1, shamt } => {
            let v = ((cpu.x(rs1) as u32) << shamt) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Srliw { rd, rs1, shamt } => {
            let v = ((cpu.x(rs1) as u32) >> shamt) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Sraiw { rd, rs1, shamt } => {
            let v = ((cpu.x(rs1) as i32) >> shamt) as i64 as u64;
            cpu.set_x(rd, v);
        }

        // ---- OP
        Instr::Add { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1).wrapping_add(cpu.x(rs2))),
        Instr::Sub { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1).wrapping_sub(cpu.x(rs2))),
        Instr::Sll { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1) << (cpu.x(rs2) & 0x3f)),
        Instr::Slt { rd, rs1, rs2 } => {
            cpu.set_x(rd, ((cpu.x(rs1) as i64) < (cpu.x(rs2) as i64)) as u64);
        }
        Instr::Sltu { rd, rs1, rs2 } => cpu.set_x(rd, (cpu.x(rs1) < cpu.x(rs2)) as u64),
        Instr::Xor { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1) ^ cpu.x(rs2)),
        Instr::Srl { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1) >> (cpu.x(rs2) & 0x3f)),
        Instr::Sra { rd, rs1, rs2 } => {
            cpu.set_x(rd, ((cpu.x(rs1) as i64) >> (cpu.x(rs2) & 0x3f)) as u64);
        }
        Instr::Or { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1) | cpu.x(rs2)),
        Instr::And { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1) & cpu.x(rs2)),

        // ---- OP-32 (word ops)
        Instr::Addw { rd, rs1, rs2 } => {
            let v = (cpu.x(rs1) as u32).wrapping_add(cpu.x(rs2) as u32) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Subw { rd, rs1, rs2 } => {
            let v = (cpu.x(rs1) as u32).wrapping_sub(cpu.x(rs2) as u32) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Sllw { rd, rs1, rs2 } => {
            let v = ((cpu.x(rs1) as u32) << (cpu.x(rs2) & 0x1f)) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Srlw { rd, rs1, rs2 } => {
            let v = ((cpu.x(rs1) as u32) >> (cpu.x(rs2) & 0x1f)) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Sraw { rd, rs1, rs2 } => {
            let v = ((cpu.x(rs1) as i32) >> (cpu.x(rs2) & 0x1f)) as i64 as u64;
            cpu.set_x(rd, v);
        }

        Instr::Fence | Instr::FenceI => {} // single-hart no-op

        Instr::Ecall => return StepOutcome::Trapped(Trap::EnvCall { pc }),
        Instr::Ebreak => return StepOutcome::Trapped(Trap::Breakpoint { pc }),

        Instr::Illegal => {
            return StepOutcome::Trapped(Trap::IllegalInstruction { pc, raw });
        }
    }

    cpu.pc = next_pc;
    cpu.instret = cpu.instret.wrapping_add(1);
    StepOutcome::Ok
}

#[inline]
fn load_fault(pc: u64, addr: u64, e: MemFault) -> Trap {
    match e {
        MemFault::Misaligned { .. } => Trap::MisalignedLoad { pc, addr },
        _ => Trap::LoadFault { pc, addr },
    }
}

#[inline]
fn store_fault(pc: u64, addr: u64, e: MemFault) -> Trap {
    match e {
        MemFault::Misaligned { .. } => Trap::MisalignedStore { pc, addr },
        _ => Trap::StoreFault { pc, addr },
    }
}
