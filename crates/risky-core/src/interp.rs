//! Reference interpreter for RV64GC user-mode code.
//!
//! Each call to [`step`], [`step_fast`], or [`step_with_instr`] executes at
//! most one instruction (or one fused pair). Run loops, limits, and syscall
//! dispatch belong to the caller, such as `risky-runtime`, so tests, fuzzers,
//! and differential harnesses can drive the same interpreter directly. See
//! [`Instr`] for per-instruction semantics and implementation-defined
//! behavior.

use crate::cpu::{Cpu64, Reservation};
use crate::fp;
use crate::decode::{Instr, decode};
use crate::mem::{GuestMemory, MemFault};
use crate::predecode::Predecoded;
use crate::rvc::decompress;
use crate::trap::Trap;
use rustc_apfloat::Round;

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
    // The rounding mode an instruction's `rm` field selects. The dynamic
    // mode (7) reads `frm`, and an `frm` of 5, 6, or 7 makes the instruction
    // illegal.
    macro_rules! round {
        ($rm:expr) => {{
            let rm = if $rm == 7 { (cpu.fcsr >> 5) & 0x7 } else { u32::from($rm) };
            match fp::rounding(rm) {
                Some(r) => r,
                None => {
                    let raw = if raw != 0 { raw } else { illegal_encoding(mem, pc) };
                    return StepOutcome::Trapped(Trap::IllegalInstruction { pc, raw });
                }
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
        // Operations that round use the software implementation in `fp`,
        // so results and flags do not depend on the host FPU. Sign
        // injection, moves, comparisons, min/max, and classification are
        // exact and work on the bits directly.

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
        Instr::FaddS { rd, rs1, rs2, rm } => { let r = round!(rm); f32_op(cpu, fp::Op::Add, rd, rs1, rs2, r) }
        Instr::FsubS { rd, rs1, rs2, rm } => { let r = round!(rm); f32_op(cpu, fp::Op::Sub, rd, rs1, rs2, r) }
        Instr::FmulS { rd, rs1, rs2, rm } => { let r = round!(rm); f32_op(cpu, fp::Op::Mul, rd, rs1, rs2, r) }
        Instr::FdivS { rd, rs1, rs2, rm } => { let r = round!(rm); f32_op(cpu, fp::Op::Div, rd, rs1, rs2, r) }
        Instr::FsqrtS { rd, rs1, rm } => {
            let r = round!(rm);
            let (bits, f) = fp::sqrt::<fp::F32>(u128::from(cpu.read_f32_bits(rs1)), r);
            cpu.raise_fflags(f);
            cpu.write_f32_bits(rd, bits as u32);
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

        // ---- F FMA: ±(a * b) ± c, rounded once.
        Instr::FmaddS { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f32_fma(cpu, rd, rs1, rs2, rs3, false, false, r) }
        Instr::FmsubS { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f32_fma(cpu, rd, rs1, rs2, rs3, false, true, r) }
        Instr::FnmsubS { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f32_fma(cpu, rd, rs1, rs2, rs3, true, false, r) }
        Instr::FnmaddS { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f32_fma(cpu, rd, rs1, rs2, rs3, true, true, r) }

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

        // ---- F conversions
        Instr::FcvtWS  { rd, rs1, rm } => { let r = round!(rm); f32_to_int(cpu, rd, rs1, true, 32, r) }
        Instr::FcvtWuS { rd, rs1, rm } => { let r = round!(rm); f32_to_int(cpu, rd, rs1, false, 32, r) }
        Instr::FcvtLS  { rd, rs1, rm } => { let r = round!(rm); f32_to_int(cpu, rd, rs1, true, 64, r) }
        Instr::FcvtLuS { rd, rs1, rm } => { let r = round!(rm); f32_to_int(cpu, rd, rs1, false, 64, r) }
        Instr::FcvtSW  { rd, rs1, rm } => { let r = round!(rm); int_to_f32(cpu, rd, i128::from(cpu.x(rs1) as i32), r) }
        Instr::FcvtSWu { rd, rs1, rm } => { let r = round!(rm); int_to_f32(cpu, rd, i128::from(cpu.x(rs1) as u32), r) }
        Instr::FcvtSL  { rd, rs1, rm } => { let r = round!(rm); int_to_f32(cpu, rd, i128::from(cpu.x(rs1) as i64), r) }
        Instr::FcvtSLu { rd, rs1, rm } => { let r = round!(rm); int_to_f32(cpu, rd, i128::from(cpu.x(rs1)), r) }

        // ---- D arithmetic
        Instr::FaddD { rd, rs1, rs2, rm } => { let r = round!(rm); f64_op(cpu, fp::Op::Add, rd, rs1, rs2, r) }
        Instr::FsubD { rd, rs1, rs2, rm } => { let r = round!(rm); f64_op(cpu, fp::Op::Sub, rd, rs1, rs2, r) }
        Instr::FmulD { rd, rs1, rs2, rm } => { let r = round!(rm); f64_op(cpu, fp::Op::Mul, rd, rs1, rs2, r) }
        Instr::FdivD { rd, rs1, rs2, rm } => { let r = round!(rm); f64_op(cpu, fp::Op::Div, rd, rs1, rs2, r) }
        Instr::FsqrtD { rd, rs1, rm } => {
            let r = round!(rm);
            let (bits, f) = fp::sqrt::<fp::F64>(u128::from(cpu.read_f64_bits(rs1)), r);
            cpu.raise_fflags(f);
            cpu.write_f64_bits(rd, bits as u64);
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
        Instr::FmaddD { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f64_fma(cpu, rd, rs1, rs2, rs3, false, false, r) }
        Instr::FmsubD { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f64_fma(cpu, rd, rs1, rs2, rs3, false, true, r) }
        Instr::FnmsubD { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f64_fma(cpu, rd, rs1, rs2, rs3, true, false, r) }
        Instr::FnmaddD { rd, rs1, rs2, rs3, rm } => { let r = round!(rm); f64_fma(cpu, rd, rs1, rs2, rs3, true, true, r) }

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
        Instr::FcvtWD  { rd, rs1, rm } => { let r = round!(rm); f64_to_int(cpu, rd, rs1, true, 32, r) }
        Instr::FcvtWuD { rd, rs1, rm } => { let r = round!(rm); f64_to_int(cpu, rd, rs1, false, 32, r) }
        Instr::FcvtLD  { rd, rs1, rm } => { let r = round!(rm); f64_to_int(cpu, rd, rs1, true, 64, r) }
        Instr::FcvtLuD { rd, rs1, rm } => { let r = round!(rm); f64_to_int(cpu, rd, rs1, false, 64, r) }
        // 32-bit integers convert exactly, but `rm` is still validated.
        Instr::FcvtDW  { rd, rs1, rm } => { let r = round!(rm); int_to_f64(cpu, rd, i128::from(cpu.x(rs1) as i32), r) }
        Instr::FcvtDWu { rd, rs1, rm } => { let r = round!(rm); int_to_f64(cpu, rd, i128::from(cpu.x(rs1) as u32), r) }
        Instr::FcvtDL  { rd, rs1, rm } => { let r = round!(rm); int_to_f64(cpu, rd, i128::from(cpu.x(rs1) as i64), r) }
        Instr::FcvtDLu { rd, rs1, rm } => { let r = round!(rm); int_to_f64(cpu, rd, i128::from(cpu.x(rs1)), r) }
        Instr::FcvtSD { rd, rs1, rm } => {
            let r = round!(rm);
            let (bits, f) = fp::f64_to_f32(cpu.read_f64_bits(rs1), r);
            cpu.raise_fflags(f);
            cpu.write_f32_bits(rd, bits);
        }
        Instr::FcvtDS { rd, rs1, rm } => {
            // Widening is exact, but `rm` is still validated.
            let _ = round!(rm);
            let (bits, f) = fp::f32_to_f64(cpu.read_f32_bits(rs1));
            cpu.raise_fflags(f);
            cpu.write_f64_bits(rd, bits);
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

const FFLAG_NV: u32 = fp::NV;
use fp::{CANONICAL_NAN_F32, CANONICAL_NAN_F64};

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

/// Two-operand `op` on `rs1` and `rs2` in single precision, written to `rd`.
#[inline]
fn f32_op(cpu: &mut Cpu64, op: fp::Op, rd: u8, rs1: u8, rs2: u8, r: Round) {
    let a = u128::from(cpu.read_f32_bits(rs1));
    let b = u128::from(cpu.read_f32_bits(rs2));
    let (bits, f) = fp::arith::<fp::F32>(op, a, b, 0, r);
    cpu.raise_fflags(f);
    cpu.write_f32_bits(rd, bits as u32);
}

/// Two-operand `op` on `rs1` and `rs2` in double precision, written to `rd`.
#[inline]
fn f64_op(cpu: &mut Cpu64, op: fp::Op, rd: u8, rs1: u8, rs2: u8, r: Round) {
    let a = u128::from(cpu.read_f64_bits(rs1));
    let b = u128::from(cpu.read_f64_bits(rs2));
    let (bits, f) = fp::arith::<fp::F64>(op, a, b, 0, r);
    cpu.raise_fflags(f);
    cpu.write_f64_bits(rd, bits as u64);
}

/// Single-precision FMA: `(±a) * b + (±c)`, with `neg_ab` negating the
/// product (FNMSUB, FNMADD) and `neg_c` the addend (FMSUB, FNMADD).
/// Negating the operands rather than the rounded result gives an exact zero
/// result the sign the spec requires.
#[inline]
#[allow(clippy::too_many_arguments)]
fn f32_fma(cpu: &mut Cpu64, rd: u8, rs1: u8, rs2: u8, rs3: u8, neg_ab: bool, neg_c: bool, r: Round) {
    let a = cpu.read_f32_bits(rs1) ^ if neg_ab { 0x8000_0000 } else { 0 };
    let b = cpu.read_f32_bits(rs2);
    let c = cpu.read_f32_bits(rs3) ^ if neg_c { 0x8000_0000 } else { 0 };
    let (bits, f) = fp::arith::<fp::F32>(fp::Op::MulAdd, a.into(), b.into(), c.into(), r);
    cpu.raise_fflags(f);
    cpu.write_f32_bits(rd, bits as u32);
}

/// Double-precision FMA; see [`f32_fma`].
#[inline]
#[allow(clippy::too_many_arguments)]
fn f64_fma(cpu: &mut Cpu64, rd: u8, rs1: u8, rs2: u8, rs3: u8, neg_ab: bool, neg_c: bool, r: Round) {
    let a = cpu.read_f64_bits(rs1) ^ if neg_ab { 1 << 63 } else { 0 };
    let b = cpu.read_f64_bits(rs2);
    let c = cpu.read_f64_bits(rs3) ^ if neg_c { 1 << 63 } else { 0 };
    let (bits, f) = fp::arith::<fp::F64>(fp::Op::MulAdd, a.into(), b.into(), c.into(), r);
    cpu.raise_fflags(f);
    cpu.write_f64_bits(rd, bits as u64);
}

#[inline]
fn f32_to_int(cpu: &mut Cpu64, rd: u8, rs1: u8, signed: bool, width: usize, r: Round) {
    let (v, f) = fp::to_int::<fp::F32>(u128::from(cpu.read_f32_bits(rs1)), signed, width, r);
    cpu.raise_fflags(f);
    cpu.set_x(rd, v);
}

#[inline]
fn f64_to_int(cpu: &mut Cpu64, rd: u8, rs1: u8, signed: bool, width: usize, r: Round) {
    let (v, f) = fp::to_int::<fp::F64>(u128::from(cpu.read_f64_bits(rs1)), signed, width, r);
    cpu.raise_fflags(f);
    cpu.set_x(rd, v);
}

#[inline]
fn int_to_f32(cpu: &mut Cpu64, rd: u8, v: i128, r: Round) {
    let (bits, f) = fp::from_int::<fp::F32>(v, r);
    cpu.raise_fflags(f);
    cpu.write_f32_bits(rd, bits as u32);
}

#[inline]
fn int_to_f64(cpu: &mut Cpu64, rd: u8, v: i128, r: Round) {
    let (bits, f) = fp::from_int::<fp::F64>(v, r);
    cpu.raise_fflags(f);
    cpu.write_f64_bits(rd, bits as u64);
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
