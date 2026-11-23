//! Reference interpreter for RV64GC user-mode code.
//!
//! Each call to [`step`], [`step_fast`], or [`step_with_instr`] executes at
//! most one instruction (or one fused pair). Run loops, limits, and syscall
//! dispatch belong to the caller, such as `risky-runtime`, so tests, fuzzers,
//! and differential harnesses can drive the same interpreter directly. See
//! [`Instr`] for per-instruction semantics and implementation-defined
//! behavior.

use crate::cpu::{Cpu64, Reservation};
use crate::decode::{Instr, decode};
use crate::mem::{GuestMemory, MemFault};
use crate::predecode::Predecoded;
use crate::rvc::decompress;
use crate::trap::Trap;

/// Result of one interpreter step.
#[derive(Clone, Debug)]
pub enum StepOutcome {
    /// The instruction completed: [`Cpu64::pc`] holds the address of the next
    /// instruction and [`Cpu64::instret`] has been incremented.
    Ok,
    /// The instruction trapped. [`Cpu64::pc`] and [`Cpu64::instret`] are
    /// unchanged.
    Trapped(Trap),
}

/// Execute the instruction at `cpu.pc` from its slot in `pre`, or fall back to
/// [`step`] if `pre` has no slot there.
///
/// Executing a slot does not fetch from `mem`: execute permission is not
/// checked, and writes to guest memory made after `pre` was built are not
/// seen. The fallback to [`step`] happens when `cpu.pc` is outside every
/// region, odd, or at a [`Slot::MID`](crate::Slot::MID) parcel (see
/// [`Predecoded::slot`]). Otherwise the result and side effects are those of
/// [`step`]; a fused slot advances `pc` by 8 and `instret` by 2.
///
/// # Examples
///
/// ```
/// use risky_core::{Cpu64, Predecoded, PredecodedRegion, StepOutcome, step_fast};
/// use risky_memory::{ContigArena, Perm};
///
/// let code: Vec<u8> = [
///     0x1234_50b7u32, // lui  x1, 0x12345
///     0x6780_8093,    // addi x1, x1, 0x678
/// ]
/// .iter()
/// .flat_map(|w| w.to_le_bytes())
/// .collect();
///
/// let mut mem = ContigArena::new(0, 0x10000);
/// mem.map(0x1000, 0x1000, Perm::RX).unwrap();
/// mem.write_bytes_unchecked(0x1000, &code).unwrap();
///
/// let mut pre = Predecoded::new();
/// pre.push_region(PredecodedRegion::from_bytes(0x1000, &code));
///
/// let mut cpu = Cpu64::new();
/// cpu.pc = 0x1000;
/// // The LUI + ADDI pair was fused, so one step executes both.
/// assert!(matches!(step_fast(&mut cpu, &mut mem, &pre), StepOutcome::Ok));
/// assert_eq!(cpu.x(1), 0x1234_5678);
/// assert_eq!((cpu.pc, cpu.instret), (0x1008, 2));
/// ```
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

/// Execute `instr` as the instruction at address `pc`, which is normally
/// `cpu.pc`.
///
/// `length` is the instruction's size in bytes: 2 or 4 for a decoded
/// instruction, 8 for a fused variant. The fall-through address is
/// `pc + length`, and `JAL`, `JALR`, and [`Instr::FusedAuipcJalr`] write that
/// address as the link value.
///
/// On success, sets `cpu.pc` to the next instruction's address and adds 1 to
/// `cpu.instret` (2 for a fused variant, regardless of `length`). On a trap,
/// `cpu.pc` and `cpu.instret` are unchanged.
///
/// Memory is not read to fetch `instr`. The one exception is
/// [`Instr::Illegal`]: to report the same [`Trap::IllegalInstruction`] value
/// as [`step`], this function reads the encoding at `pc` from `mem` (with
/// [`GuestMemory::fetch_u16`] and, for a 32-bit instruction,
/// [`GuestMemory::fetch_u32`]). If that fetch fails, `raw` is 0.
#[inline]
pub fn step_with_instr<M: GuestMemory>(
    cpu: &mut Cpu64,
    mem: &mut M,
    pc: u64,
    instr: Instr,
    length: u64,
) -> StepOutcome {
    if matches!(instr, Instr::Illegal) {
        // Callers such as the predecoded engines no longer hold the raw
        // bytes; read them back so the trap matches what `step` reports.
        let raw = illegal_encoding(mem, pc);
        return StepOutcome::Trapped(Trap::IllegalInstruction { pc, raw });
    }
    execute(cpu, mem, pc, 0, instr, length)
}

/// Encoding reported as `raw` in [`Trap::IllegalInstruction`] for the
/// instruction at `pc`: the 16-bit halfword zero-extended if its low two bits are not
/// `0b11`, otherwise the 32-bit word, or 0 if the fetch fails.
fn illegal_encoding<M: GuestMemory>(mem: &M, pc: u64) -> u32 {
    match mem.fetch_u16(pc) {
        Ok(lo) if (lo & 0b11) != 0b11 => u32::from(lo),
        Ok(_) => mem.fetch_u32(pc).unwrap_or(0),
        Err(_) => 0,
    }
}

/// Fetch, decode, and execute the instruction at `cpu.pc`.
///
/// Fetches a 16-bit parcel with [`GuestMemory::fetch_u16`]. If its low two
/// bits are not `0b11`, it is a compressed instruction: it is expanded with
/// [`decompress`] and executed with a length of 2. Otherwise the 32-bit word is
/// fetched with [`GuestMemory::fetch_u32`] and executed with a length of 4.
///
/// Returns [`StepOutcome::Ok`] if the instruction completed, with `cpu.pc` at
/// the next instruction and `cpu.instret` incremented. Returns
/// [`StepOutcome::Trapped`] otherwise, with `cpu.pc` and `cpu.instret`
/// unchanged; every fetch failure, including a misaligned `pc`, is reported as
/// [`Trap::InstructionFault`]. See [`Instr`] for the semantics of each
/// instruction and the traps it can raise.
///
/// # Examples
///
/// ```
/// use risky_core::{Cpu64, StepOutcome, Trap, step};
/// use risky_memory::{ContigArena, Perm};
///
/// let program: Vec<u8> = [
///     0x02a0_0093u32, // addi x1, x0, 42
///     0x0000_0073,    // ecall
/// ]
/// .iter()
/// .flat_map(|w| w.to_le_bytes())
/// .collect();
///
/// let mut mem = ContigArena::new(0, 0x10000);
/// mem.map(0x1000, 0x1000, Perm::RX).unwrap();
/// mem.write_bytes_unchecked(0x1000, &program).unwrap();
///
/// let mut cpu = Cpu64::new();
/// cpu.pc = 0x1000;
/// assert!(matches!(step(&mut cpu, &mut mem), StepOutcome::Ok));
/// assert_eq!(cpu.x(1), 42);
/// assert_eq!(cpu.pc, 0x1004);
///
/// // ECALL traps without advancing `pc`; the caller services it.
/// assert!(matches!(
///     step(&mut cpu, &mut mem),
///     StepOutcome::Trapped(Trap::EnvCall { pc: 0x1004 })
/// ));
/// assert_eq!((cpu.pc, cpu.instret), (0x1004, 1));
/// ```
pub fn step<M: GuestMemory>(cpu: &mut Cpu64, mem: &mut M) -> StepOutcome {
    let pc = cpu.pc;
    let Ok(lo) = mem.fetch_u16(pc) else {
        return StepOutcome::Trapped(Trap::InstructionFault { pc });
    };
    if (lo & 0b11) != 0b11 {
        // Compressed: decompress to canonical 32-bit form, execute, +2.
        // `raw` is only reported for an illegal instruction, where it is
        // the original halfword rather than the (zero) expansion.
        let instr = decode(decompress(lo));
        execute(cpu, mem, pc, u32::from(lo), instr, 2)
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
            cpu.set_x(rd, a.checked_div(b).unwrap_or(u64::MAX));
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
            let v = a.checked_div(b).unwrap_or(u32::MAX) as i32 as i64 as u64;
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
            cpu.set_reservation(Reservation { addr, size: 4 });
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
            cpu.set_reservation(Reservation { addr, size: 8 });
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
            cpu.clear_reservation();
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
            cpu.clear_reservation();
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

        // ---- Privileged: stubs. MRET/SRET jump to mepc/sepc; WFI is a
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

        // ---- macro-op fusions (length = 8 → next_pc skips the pair)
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
        // The `rm` field in funct3 is ignored — only round-to-nearest-even
        // is honored. FCSR exception flags (NV, DZ, OF, UF, NX) are
        // best-effort.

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
        Instr::FcvtWS  { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(f64::from(v), FCVT_W_RANGE)); cpu.set_x(rd, f32_to_w(v) as i64 as u64); }
        Instr::FcvtWuS { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(f64::from(v), FCVT_WU_RANGE)); cpu.set_x(rd, f32_to_wu(v) as i32 as i64 as u64); }
        Instr::FcvtLS  { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(f64::from(v), FCVT_L_RANGE)); cpu.set_x(rd, f32_to_l(v) as u64); }
        Instr::FcvtLuS { rd, rs1 } => { let v = f32::from_bits(cpu.read_f32_bits(rs1)); cpu.raise_fflags(fcvt_flags(f64::from(v), FCVT_LU_RANGE)); cpu.set_x(rd, f32_to_lu(v)); }
        // int -> float rounds to nearest-even (Rust `as`); NX when the
        // integer is not exactly representable. Converting the rounded
        // float back to i128 is exact, so a mismatch means inexact.
        Instr::FcvtSW  { rd, rs1 } => { let v = i128::from(cpu.x(rs1) as i32); let f = v as f32; cpu.raise_fflags(int_cvt_nx(f as i128, v)); cpu.write_f32_bits(rd, f.to_bits()); }
        Instr::FcvtSWu { rd, rs1 } => { let v = i128::from(cpu.x(rs1) as u32); let f = v as f32; cpu.raise_fflags(int_cvt_nx(f as i128, v)); cpu.write_f32_bits(rd, f.to_bits()); }
        Instr::FcvtSL  { rd, rs1 } => { let v = i128::from(cpu.x(rs1) as i64); let f = v as f32; cpu.raise_fflags(int_cvt_nx(f as i128, v)); cpu.write_f32_bits(rd, f.to_bits()); }
        Instr::FcvtSLu { rd, rs1 } => { let v = i128::from(cpu.x(rs1)); let f = v as f32; cpu.raise_fflags(int_cvt_nx(f as i128, v)); cpu.write_f32_bits(rd, f.to_bits()); }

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
        Instr::FcvtWD  { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, FCVT_W_RANGE)); cpu.set_x(rd, f64_to_w(v) as i64 as u64); }
        Instr::FcvtWuD { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, FCVT_WU_RANGE)); cpu.set_x(rd, f64_to_wu(v) as i32 as i64 as u64); }
        Instr::FcvtLD  { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, FCVT_L_RANGE)); cpu.set_x(rd, f64_to_l(v) as u64); }
        Instr::FcvtLuD { rd, rs1 } => { let v = f64::from_bits(cpu.read_f64_bits(rs1)); cpu.raise_fflags(fcvt_flags(v, FCVT_LU_RANGE)); cpu.set_x(rd, f64_to_lu(v)); }
        // 32-bit integers are always exact in f64; 64-bit ones may round.
        Instr::FcvtDW  { rd, rs1 } => cpu.write_f64_bits(rd, (cpu.x(rs1) as i32 as f64).to_bits()),
        Instr::FcvtDWu { rd, rs1 } => cpu.write_f64_bits(rd, ((cpu.x(rs1) as u32) as f64).to_bits()),
        Instr::FcvtDL  { rd, rs1 } => { let v = i128::from(cpu.x(rs1) as i64); let f = v as f64; cpu.raise_fflags(int_cvt_nx(f as i128, v)); cpu.write_f64_bits(rd, f.to_bits()); }
        Instr::FcvtDLu { rd, rs1 } => { let v = i128::from(cpu.x(rs1)); let f = v as f64; cpu.raise_fflags(int_cvt_nx(f as i128, v)); cpu.write_f64_bits(rd, f.to_bits()); }
        Instr::FcvtSD { rd, rs1 } => {
            let a_bits = cpu.read_f64_bits(rs1);
            let a = f64::from_bits(a_bits);
            let (r, flags) = if a.is_nan() {
                // canonical qNaN-S; NV only for a signaling input
                (CANONICAL_NAN_F32, if is_snan_f64(a_bits) { FFLAG_NV } else { 0 })
            } else {
                let r = a as f32; // round to nearest-even
                (r.to_bits(), f64_to_f32_flags(a, r))
            };
            cpu.raise_fflags(flags);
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
    // Divide by zero: finite non-zero dividend, zero divisor (∞ / 0 is exact).
    if matches!(op, FOp::Div) && b == 0.0 && a != 0.0 && a.is_finite() {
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
    // Divide by zero: finite non-zero dividend, zero divisor (∞ / 0 is exact).
    if matches!(op, FOp::Div) && b == 0.0 && a != 0.0 && a.is_finite() {
        flags |= FFLAG_DZ;
    }
    if r.is_nan() && !a.is_nan() && !b.is_nan() {
        flags |= FFLAG_NV;
    }
    // Overflow: finite operands, infinite result. A finite non-zero value
    // divided by zero is exactly infinite (DZ above), not an overflow.
    if r.is_infinite() && a.is_finite() && b.is_finite() && !(matches!(op, FOp::Div) && b == 0.0) {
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
    // FNMADD is -(a*b) - c and FNMSUB is -(a*b) + c. Negating the
    // operands, not the rounded result, gives the right sign for an exact
    // zero result.
    let a = f32::from_bits(a_bits);
    let a = if neg { -a } else { a };
    let b = f32::from_bits(b_bits);
    let c = f32::from_bits(c_bits_raw);
    let c = if sub != neg { -c } else { c };
    let r = libm::fmaf(a, b, c);
    let mut flags = 0u32;
    if is_snan_f32(a_bits) || is_snan_f32(b_bits) || is_snan_f32(c_bits_raw) {
        flags |= FFLAG_NV;
    }
    // 0 × ∞ in the multiply step is invalid, even when the addend is a
    // quiet NaN.
    if (a == 0.0 && b.is_infinite()) || (b == 0.0 && a.is_infinite()) {
        flags |= FFLAG_NV;
    }
    // A NaN result from non-NaN operands is an invalid operation: 0 × ∞
    // (above) or ∞ − ∞ in the addition step.
    if r.is_nan() && !a.is_nan() && !b.is_nan() && !c.is_nan() {
        flags |= FFLAG_NV;
    }
    if !r.is_nan() && !a.is_nan() && !b.is_nan() && !c.is_nan() {
        let exact = libm::fma(a as f64, b as f64, c as f64);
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
    // See `f32_fma`: negate the operands so an exact zero gets its sign
    // from -(a*b) +/- c.
    let a = f64::from_bits(a_bits);
    let a = if neg { -a } else { a };
    let b = f64::from_bits(b_bits);
    let c = f64::from_bits(c_bits_raw);
    let c = if sub != neg { -c } else { c };
    let r = libm::fma(a, b, c);
    let mut flags = 0u32;
    if is_snan_f64(a_bits) || is_snan_f64(b_bits) || is_snan_f64(c_bits_raw) {
        flags |= FFLAG_NV;
    }
    if (a == 0.0 && b.is_infinite()) || (b == 0.0 && a.is_infinite()) {
        flags |= FFLAG_NV;
    }
    // ∞ − ∞ in the addition step.
    if r.is_nan() && !a.is_nan() && !b.is_nan() && !c.is_nan() {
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

/// Representable range `[lo, hi)` of each FCVT-to-int target type. Every
/// bound is a power of two (or zero), so it is exact in f64; the upper bound
/// is exclusive because `MAX + 1` is the exact value, whereas `MAX as f64`
/// rounds up to it for the 64-bit types.
const FCVT_W_RANGE: (f64, f64) = (-2147483648.0, 2147483648.0);
const FCVT_WU_RANGE: (f64, f64) = (0.0, 4294967296.0);
const FCVT_L_RANGE: (f64, f64) = (-9223372036854775808.0, 9223372036854775808.0);
const FCVT_LU_RANGE: (f64, f64) = (0.0, 18446744073709551616.0);

/// Flags to raise for FCVT-to-int (RTZ): NV if `v` is NaN or infinite or
/// its truncation falls outside `range`; else NX if a fractional part is
/// discarded. `v` is the exact source value (f32 sources widen exactly).
fn fcvt_flags(v: f64, range: (f64, f64)) -> u32 {
    if v.is_nan() || v.is_infinite() { return FFLAG_NV; }
    let truncated = libm::trunc(v);
    if truncated < range.0 || truncated >= range.1 { return FFLAG_NV; }
    if v != truncated { FFLAG_NX } else { 0 }
}

/// NX for an int -> float conversion: `rounded` is the converted float cast
/// back to an integer (exact), `exact` the source integer.
#[inline]
fn int_cvt_nx(rounded: i128, exact: i128) -> u32 {
    if rounded == exact { 0 } else { FFLAG_NX }
}

/// Flags for FCVT.S.D of a non-NaN `a` already rounded to `r`
/// (nearest-even). NX when inexact; OF (with NX) when a finite input rounds
/// to infinity; UF (with NX) when the result is tiny and inexact, with
/// tininess detected after rounding as RISC-V specifies.
fn f64_to_f32_flags(a: f64, r: f32) -> u32 {
    if a.is_infinite() || f64::from(r) == a {
        return 0;
    }
    if r.is_infinite() {
        return FFLAG_OF | FFLAG_NX;
    }
    // Tiny after rounding: `a` rounded to 24 significant bits with an
    // unbounded exponent lies below the smallest normal f32 (2^-126).
    // Scaling by 2^64 is exact in f64 and moves values near 2^-126 into the
    // f32 normal range, so the f32 cast rounds to 24 bits there.
    const SCALE: f64 = 18446744073709551616.0; // 2^64
    let m = a.abs();
    let tiny = m < f64::from(f32::MIN_POSITIVE)
        && ((m * SCALE) as f32) < f32::MIN_POSITIVE * (SCALE as f32);
    if tiny { FFLAG_UF | FFLAG_NX } else { FFLAG_NX }
}

// ---- FCVT helpers. Truncate toward zero and clamp out-of-range values to
// the target type's extrema per spec; NaN converts to the maximum value
// (2^N-1 for unsigned, 2^(N-1)-1 for signed).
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
