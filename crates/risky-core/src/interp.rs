//! Reference interpreter for RV64I.
//!
//! One instruction per [`step`] call. Engines for whole-program execution
//! live in `risky-runtime`; this stays a pure step function so the
//! reference engine can be reused by tests, fuzzers, and differential
//! harnesses.

use crate::cpu::{Cpu64, Reservation};
use crate::decode::{Instr, decode};
use crate::mem::{GuestMemory, MemFault};
use crate::predecode::Predecoded;
use crate::rvc::decompress;
use crate::trap::Trap;

/// What happened in this step.
#[derive(Clone, Debug)]
pub enum StepOutcome {
    /// Stepped one instruction; CPU state advanced.
    Ok,
    /// Architectural trap. CPU PC points at the trapping instruction.
    Trapped(Trap),
}

/// Step one instruction using the predecoded slot table. Falls back to
/// [`step`] (full fetch + decode) if the PC is outside any predecoded
/// region — useful for guest-modified pages once SMC is allowed.
#[inline]
pub fn step_fast<M: GuestMemory>(
    cpu: &mut Cpu64,
    mem: &mut M,
    pre: &Predecoded,
) -> StepOutcome {
    let pc = cpu.pc;
    if let Some(slot) = pre.slot(pc) {
        step_with_instr(cpu, mem, pc, slot.instr, u64::from(slot.length))
    } else {
        step(cpu, mem)
    }
}

/// Execute an already-decoded instruction. The `length` parameter (2 or 4)
/// is the PC-advance for fall-through; control-flow ops override it.
/// `raw` is only consulted on `Illegal` traps — pass 0 from predecoded
/// callers since the original bytes have been discarded.
#[inline]
pub fn step_with_instr<M: GuestMemory>(
    cpu: &mut Cpu64,
    mem: &mut M,
    pc: u64,
    instr: Instr,
    length: u64,
) -> StepOutcome {
    execute(cpu, mem, pc, 0, instr, length)
}

/// Step one instruction (RV64I, optionally RVC compressed).
///
/// Fetches 16 bits to detect length. If the low two bits are not `0b11`
/// the instruction is compressed: decompress to canonical 32-bit form,
/// decode, execute, advance PC by 2. Otherwise fetch the full word,
/// decode, execute, advance by 4.
pub fn step<M: GuestMemory>(cpu: &mut Cpu64, mem: &mut M) -> StepOutcome {
    let pc = cpu.pc;
    let Ok(lo) = mem.fetch_u16(pc) else {
        return StepOutcome::Trapped(Trap::InstructionFault { pc });
    };
    if (lo & 0b11) != 0b11 {
        // Compressed: decompress to canonical 32-bit form, execute, +2.
        let raw = decompress(lo);
        let instr = decode(raw);
        execute(cpu, mem, pc, raw, instr, 2)
    } else {
        // Full 32-bit instruction.
        let Ok(raw) = mem.fetch_u32(pc) else {
            return StepOutcome::Trapped(Trap::InstructionFault { pc });
        };
        let instr = decode(raw);
        execute(cpu, mem, pc, raw, instr, 4)
    }
}

#[inline]
fn execute<M: GuestMemory>(
    cpu: &mut Cpu64,
    mem: &mut M,
    pc: u64,
    raw: u32,
    instr: Instr,
    length: u64,
) -> StepOutcome {
    // Default to PC += length; control-flow ops overwrite.
    let mut next_pc = pc.wrapping_add(length);

    macro_rules! ld {
        ($m:ident . $f:ident ($addr:expr), $promote:expr) => {
            match $m.$f($addr) {
                Ok(v) => $promote(v),
                Err(e) => return StepOutcome::Trapped(load_fault(pc, $addr, e)),
            }
        };
    }
    macro_rules! st {
        ($m:ident . $f:ident ($addr:expr, $val:expr), size = $size:expr) => {{
            let addr_eval = $addr;
            match $m.$f(addr_eval, $val) {
                Ok(()) => cpu.invalidate_reservation_if_overlaps(addr_eval, $size),
                Err(e) => return StepOutcome::Trapped(store_fault(pc, addr_eval, e)),
            }
        }};
    }
    macro_rules! amo_w {
        ($cpu:ident, $mem:ident, $pc:ident, $rd:expr, $rs1:expr, $rs2:expr, $op:expr) => {{
            let addr = $cpu.x($rs1);
            if addr & 0x3 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedStore { pc: $pc, addr });
            }
            let old = match $mem.read_u32(addr) {
                Ok(v) => v,
                Err(e) => return StepOutcome::Trapped(load_fault($pc, addr, e)),
            };
            let new_val = ($op)(old, $cpu.x($rs2) as u32);
            if let Err(e) = $mem.write_u32(addr, new_val) {
                return StepOutcome::Trapped(store_fault($pc, addr, e));
            }
            $cpu.invalidate_reservation_if_overlaps(addr, 4);
            $cpu.set_x($rd, old as i32 as i64 as u64);
        }};
    }
    macro_rules! amo_d {
        ($cpu:ident, $mem:ident, $pc:ident, $rd:expr, $rs1:expr, $rs2:expr, $op:expr) => {{
            let addr = $cpu.x($rs1);
            if addr & 0x7 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedStore { pc: $pc, addr });
            }
            let old = match $mem.read_u64(addr) {
                Ok(v) => v,
                Err(e) => return StepOutcome::Trapped(load_fault($pc, addr, e)),
            };
            let new_val = ($op)(old, $cpu.x($rs2));
            if let Err(e) = $mem.write_u64(addr, new_val) {
                return StepOutcome::Trapped(store_fault($pc, addr, e));
            }
            $cpu.invalidate_reservation_if_overlaps(addr, 8);
            $cpu.set_x($rd, old);
        }};
    }

    match instr {
        Instr::Lui { rd, imm } => cpu.set_x(rd, imm as u64),
        Instr::Auipc { rd, imm } => cpu.set_x(rd, pc.wrapping_add(imm as u64)),

        Instr::Jal { rd, imm } => {
            cpu.set_x(rd, next_pc);
            next_pc = pc.wrapping_add(imm as u64);
            // IALIGN=16 with C: branch targets must be 2-byte aligned.
            if next_pc & 0x1 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedFetch { pc: next_pc });
            }
        }
        Instr::Jalr { rd, rs1, imm } => {
            let target = cpu.x(rs1).wrapping_add(imm as u64) & !1u64;
            cpu.set_x(rd, next_pc);
            next_pc = target;
            // IALIGN=16 with C: branch targets must be 2-byte aligned.
            if next_pc & 0x1 != 0 {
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
            st!(mem.write_u8(addr, cpu.x(rs2) as u8), size = 1);
        }
        Instr::Sh { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u16(addr, cpu.x(rs2) as u16), size = 2);
        }
        Instr::Sw { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u32(addr, cpu.x(rs2) as u32), size = 4);
        }
        Instr::Sd { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u64(addr, cpu.x(rs2)), size = 8);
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

        // ---- M extension
        Instr::Mul { rd, rs1, rs2 } => cpu.set_x(rd, cpu.x(rs1).wrapping_mul(cpu.x(rs2))),
        Instr::Mulh { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as i64 as i128;
            let b = cpu.x(rs2) as i64 as i128;
            cpu.set_x(rd, ((a * b) >> 64) as u64);
        }
        Instr::Mulhsu { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as i64 as i128;
            let b = cpu.x(rs2) as u128 as i128;
            cpu.set_x(rd, ((a * b) >> 64) as u64);
        }
        Instr::Mulhu { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as u128;
            let b = cpu.x(rs2) as u128;
            cpu.set_x(rd, ((a * b) >> 64) as u64);
        }
        Instr::Div { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as i64;
            let b = cpu.x(rs2) as i64;
            let v = if b == 0 {
                u64::MAX // -1
            } else if a == i64::MIN && b == -1 {
                a as u64 // signed overflow: spec returns dividend
            } else {
                (a / b) as u64
            };
            cpu.set_x(rd, v);
        }
        Instr::Divu { rd, rs1, rs2 } => {
            let a = cpu.x(rs1);
            let b = cpu.x(rs2);
            cpu.set_x(rd, if b == 0 { u64::MAX } else { a / b });
        }
        Instr::Rem { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as i64;
            let b = cpu.x(rs2) as i64;
            let v = if b == 0 {
                a as u64 // div-by-zero remainder: spec returns dividend
            } else if a == i64::MIN && b == -1 {
                0 // overflow remainder is 0
            } else {
                (a % b) as u64
            };
            cpu.set_x(rd, v);
        }
        Instr::Remu { rd, rs1, rs2 } => {
            let a = cpu.x(rs1);
            let b = cpu.x(rs2);
            cpu.set_x(rd, if b == 0 { a } else { a % b });
        }

        // ---- M extension RV64 word ops (operate on lower 32 bits, sign-extend)
        Instr::Mulw { rd, rs1, rs2 } => {
            let v = (cpu.x(rs1) as u32).wrapping_mul(cpu.x(rs2) as u32) as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::Divw { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as i32;
            let b = cpu.x(rs2) as i32;
            let v = if b == 0 {
                u64::MAX
            } else if a == i32::MIN && b == -1 {
                a as i64 as u64
            } else {
                (a / b) as i64 as u64
            };
            cpu.set_x(rd, v);
        }
        Instr::Divuw { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as u32;
            let b = cpu.x(rs2) as u32;
            let v = if b == 0 { u64::MAX } else { (a / b) as i32 as i64 as u64 };
            cpu.set_x(rd, v);
        }
        Instr::Remw { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as i32;
            let b = cpu.x(rs2) as i32;
            let v = if b == 0 {
                a as i64 as u64
            } else if a == i32::MIN && b == -1 {
                0
            } else {
                (a % b) as i64 as u64
            };
            cpu.set_x(rd, v);
        }
        Instr::Remuw { rd, rs1, rs2 } => {
            let a = cpu.x(rs1) as u32;
            let b = cpu.x(rs2) as u32;
            let v = if b == 0 { a as i32 as i64 as u64 } else { (a % b) as i32 as i64 as u64 };
            cpu.set_x(rd, v);
        }

        // ---- A extension: LR/SC
        Instr::LrW { rd, rs1 } => {
            let addr = cpu.x(rs1);
            if addr & 0x3 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedLoad { pc, addr });
            }
            let v = match mem.read_u32(addr) {
                Ok(v) => v,
                Err(e) => return StepOutcome::Trapped(load_fault(pc, addr, e)),
            };
            cpu.reservation = Some(Reservation { addr, size: 4 });
            cpu.set_x(rd, v as i32 as i64 as u64);
        }
        Instr::LrD { rd, rs1 } => {
            let addr = cpu.x(rs1);
            if addr & 0x7 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedLoad { pc, addr });
            }
            let v = match mem.read_u64(addr) {
                Ok(v) => v,
                Err(e) => return StepOutcome::Trapped(load_fault(pc, addr, e)),
            };
            cpu.reservation = Some(Reservation { addr, size: 8 });
            cpu.set_x(rd, v);
        }
        Instr::ScW { rd, rs1, rs2 } => {
            let addr = cpu.x(rs1);
            if addr & 0x3 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedStore { pc, addr });
            }
            let valid = matches!(cpu.reservation, Some(r) if r.addr == addr && r.size == 4);
            if valid {
                if let Err(e) = mem.write_u32(addr, cpu.x(rs2) as u32) {
                    return StepOutcome::Trapped(store_fault(pc, addr, e));
                }
                cpu.set_x(rd, 0);
            } else {
                cpu.set_x(rd, 1);
            }
            // SC always clears the reservation, whether it succeeded or not.
            cpu.reservation = None;
        }
        Instr::ScD { rd, rs1, rs2 } => {
            let addr = cpu.x(rs1);
            if addr & 0x7 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedStore { pc, addr });
            }
            let valid = matches!(cpu.reservation, Some(r) if r.addr == addr && r.size == 8);
            if valid {
                if let Err(e) = mem.write_u64(addr, cpu.x(rs2)) {
                    return StepOutcome::Trapped(store_fault(pc, addr, e));
                }
                cpu.set_x(rd, 0);
            } else {
                cpu.set_x(rd, 1);
            }
            cpu.reservation = None;
        }

        // ---- A extension: AMO ops. Each loads old, computes new, stores new,
        // returns old to rd, invalidates any reservation overlapping the range.
        Instr::AmoSwapW { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, |_, x| x),
        Instr::AmoAddW  { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, u32::wrapping_add),
        Instr::AmoXorW  { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, |a, b| a ^ b),
        Instr::AmoAndW  { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, |a, b| a & b),
        Instr::AmoOrW   { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, |a, b| a | b),
        Instr::AmoMinW  { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, |a, b| (a as i32).min(b as i32) as u32),
        Instr::AmoMaxW  { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, |a, b| (a as i32).max(b as i32) as u32),
        Instr::AmoMinuW { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, u32::min),
        Instr::AmoMaxuW { rd, rs1, rs2 } => amo_w!(cpu, mem, pc, rd, rs1, rs2, u32::max),

        Instr::AmoSwapD { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, |_, x| x),
        Instr::AmoAddD  { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, u64::wrapping_add),
        Instr::AmoXorD  { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, |a, b| a ^ b),
        Instr::AmoAndD  { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, |a, b| a & b),
        Instr::AmoOrD   { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, |a, b| a | b),
        Instr::AmoMinD  { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, |a, b| (a as i64).min(b as i64) as u64),
        Instr::AmoMaxD  { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, |a, b| (a as i64).max(b as i64) as u64),
        Instr::AmoMinuD { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, u64::min),
        Instr::AmoMaxuD { rd, rs1, rs2 } => amo_d!(cpu, mem, pc, rd, rs1, rs2, u64::max),

        Instr::Fence | Instr::FenceI => {} // single-hart no-op

        // ---- Zicsr. Read-modify-write semantics; rd gets the OLD value.
        // For CSRRS/CSRRC, rs1=0 means "read only, don't modify".
        Instr::Csrrw { rd, rs1, csr } => {
            let new_val = cpu.x(rs1);
            let old = if rd != 0 { cpu.read_csr(csr) } else { 0 };
            cpu.write_csr(csr, new_val);
            cpu.set_x(rd, old);
        }
        Instr::Csrrs { rd, rs1, csr } => {
            let old = cpu.read_csr(csr);
            if rs1 != 0 {
                cpu.write_csr(csr, old | cpu.x(rs1));
            }
            cpu.set_x(rd, old);
        }
        Instr::Csrrc { rd, rs1, csr } => {
            let old = cpu.read_csr(csr);
            if rs1 != 0 {
                cpu.write_csr(csr, old & !cpu.x(rs1));
            }
            cpu.set_x(rd, old);
        }
        Instr::Csrrwi { rd, uimm, csr } => {
            let old = if rd != 0 { cpu.read_csr(csr) } else { 0 };
            cpu.write_csr(csr, u64::from(uimm));
            cpu.set_x(rd, old);
        }
        Instr::Csrrsi { rd, uimm, csr } => {
            let old = cpu.read_csr(csr);
            if uimm != 0 {
                cpu.write_csr(csr, old | u64::from(uimm));
            }
            cpu.set_x(rd, old);
        }
        Instr::Csrrci { rd, uimm, csr } => {
            let old = cpu.read_csr(csr);
            if uimm != 0 {
                cpu.write_csr(csr, old & !u64::from(uimm));
            }
            cpu.set_x(rd, old);
        }

        // ---- Privileged: M1 stubs. MRET/SRET jump to mepc/sepc; WFI is a
        // no-op (we're single-hart, nothing to wait for).
        Instr::Mret => {
            let mepc = cpu.read_csr(0x341);
            next_pc = mepc;
        }
        Instr::Sret => {
            let sepc = cpu.read_csr(0x141);
            next_pc = sepc;
        }
        Instr::Wfi => {} // no-op

        // ---- M2 macro-op fusions (length = 8 → next_pc skips the pair)
        Instr::FusedAuipcAddi { rd, imm } => {
            cpu.set_x(rd, pc.wrapping_add(imm as u64));
        }
        Instr::FusedLuiAddi { rd, imm } => {
            cpu.set_x(rd, imm as u64);
        }
        Instr::FusedAuipcJalr { rd, imm } => {
            // Link register holds the address after the pair (pc + 8).
            cpu.set_x(rd, next_pc);
            next_pc = pc.wrapping_add(imm as u64) & !1u64;
            if next_pc & 0x1 != 0 {
                return StepOutcome::Trapped(Trap::MisalignedFetch { pc: next_pc });
            }
        }
        Instr::FusedZext32 { rd, rs1 } => {
            cpu.set_x(rd, cpu.x(rs1) & 0xffff_ffff);
        }
        Instr::FusedSext32 { rd, rs1 } => {
            cpu.set_x(rd, (cpu.x(rs1) as u32) as i32 as i64 as u64);
        }

        // ---------------- F / D extensions ----------------
        //
        // Implementation note: we use Rust's native f32/f64 ops, which give
        // IEEE 754 round-to-nearest-even behavior matching the default rm.
        // The `rm` field in funct3 is currently ignored — only the default
        // rounding mode is honored. FCSR exception flags (NV, DZ, OF, UF,
        // NX) are best-effort; full tracking comes with a softfloat backend.

        Instr::Flw { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u32(addr), |w: u32| w);
            cpu.write_f32_bits(rd, v);
        }
        Instr::Fld { rd, rs1, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            let v = ld!(mem.read_u64(addr), |d: u64| d);
            cpu.write_f64_bits(rd, v);
        }
        Instr::Fsw { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            // Per spec: FSW stores the low 32 bits regardless of NaN-boxing.
            let raw = cpu.fregs[(rs2 & 0x1f) as usize] as u32;
            st!(mem.write_u32(addr, raw), size = 4);
        }
        Instr::Fsd { rs1, rs2, imm } => {
            let addr = cpu.x(rs1).wrapping_add(imm as u64);
            st!(mem.write_u64(addr, cpu.read_f64_bits(rs2)), size = 8);
        }

        // ---- F arithmetic
        Instr::FaddS { rd, rs1, rs2 } => f32_arith(cpu, rd, rs1, rs2, FOp::Add),
        Instr::FsubS { rd, rs1, rs2 } => f32_arith(cpu, rd, rs1, rs2, FOp::Sub),
        Instr::FmulS { rd, rs1, rs2 } => f32_arith(cpu, rd, rs1, rs2, FOp::Mul),
        Instr::FdivS { rd, rs1, rs2 } => f32_arith(cpu, rd, rs1, rs2, FOp::Div),
        Instr::FsqrtS { rd, rs1 } => {
            let a_bits = cpu.read_f32_bits(rs1);
            let a = f32::from_bits(a_bits);
            let mut flags = 0u32;
            if is_snan_f32(a_bits) || (a < 0.0 && !a.is_nan()) {
                flags |= FFLAG_NV;
            }
            let r = libm::sqrtf(a);
            if !r.is_nan() {
                let exact = libm::sqrt(a as f64);
                if (r as f64) != exact { flags |= FFLAG_NX; }
            }
            cpu.raise_fflags(flags);
            cpu.write_f32_bits(rd, canonical_f32(r));
        }
        Instr::FminS { rd, rs1, rs2 } => {
            let ab = cpu.read_f32_bits(rs1);
            let bb = cpu.read_f32_bits(rs2);
            if is_snan_f32(ab) || is_snan_f32(bb) { cpu.raise_fflags(FFLAG_NV); }
            cpu.write_f32_bits(rd, canonical_f32(f32_min(f32::from_bits(ab), f32::from_bits(bb))));
        }
        Instr::FmaxS { rd, rs1, rs2 } => {
            let ab = cpu.read_f32_bits(rs1);
            let bb = cpu.read_f32_bits(rs2);
            if is_snan_f32(ab) || is_snan_f32(bb) { cpu.raise_fflags(FFLAG_NV); }
            cpu.write_f32_bits(rd, canonical_f32(f32_max(f32::from_bits(ab), f32::from_bits(bb))));
        }

        // ---- F FMA: result = ±(a * b ± c). We use f32::mul_add for
        // single-rounding precision.
        Instr::FmaddS  { rd, rs1, rs2, rs3 } => f32_fma(cpu, rd, rs1, rs2, rs3, false, false),
        Instr::FmsubS  { rd, rs1, rs2, rs3 } => f32_fma(cpu, rd, rs1, rs2, rs3, false, true),
        Instr::FnmsubS { rd, rs1, rs2, rs3 } => f32_fma(cpu, rd, rs1, rs2, rs3, true, true),
        Instr::FnmaddS { rd, rs1, rs2, rs3 } => f32_fma(cpu, rd, rs1, rs2, rs3, true, false),

        // ---- F sign-injection
        Instr::FsgnjS  { rd, rs1, rs2 } => {
            let a = cpu.read_f32_bits(rs1);
            let b = cpu.read_f32_bits(rs2);
            cpu.write_f32_bits(rd, (a & 0x7fff_ffff) | (b & 0x8000_0000));
        }
        Instr::FsgnjnS { rd, rs1, rs2 } => {
            let a = cpu.read_f32_bits(rs1);
            let b = cpu.read_f32_bits(rs2);
            cpu.write_f32_bits(rd, (a & 0x7fff_ffff) | (!b & 0x8000_0000));
        }
        Instr::FsgnjxS { rd, rs1, rs2 } => {
            let a = cpu.read_f32_bits(rs1);
            let b = cpu.read_f32_bits(rs2);
            cpu.write_f32_bits(rd, a ^ (b & 0x8000_0000));
        }

        // ---- F moves between GPR and FPR (bit copy)
        Instr::FmvXW { rd, rs1 } => {
            // Per spec: low 32 bits preserved bit-for-bit (no NaN-box check).
            let v = cpu.fregs[(rs1 & 0x1f) as usize] as u32 as i32 as i64 as u64;
            cpu.set_x(rd, v);
        }
        Instr::FmvWX { rd, rs1 } => cpu.write_f32_bits(rd, cpu.x(rs1) as u32),

        // ---- F compare (NaN handling per spec: FEQ is quiet; FLT/FLE signal)
        Instr::FeqS { rd, rs1, rs2 } => {
            let ab = cpu.read_f32_bits(rs1);
            let bb = cpu.read_f32_bits(rs2);
            if is_snan_f32(ab) || is_snan_f32(bb) { cpu.raise_fflags(FFLAG_NV); }
            let a = f32::from_bits(ab);
            let b = f32::from_bits(bb);
            cpu.set_x(rd, u64::from(a == b));
        }
        Instr::FltS { rd, rs1, rs2 } => {
            let a = f32::from_bits(cpu.read_f32_bits(rs1));
            let b = f32::from_bits(cpu.read_f32_bits(rs2));
            if a.is_nan() || b.is_nan() { cpu.raise_fflags(FFLAG_NV); }
            cpu.set_x(rd, u64::from(a < b));
        }
        Instr::FleS { rd, rs1, rs2 } => {
            let a = f32::from_bits(cpu.read_f32_bits(rs1));
            let b = f32::from_bits(cpu.read_f32_bits(rs2));
            if a.is_nan() || b.is_nan() { cpu.raise_fflags(FFLAG_NV); }
            cpu.set_x(rd, u64::from(a <= b));
        }

        Instr::FclassS { rd, rs1 } => {
            let bits = cpu.read_f32_bits(rs1);
            cpu.set_x(rd, fclass_f32(bits));
        }

        // ---- F conversions (set NV on out-of-range/NaN; NX on inexact)
        Instr::FcvtWS  { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, i32::MIN as f64, i32::MAX as f64)); cpu.set_x(rd, f32_to_w(v) as i64 as u64); }
        Instr::FcvtWuS { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, 0.0, u32::MAX as f64)); cpu.set_x(rd, f32_to_wu(v) as i32 as i64 as u64); }
        Instr::FcvtLS  { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, i64::MIN as f64, i64::MAX as f64)); cpu.set_x(rd, f32_to_l(v) as u64); }
        Instr::FcvtLuS { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, 0.0, u64::MAX as f64)); cpu.set_x(rd, f32_to_lu(v)); }
        Instr::FcvtSW  { rd, rs1 } => cpu.write_f32_bits(rd, (cpu.x(rs1) as i32 as f32).to_bits()),
        Instr::FcvtSWu { rd, rs1 } => cpu.write_f32_bits(rd, ((cpu.x(rs1) as u32) as f32).to_bits()),
        Instr::FcvtSL  { rd, rs1 } => cpu.write_f32_bits(rd, (cpu.x(rs1) as i64 as f32).to_bits()),
        Instr::FcvtSLu { rd, rs1 } => cpu.write_f32_bits(rd, (cpu.x(rs1) as f32).to_bits()),

        // ---- D arithmetic
        Instr::FaddD { rd, rs1, rs2 } => f64_arith(cpu, rd, rs1, rs2, FOp::Add),
        Instr::FsubD { rd, rs1, rs2 } => f64_arith(cpu, rd, rs1, rs2, FOp::Sub),
        Instr::FmulD { rd, rs1, rs2 } => f64_arith(cpu, rd, rs1, rs2, FOp::Mul),
        Instr::FdivD { rd, rs1, rs2 } => f64_arith(cpu, rd, rs1, rs2, FOp::Div),
        Instr::FsqrtD { rd, rs1 } => {
            let a_bits = cpu.read_f64_bits(rs1);
            let a = f64::from_bits(a_bits);
            let mut flags = 0u32;
            if is_snan_f64(a_bits) || (a < 0.0 && !a.is_nan()) {
                flags |= FFLAG_NV;
            }
            let r = libm::sqrt(a);
            if !r.is_nan() && a > 0.0 {
                // residual = a - r*r; if non-zero, NX. Using FMA for exact r*r.
                let resid = libm::fma(r, r, -a);
                if resid != 0.0 { flags |= FFLAG_NX; }
            }
            cpu.raise_fflags(flags);
            cpu.write_f64_bits(rd, canonical_f64(r));
        }
        Instr::FminD { rd, rs1, rs2 } => {
            let ab = cpu.read_f64_bits(rs1);
            let bb = cpu.read_f64_bits(rs2);
            if is_snan_f64(ab) || is_snan_f64(bb) { cpu.raise_fflags(FFLAG_NV); }
            cpu.write_f64_bits(rd, canonical_f64(f64_min(f64::from_bits(ab), f64::from_bits(bb))));
        }
        Instr::FmaxD { rd, rs1, rs2 } => {
            let ab = cpu.read_f64_bits(rs1);
            let bb = cpu.read_f64_bits(rs2);
            if is_snan_f64(ab) || is_snan_f64(bb) { cpu.raise_fflags(FFLAG_NV); }
            cpu.write_f64_bits(rd, canonical_f64(f64_max(f64::from_bits(ab), f64::from_bits(bb))));
        }
        Instr::FmaddD  { rd, rs1, rs2, rs3 } => f64_fma(cpu, rd, rs1, rs2, rs3, false, false),
        Instr::FmsubD  { rd, rs1, rs2, rs3 } => f64_fma(cpu, rd, rs1, rs2, rs3, false, true),
        Instr::FnmsubD { rd, rs1, rs2, rs3 } => f64_fma(cpu, rd, rs1, rs2, rs3, true, true),
        Instr::FnmaddD { rd, rs1, rs2, rs3 } => f64_fma(cpu, rd, rs1, rs2, rs3, true, false),

        // ---- D sign-injection
        Instr::FsgnjD  { rd, rs1, rs2 } => {
            let a = cpu.read_f64_bits(rs1);
            let b = cpu.read_f64_bits(rs2);
            cpu.write_f64_bits(rd, (a & 0x7fff_ffff_ffff_ffff) | (b & 0x8000_0000_0000_0000));
        }
        Instr::FsgnjnD { rd, rs1, rs2 } => {
            let a = cpu.read_f64_bits(rs1);
            let b = cpu.read_f64_bits(rs2);
            cpu.write_f64_bits(rd, (a & 0x7fff_ffff_ffff_ffff) | (!b & 0x8000_0000_0000_0000));
        }
        Instr::FsgnjxD { rd, rs1, rs2 } => {
            let a = cpu.read_f64_bits(rs1);
            let b = cpu.read_f64_bits(rs2);
            cpu.write_f64_bits(rd, a ^ (b & 0x8000_0000_0000_0000));
        }

        // ---- D moves
        Instr::FmvXD { rd, rs1 } => cpu.set_x(rd, cpu.read_f64_bits(rs1)),
        Instr::FmvDX { rd, rs1 } => cpu.write_f64_bits(rd, cpu.x(rs1)),

        // ---- D compare
        Instr::FeqD { rd, rs1, rs2 } => {
            let ab = cpu.read_f64_bits(rs1);
            let bb = cpu.read_f64_bits(rs2);
            if is_snan_f64(ab) || is_snan_f64(bb) { cpu.raise_fflags(FFLAG_NV); }
            cpu.set_x(rd, u64::from(f64::from_bits(ab) == f64::from_bits(bb)));
        }
        Instr::FltD { rd, rs1, rs2 } => {
            let a = f64::from_bits(cpu.read_f64_bits(rs1));
            let b = f64::from_bits(cpu.read_f64_bits(rs2));
            if a.is_nan() || b.is_nan() { cpu.raise_fflags(FFLAG_NV); }
            cpu.set_x(rd, u64::from(a < b));
        }
        Instr::FleD { rd, rs1, rs2 } => {
            let a = f64::from_bits(cpu.read_f64_bits(rs1));
            let b = f64::from_bits(cpu.read_f64_bits(rs2));
            if a.is_nan() || b.is_nan() { cpu.raise_fflags(FFLAG_NV); }
            cpu.set_x(rd, u64::from(a <= b));
        }

        Instr::FclassD { rd, rs1 } => {
            let bits = cpu.read_f64_bits(rs1);
            cpu.set_x(rd, fclass_f64(bits));
        }

        // ---- D conversions
        Instr::FcvtWD  { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v as f32, i32::MIN as f64, i32::MAX as f64)); cpu.set_x(rd, f64_to_w(v) as i64 as u64); }
        Instr::FcvtWuD { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v as f32, 0.0, u32::MAX as f64)); cpu.set_x(rd, f64_to_wu(v) as i32 as i64 as u64); }
        Instr::FcvtLD  { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v as f32, i64::MIN as f64, i64::MAX as f64)); cpu.set_x(rd, f64_to_l(v) as u64); }
        Instr::FcvtLuD { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v as f32, 0.0, u64::MAX as f64)); cpu.set_x(rd, f64_to_lu(v)); }
        Instr::FcvtDW  { rd, rs1 } => cpu.write_f64_bits(rd, (cpu.x(rs1) as i32 as f64).to_bits()),
        Instr::FcvtDWu { rd, rs1 } => cpu.write_f64_bits(rd, ((cpu.x(rs1) as u32) as f64).to_bits()),
        Instr::FcvtDL  { rd, rs1 } => cpu.write_f64_bits(rd, (cpu.x(rs1) as i64 as f64).to_bits()),
        Instr::FcvtDLu { rd, rs1 } => cpu.write_f64_bits(rd, (cpu.x(rs1) as f64).to_bits()),
        Instr::FcvtSD { rd, rs1 } => {
            let a_bits = cpu.read_f64_bits(rs1);
            let a = f64::from_bits(a_bits);
            if is_snan_f64(a_bits) { cpu.raise_fflags(FFLAG_NV); }
            let r = if a.is_nan() {
                0x7fc0_0000 // canonical qNaN-S
            } else {
                (a as f32).to_bits()
            };
            cpu.write_f32_bits(rd, r);
        }
        Instr::FcvtDS { rd, rs1 } => {
            let a_bits = cpu.read_f32_bits(rs1);
            let a = f32::from_bits(a_bits);
            if is_snan_f32(a_bits) { cpu.raise_fflags(FFLAG_NV); }
            let r = if a.is_nan() {
                0x7ff8_0000_0000_0000 // canonical qNaN-D
            } else {
                (a as f64).to_bits()
            };
            cpu.write_f64_bits(rd, r);
        }

        Instr::Ecall => return StepOutcome::Trapped(Trap::EnvCall { pc }),
        Instr::Ebreak => return StepOutcome::Trapped(Trap::Breakpoint { pc }),

        Instr::Illegal => {
            return StepOutcome::Trapped(Trap::IllegalInstruction { pc, raw });
        }
    }

    cpu.pc = next_pc;
    // Fused ops represent two original RISC-V instructions; count both.
    let inc = match instr {
        Instr::FusedAuipcAddi { .. }
        | Instr::FusedLuiAddi { .. }
        | Instr::FusedAuipcJalr { .. }
        | Instr::FusedZext32 { .. }
        | Instr::FusedSext32 { .. } => 2,
        _ => 1,
    };
    cpu.instret = cpu.instret.wrapping_add(inc);
    StepOutcome::Ok
}

// ---- FP helpers

// FCSR exception bit masks.
const FFLAG_NX: u32 = 0x01; // inexact
const FFLAG_UF: u32 = 0x02; // underflow
const FFLAG_OF: u32 = 0x04; // overflow
const FFLAG_DZ: u32 = 0x08; // divide by zero
const FFLAG_NV: u32 = 0x10; // invalid operation

/// RISC-V canonical quiet NaNs. Any FP arithmetic result that is NaN must be
/// emitted as the architectural canonical NaN, regardless of the host FPU's
/// NaN sign/payload (e.g. `Inf + (-Inf)` yields a host NaN whose bits differ
/// from `0x7fc00000`). The upstream `rv64uf/ud` fadd/fdiv/fsqrt vectors check
/// these bits exactly. Shared by all engines (the JIT routes FP through this
/// interpreter step).
const CANONICAL_NAN_F32: u32 = 0x7fc0_0000;
const CANONICAL_NAN_F64: u64 = 0x7ff8_0000_0000_0000;

#[inline]
fn canonical_f32(r: f32) -> u32 {
    if r.is_nan() { CANONICAL_NAN_F32 } else { r.to_bits() }
}

#[inline]
fn canonical_f64(r: f64) -> u64 {
    if r.is_nan() { CANONICAL_NAN_F64 } else { r.to_bits() }
}

#[inline]
fn is_snan_f32(bits: u32) -> bool {
    let exp = (bits >> 23) & 0xff;
    let mant = bits & 0x7fffff;
    exp == 0xff && mant != 0 && (mant & 0x400000) == 0
}
#[inline]
fn is_snan_f64(bits: u64) -> bool {
    let exp = (bits >> 52) & 0x7ff;
    let mant = bits & 0xfffffffffffff;
    exp == 0x7ff && mant != 0 && (mant & 0x8000000000000) == 0
}

/// Arithmetic op tag so we can mirror f32 ops in f64 for NX detection.
#[derive(Copy, Clone)]
enum FOp { Add, Sub, Mul, Div }

fn f32_arith(cpu: &mut Cpu64, rd: u8, rs1: u8, rs2: u8, op: FOp) {
    let a_bits = cpu.read_f32_bits(rs1);
    let b_bits = cpu.read_f32_bits(rs2);
    let a = f32::from_bits(a_bits);
    let b = f32::from_bits(b_bits);
    let r = match op {
        FOp::Add => a + b,
        FOp::Sub => a - b,
        FOp::Mul => a * b,
        FOp::Div => a / b,
    };
    let mut flags = 0u32;
    if is_snan_f32(a_bits) || is_snan_f32(b_bits) { flags |= FFLAG_NV; }
    if matches!(op, FOp::Div) && b == 0.0 && a != 0.0 && !a.is_nan() {
        flags |= FFLAG_DZ;
    }
    // Invalid operation: result is NaN but neither input was NaN.
    // (∞−∞, 0×∞, 0/0, ∞/∞ all hit this path.)
    if r.is_nan() && !a.is_nan() && !b.is_nan() {
        flags |= FFLAG_NV;
    }
    if !r.is_nan() && !a.is_nan() && !b.is_nan() {
        let a64 = a as f64;
        let b64 = b as f64;
        let exact = match op {
            FOp::Add => a64 + b64,
            FOp::Sub => a64 - b64,
            FOp::Mul => a64 * b64,
            FOp::Div => a64 / b64,
        };
        if (r as f64) != exact { flags |= FFLAG_NX; }
        if r.is_infinite() && exact.is_finite() {
            flags |= FFLAG_OF | FFLAG_NX;
        }
        if (r == 0.0 || r.is_subnormal()) && exact != 0.0 && (r as f64) != exact {
            flags |= FFLAG_UF | FFLAG_NX;
        }
    }
    cpu.raise_fflags(flags);
    cpu.write_f32_bits(rd, canonical_f32(r));
}

fn f64_arith(cpu: &mut Cpu64, rd: u8, rs1: u8, rs2: u8, op: FOp) {
    let a_bits = cpu.read_f64_bits(rs1);
    let b_bits = cpu.read_f64_bits(rs2);
    let a = f64::from_bits(a_bits);
    let b = f64::from_bits(b_bits);
    let r = match op {
        FOp::Add => a + b,
        FOp::Sub => a - b,
        FOp::Mul => a * b,
        FOp::Div => a / b,
    };
    let mut flags = 0u32;
    if is_snan_f64(a_bits) || is_snan_f64(b_bits) { flags |= FFLAG_NV; }
    if matches!(op, FOp::Div) && b == 0.0 && a != 0.0 && !a.is_nan() {
        flags |= FFLAG_DZ;
    }
    if r.is_nan() && !a.is_nan() && !b.is_nan() {
        flags |= FFLAG_NV;
    }
    if r.is_infinite() && a.is_finite() && b.is_finite() {
        flags |= FFLAG_OF | FFLAG_NX;
    }
    // NX detection via exact-error reconstruction. These tricks work
    // because the operations themselves are correctly rounded by IEEE 754.
    if !r.is_nan() && !r.is_infinite() && !a.is_nan() && !b.is_nan() {
        let err = match op {
            // 2-sum: pick the larger operand to compute the error term.
            FOp::Add => {
                if a.abs() >= b.abs() { (a - r) + b } else { (b - r) + a }
            }
            FOp::Sub => {
                // Same as add with b negated.
                let nb = -b;
                if a.abs() >= nb.abs() { (a - r) + nb } else { (nb - r) + a }
            }
            // r = a*b; error = fma(a, b, -r).
            FOp::Mul => libm::fma(a, b, -r),
            // r = a/b; residual = fma(-r, b, a). Nonzero => inexact.
            FOp::Div if b != 0.0 => libm::fma(-r, b, a),
            FOp::Div => 0.0,
        };
        if err != 0.0 { flags |= FFLAG_NX; }
    }
    cpu.raise_fflags(flags);
    cpu.write_f64_bits(rd, canonical_f64(r));
}


#[inline]
fn f32_fma(cpu: &mut Cpu64, rd: u8, rs1: u8, rs2: u8, rs3: u8, neg: bool, sub: bool) {
    let a_bits = cpu.read_f32_bits(rs1);
    let b_bits = cpu.read_f32_bits(rs2);
    let c_bits_raw = cpu.read_f32_bits(rs3);
    let a = f32::from_bits(a_bits);
    let b = f32::from_bits(b_bits);
    let mut c = f32::from_bits(c_bits_raw);
    if sub { c = -c; }
    let mut r = libm::fmaf(a, b, c);
    if neg { r = -r; }
    let mut flags = 0u32;
    if is_snan_f32(a_bits) || is_snan_f32(b_bits) || is_snan_f32(c_bits_raw) {
        flags |= FFLAG_NV;
    }
    // 0 × ∞ in the multiply step is invalid.
    if (a == 0.0 && b.is_infinite()) || (b == 0.0 && a.is_infinite()) {
        flags |= FFLAG_NV;
    }
    if !r.is_nan() && !a.is_nan() && !b.is_nan() && !c.is_nan() {
        let exact = libm::fma(a as f64, b as f64, c as f64);
        let exact = if neg { -exact } else { exact };
        if (r as f64) != exact { flags |= FFLAG_NX; }
    }
    cpu.raise_fflags(flags);
    cpu.write_f32_bits(rd, canonical_f32(r));
}

#[inline]
fn f64_fma(cpu: &mut Cpu64, rd: u8, rs1: u8, rs2: u8, rs3: u8, neg: bool, sub: bool) {
    let a_bits = cpu.read_f64_bits(rs1);
    let b_bits = cpu.read_f64_bits(rs2);
    let c_bits_raw = cpu.read_f64_bits(rs3);
    let a = f64::from_bits(a_bits);
    let b = f64::from_bits(b_bits);
    let mut c = f64::from_bits(c_bits_raw);
    if sub { c = -c; }
    let mut r = libm::fma(a, b, c);
    if neg { r = -r; }
    let mut flags = 0u32;
    if is_snan_f64(a_bits) || is_snan_f64(b_bits) || is_snan_f64(c_bits_raw) {
        flags |= FFLAG_NV;
    }
    if (a == 0.0 && b.is_infinite()) || (b == 0.0 && a.is_infinite()) {
        flags |= FFLAG_NV;
    }
    // NX detection: any rounding step that lost information.
    //   ab_lo  = the exact rounding error of (a * b)
    //   cnorm  = the exact rounding error of (ab_hi + c) via 2-sum
    // If either is non-zero, the FMA's exact mathematical result isn't
    // representable in f64, so NX must be set.
    if !r.is_nan() && !r.is_infinite() && !a.is_nan() && !b.is_nan() && !c.is_nan() {
        let ab_hi = a * b;
        let ab_lo = libm::fma(a, b, -ab_hi);
        let s = ab_hi + c;
        let cnorm = if ab_hi.abs() >= c.abs() { (ab_hi - s) + c } else { (c - s) + ab_hi };
        if cnorm != 0.0 || ab_lo != 0.0 {
            flags |= FFLAG_NX;
        }
    }
    cpu.raise_fflags(flags);
    cpu.write_f64_bits(rd, canonical_f64(r));
}

/// Spec semantics for FMIN.S/FMAX.S: if either is NaN, return the non-NaN
/// value; if both are NaN, return canonical NaN. -0 < +0 for ordering.
fn f32_min(a: f32, b: f32) -> f32 {
    if a.is_nan() && b.is_nan() { return f32::from_bits(0x7fc0_0000); }
    if a.is_nan() { return b; }
    if b.is_nan() { return a; }
    if a == 0.0 && b == 0.0 {
        // -0 less than +0
        if a.is_sign_negative() { a } else { b }
    } else if a < b { a } else { b }
}

fn f32_max(a: f32, b: f32) -> f32 {
    if a.is_nan() && b.is_nan() { return f32::from_bits(0x7fc0_0000); }
    if a.is_nan() { return b; }
    if b.is_nan() { return a; }
    if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() { a } else { b }
    } else if a > b { a } else { b }
}

fn f64_min(a: f64, b: f64) -> f64 {
    if a.is_nan() && b.is_nan() { return f64::from_bits(0x7ff8_0000_0000_0000); }
    if a.is_nan() { return b; }
    if b.is_nan() { return a; }
    if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() { a } else { b }
    } else if a < b { a } else { b }
}

fn f64_max(a: f64, b: f64) -> f64 {
    if a.is_nan() && b.is_nan() { return f64::from_bits(0x7ff8_0000_0000_0000); }
    if a.is_nan() { return b; }
    if b.is_nan() { return a; }
    if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() { a } else { b }
    } else if a > b { a } else { b }
}

/// FCLASS bitset per spec — classify by raw bits to distinguish sNaN/qNaN.
fn fclass_f32(bits: u32) -> u64 {
    let sign = (bits >> 31) & 1 == 1;
    let exp = (bits >> 23) & 0xff;
    let mant = bits & 0x7fffff;
    let bit = if exp == 0xff {
        if mant == 0 {
            if sign { 0 } else { 7 } // ±inf
        } else if (mant & 0x400000) == 0 { 8 } else { 9 } // sNaN : qNaN
    } else if exp == 0 {
        if mant == 0 {
            if sign { 3 } else { 4 } // ±0
        } else if sign { 2 } else { 5 }                  // ±subnormal
    } else if sign { 1 } else { 6 };                     // ±normal
    1u64 << bit
}

fn fclass_f64(bits: u64) -> u64 {
    let sign = (bits >> 63) & 1 == 1;
    let exp = (bits >> 52) & 0x7ff;
    let mant = bits & 0xfffffffffffff;
    let bit = if exp == 0x7ff {
        if mant == 0 {
            if sign { 0 } else { 7 }
        } else if (mant & 0x8000000000000) == 0 { 8 } else { 9 }
    } else if exp == 0 {
        if mant == 0 {
            if sign { 3 } else { 4 }
        } else if sign { 2 } else { 5 }
    } else if sign { 1 } else { 6 };
    1u64 << bit
}

/// Flags to raise for FCVT-to-int (RTZ): NV if NaN or the truncated value
/// falls outside the target type's range; else NX if there was a fractional
/// part being discarded.
fn fcvt_flags(v: f32, lo: f64, hi: f64) -> u32 {
    if v.is_nan() { return FFLAG_NV; }
    if v.is_infinite() { return FFLAG_NV; }
    let truncated = libm::truncf(v) as f64;
    if truncated < lo || truncated > hi { return FFLAG_NV; }
    if v != libm::truncf(v) { FFLAG_NX } else { 0 }
}

// ---- FCVT helpers. Clamp out-of-range values to the signed/unsigned
// extrema per spec; NaN converts to the all-1s pattern (+max for unsigned,
// 2^(N-1)-1 for signed).
fn f32_to_w(v: f32) -> i32 {
    if v.is_nan() { return i32::MAX; }
    if v >= i32::MAX as f32 { return i32::MAX; }
    if v < i32::MIN as f32 { return i32::MIN; }
    v as i32
}
fn f32_to_wu(v: f32) -> u32 {
    if v.is_nan() { return u32::MAX; }
    if v <= 0.0 { return 0; }
    if v >= u32::MAX as f32 { return u32::MAX; }
    v as u32
}
fn f32_to_l(v: f32) -> i64 {
    if v.is_nan() { return i64::MAX; }
    if v >= i64::MAX as f32 { return i64::MAX; }
    if v < i64::MIN as f32 { return i64::MIN; }
    v as i64
}
fn f32_to_lu(v: f32) -> u64 {
    if v.is_nan() { return u64::MAX; }
    if v <= 0.0 { return 0; }
    if v >= u64::MAX as f32 { return u64::MAX; }
    v as u64
}
fn f64_to_w(v: f64) -> i32 {
    if v.is_nan() { return i32::MAX; }
    if v >= i32::MAX as f64 { return i32::MAX; }
    if v < i32::MIN as f64 { return i32::MIN; }
    v as i32
}
fn f64_to_wu(v: f64) -> u32 {
    if v.is_nan() { return u32::MAX; }
    if v <= 0.0 { return 0; }
    if v >= u32::MAX as f64 { return u32::MAX; }
    v as u32
}
fn f64_to_l(v: f64) -> i64 {
    if v.is_nan() { return i64::MAX; }
    if v >= i64::MAX as f64 { return i64::MAX; }
    if v < i64::MIN as f64 { return i64::MIN; }
    v as i64
}
fn f64_to_lu(v: f64) -> u64 {
    if v.is_nan() { return u64::MAX; }
    if v <= 0.0 { return 0; }
    if v >= u64::MAX as f64 { return u64::MAX; }
    v as u64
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
