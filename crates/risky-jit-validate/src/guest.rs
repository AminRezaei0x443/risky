//! RISC-V semantics of a guest basic block, over [`Bv`].
//!
//! Covers the instructions the JIT's IR path accepts in a block body
//! (RV64I integer arithmetic, M, loads, stores, and the fused constant
//! forms) and the terminators it accepts (conditional branches, `jal`,
//! fused `auipc`+`jalr`, and `jalr`). The semantics follow the RISC-V
//! specification; the tests compare them with Risky's reference
//! interpreter on random inputs.

use crate::bv::Bv;
use risky_core::Instr;

/// A memory access, for comparing fault behavior.
#[derive(Clone, Debug)]
pub struct Access<V> {
    /// Guest PC of the instruction.
    pub pc: u64,
    /// A store (`true`) or a load.
    pub store: bool,
    /// Width in bytes.
    pub bytes: u32,
    /// Effective address.
    pub addr: V,
}

/// Machine state: integer registers (`x0` is always zero) and memory.
pub struct State<B: Bv> {
    pub x: Vec<B::V>,
    pub mem: B::M,
}

impl<B: Bv> Clone for State<B> {
    fn clone(&self) -> Self {
        Self { x: self.x.clone(), mem: self.mem.clone() }
    }
}

/// The effect of a block.
pub struct Outcome<B: Bv> {
    pub state: State<B>,
    /// Address of the next instruction.
    pub next_pc: B::V,
    /// Memory accesses in program order.
    pub accesses: Vec<Access<B::V>>,
}

/// An instruction the semantics do not cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported(pub Instr);

fn read<B: Bv>(b: &mut B, s: &State<B>, r: u8) -> B::V {
    if r == 0 { b.konst(0) } else { s.x[r as usize].clone() }
}

fn write<B: Bv>(s: &mut State<B>, r: u8, v: B::V) {
    if r != 0 {
        s.x[r as usize] = v;
    }
}

/// `bvsdiv` with RISC-V's result for a zero divisor (-1). `MIN / -1`
/// already wraps to `MIN`.
pub fn div<B: Bv>(b: &mut B, x: &B::V, y: &B::V) -> B::V {
    let zero = b.konst(0);
    let is_zero = b.eq(y, &zero);
    let ones = b.konst(u64::MAX);
    let q = b.sdiv(x, y);
    b.ite(&is_zero, &ones, &q)
}

/// A shift amount: the low `bits` bits of `v`.
fn shamt<B: Bv>(b: &mut B, v: &B::V, bits: u32) -> B::V {
    let m = b.konst((1 << bits) - 1);
    b.and(v, &m)
}

fn bool_value<B: Bv>(b: &mut B, c: &B::B) -> B::V {
    let one = b.konst(1);
    let zero = b.konst(0);
    b.ite(c, &one, &zero)
}

/// Execute one body instruction at `pc` (`length` bytes long).
///
/// # Errors
///
/// [`Unsupported`] for an instruction outside the covered set.
pub fn step<B: Bv>(b: &mut B, s: &mut State<B>, accesses: &mut Vec<Access<B::V>>, pc: u64, instr: Instr) -> Result<(), Unsupported> {
    use Instr::*;
    macro_rules! r {
        ($r:expr) => {
            read(b, s, $r)
        };
    }
    macro_rules! imm {
        ($i:expr) => {
            b.konst($i as u64)
        };
    }
    let v = match instr {
        Lui { rd, imm } | FusedLuiAddi { rd, imm } => (rd, imm!(imm)),
        Auipc { rd, imm } | FusedAuipcAddi { rd, imm } => (rd, imm!(pc.wrapping_add(imm as u64))),
        Addi { rd, rs1, imm } => (rd, { let a = r!(rs1); let i = imm!(imm); b.add(&a, &i) }),
        Slti { rd, rs1, imm } => (rd, { let a = r!(rs1); let i = imm!(imm); let c = b.slt(&a, &i); bool_value(b, &c) }),
        Sltiu { rd, rs1, imm } => (rd, { let a = r!(rs1); let i = imm!(imm); let c = b.ult(&a, &i); bool_value(b, &c) }),
        Xori { rd, rs1, imm } => (rd, { let a = r!(rs1); let i = imm!(imm); b.xor(&a, &i) }),
        Ori { rd, rs1, imm } => (rd, { let a = r!(rs1); let i = imm!(imm); b.or(&a, &i) }),
        Andi { rd, rs1, imm } => (rd, { let a = r!(rs1); let i = imm!(imm); b.and(&a, &i) }),
        Slli { rd, rs1, shamt } => (rd, { let a = r!(rs1); let i = imm!(shamt); b.shl(&a, &i) }),
        Srli { rd, rs1, shamt } => (rd, { let a = r!(rs1); let i = imm!(shamt); b.lshr(&a, &i) }),
        Srai { rd, rs1, shamt } => (rd, { let a = r!(rs1); let i = imm!(shamt); b.ashr(&a, &i) }),
        Add { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.add(&a, &c) }),
        Sub { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.sub(&a, &c) }),
        Sll { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let n = shamt(b, &c, 6); b.shl(&a, &n) }),
        Slt { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let t = b.slt(&a, &c); bool_value(b, &t) }),
        Sltu { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let t = b.ult(&a, &c); bool_value(b, &t) }),
        Xor { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.xor(&a, &c) }),
        Srl { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let n = shamt(b, &c, 6); b.lshr(&a, &n) }),
        Sra { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let n = shamt(b, &c, 6); b.ashr(&a, &n) }),
        Or { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.or(&a, &c) }),
        And { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.and(&a, &c) }),
        Addiw { rd, rs1, imm } => (rd, { let a = r!(rs1); let i = imm!(imm); let t = b.add(&a, &i); b.sext(&t, 32) }),
        Slliw { rd, rs1, shamt } => (rd, { let a = r!(rs1); let i = imm!(shamt); let t = b.shl(&a, &i); b.sext(&t, 32) }),
        Srliw { rd, rs1, shamt } => (rd, { let a = r!(rs1); let a = b.zext(&a, 32); let i = imm!(shamt); let t = b.lshr(&a, &i); b.sext(&t, 32) }),
        Sraiw { rd, rs1, shamt } => (rd, { let a = r!(rs1); let a = b.sext(&a, 32); let i = imm!(shamt); let t = b.ashr(&a, &i); b.sext(&t, 32) }),
        Addw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let t = b.add(&a, &c); b.sext(&t, 32) }),
        Subw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let t = b.sub(&a, &c); b.sext(&t, 32) }),
        Sllw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let n = shamt(b, &c, 5); let t = b.shl(&a, &n); b.sext(&t, 32) }),
        Srlw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let a = b.zext(&a, 32); let n = shamt(b, &c, 5); let t = b.lshr(&a, &n); b.sext(&t, 32) }),
        Sraw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let a = b.sext(&a, 32); let n = shamt(b, &c, 5); let t = b.ashr(&a, &n); b.sext(&t, 32) }),
        Mul { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.mul(&a, &c) }),
        Mulh { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.mul_hi(&a, true, &c, true) }),
        Mulhsu { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.mul_hi(&a, true, &c, false) }),
        Mulhu { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.mul_hi(&a, false, &c, false) }),
        Div { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); div(b, &a, &c) }),
        Divu { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.udiv(&a, &c) }),
        Rem { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.srem(&a, &c) }),
        Remu { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); b.urem(&a, &c) }),
        Mulw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let t = b.mul(&a, &c); b.sext(&t, 32) }),
        Divw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let (a, c) = (b.sext(&a, 32), b.sext(&c, 32)); let t = div(b, &a, &c); b.sext(&t, 32) }),
        Divuw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let (a, c) = (b.zext(&a, 32), b.zext(&c, 32)); let t = b.udiv(&a, &c); b.sext(&t, 32) }),
        Remw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let (a, c) = (b.sext(&a, 32), b.sext(&c, 32)); let t = b.srem(&a, &c); b.sext(&t, 32) }),
        Remuw { rd, rs1, rs2 } => (rd, { let (a, c) = (r!(rs1), r!(rs2)); let (a, c) = (b.zext(&a, 32), b.zext(&c, 32)); let t = b.urem(&a, &c); b.sext(&t, 32) }),
        FusedZext32 { rd, rs1 } => (rd, { let a = r!(rs1); b.zext(&a, 32) }),
        FusedSext32 { rd, rs1 } => (rd, { let a = r!(rs1); b.sext(&a, 32) }),
        Lb { rd, rs1, imm } | Lh { rd, rs1, imm } | Lw { rd, rs1, imm } | Ld { rd, rs1, imm }
        | Lbu { rd, rs1, imm } | Lhu { rd, rs1, imm } | Lwu { rd, rs1, imm } => {
            let (bytes, signed) = match instr {
                Lb { .. } => (1, true),
                Lh { .. } => (2, true),
                Lw { .. } => (4, true),
                Ld { .. } => (8, false),
                Lbu { .. } => (1, false),
                Lhu { .. } => (2, false),
                _ => (4, false),
            };
            let base = r!(rs1);
            let i = imm!(imm);
            let addr = b.add(&base, &i);
            accesses.push(Access { pc, store: false, bytes, addr: addr.clone() });
            let raw = b.load(&s.mem, &addr, bytes);
            (rd, if signed { b.sext(&raw, 8 * bytes) } else { raw })
        }
        Sb { rs1, rs2, imm } | Sh { rs1, rs2, imm } | Sw { rs1, rs2, imm } | Sd { rs1, rs2, imm } => {
            let bytes = match instr {
                Sb { .. } => 1,
                Sh { .. } => 2,
                Sw { .. } => 4,
                _ => 8,
            };
            let base = r!(rs1);
            let val = r!(rs2);
            let i = imm!(imm);
            let addr = b.add(&base, &i);
            accesses.push(Access { pc, store: true, bytes, addr: addr.clone() });
            s.mem = b.store(&s.mem, &addr, &val, bytes);
            return Ok(());
        }
        other => return Err(Unsupported(other)),
    };
    write(s, v.0, v.1);
    Ok(())
}

/// Execute a block: `body` instructions `(pc, instr)` in order, then the
/// terminator `term` at `term_pc` (`term_len` bytes).
///
/// # Errors
///
/// [`Unsupported`] for an instruction outside the covered set.
pub fn block<B: Bv>(
    b: &mut B,
    init: State<B>,
    body: &[(u64, Instr)],
    term: (u64, Instr, u64),
) -> Result<Outcome<B>, Unsupported> {
    let mut s = init;
    let mut accesses = Vec::new();
    for &(pc, instr) in body {
        step(b, &mut s, &mut accesses, pc, instr)?;
    }
    let (pc, instr, len) = term;
    let link = b.konst(pc.wrapping_add(len));
    let next_pc = match instr {
        Instr::Beq { rs1, rs2, imm } | Instr::Bne { rs1, rs2, imm } | Instr::Blt { rs1, rs2, imm }
        | Instr::Bge { rs1, rs2, imm } | Instr::Bltu { rs1, rs2, imm } | Instr::Bgeu { rs1, rs2, imm } => {
            let (a, c) = (read(b, &s, rs1), read(b, &s, rs2));
            let taken = match instr {
                Instr::Beq { .. } => b.eq(&a, &c),
                Instr::Bne { .. } => {
                    let e = b.eq(&a, &c);
                    b.not(&e)
                }
                Instr::Blt { .. } => b.slt(&a, &c),
                Instr::Bge { .. } => {
                    let l = b.slt(&a, &c);
                    b.not(&l)
                }
                Instr::Bltu { .. } => b.ult(&a, &c),
                _ => {
                    let l = b.ult(&a, &c);
                    b.not(&l)
                }
            };
            let target = b.konst(pc.wrapping_add(imm as u64));
            b.ite(&taken, &target, &link)
        }
        Instr::Jal { rd, imm } => {
            write(&mut s, rd, link);
            b.konst(pc.wrapping_add(imm as u64))
        }
        Instr::FusedAuipcJalr { rd, imm } => {
            write(&mut s, rd, link);
            b.konst(pc.wrapping_add(imm as u64) & !1)
        }
        Instr::Jalr { rd, rs1, imm } => {
            let base = read(b, &s, rs1);
            let i = b.konst(imm as u64);
            let t = b.add(&base, &i);
            let m = b.konst(!1);
            let target = b.and(&t, &m);
            write(&mut s, rd, link);
            target
        }
        other => return Err(Unsupported(other)),
    };
    Ok(Outcome { state: s, next_pc, accesses })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bv::{Concrete, Memory};
    use crate::random::{Rng, random_block};
    use risky_core::{Cpu64, GuestMemory, MemFault, StepOutcome, step_with_instr};
    use std::cell::RefCell;

    /// Guest memory backed by [`Memory`]; every access succeeds.
    struct Mem(RefCell<Memory>);

    impl Mem {
        fn read(&self, a: u64, n: u32) -> u64 {
            let m = self.0.borrow();
            (0..n).rev().fold(0, |v, k| (v << 8) | u64::from(m.byte(a.wrapping_add(u64::from(k)))))
        }
        fn write(&self, a: u64, v: u64, n: u32) {
            let mut m = self.0.borrow_mut();
            for k in 0..n {
                m.set(a.wrapping_add(u64::from(k)), (v >> (8 * k)) as u8);
            }
        }
    }

    impl GuestMemory for Mem {
        fn read_u8(&self, a: u64) -> Result<u8, MemFault> { Ok(self.read(a, 1) as u8) }
        fn read_u16(&self, a: u64) -> Result<u16, MemFault> { Ok(self.read(a, 2) as u16) }
        fn read_u32(&self, a: u64) -> Result<u32, MemFault> { Ok(self.read(a, 4) as u32) }
        fn read_u64(&self, a: u64) -> Result<u64, MemFault> { Ok(self.read(a, 8)) }
        fn write_u8(&mut self, a: u64, v: u8) -> Result<(), MemFault> { self.write(a, u64::from(v), 1); Ok(()) }
        fn write_u16(&mut self, a: u64, v: u16) -> Result<(), MemFault> { self.write(a, u64::from(v), 2); Ok(()) }
        fn write_u32(&mut self, a: u64, v: u32) -> Result<(), MemFault> { self.write(a, u64::from(v), 4); Ok(()) }
        fn write_u64(&mut self, a: u64, v: u64) -> Result<(), MemFault> { self.write(a, v, 8); Ok(()) }
        fn fetch_u16(&self, a: u64) -> Result<u16, MemFault> { Err(MemFault::OutOfBounds { addr: a, len: 2 }) }
        fn fetch_u32(&self, a: u64) -> Result<u32, MemFault> { Err(MemFault::OutOfBounds { addr: a, len: 4 }) }
    }

    /// The semantics agree with Risky's interpreter, instruction by
    /// instruction, on random blocks and register values.
    #[test]
    fn concrete_semantics_match_the_interpreter() {
        let mut rng = Rng::new(0x5eed);
        for _ in 0..20_000 {
            let blk = random_block(&mut rng);
            let x: Vec<u64> = (0..32).map(|r| if r == 0 { 0 } else { rng.value() }).collect();
            let seed = rng.next_u64();

            let mut cpu = Cpu64::new();
            for r in 1..32 {
                cpu.set_x(r as u8, x[r]);
            }
            let mut mem = Mem(RefCell::new(Memory::new(seed)));
            for &(pc, instr, len) in blk.body.iter().chain(std::iter::once(&blk.term)) {
                cpu.pc = pc;
                let out = step_with_instr(&mut cpu, &mut mem, pc, instr, len);
                assert!(matches!(out, StepOutcome::Ok), "{instr:?}: {out:?}");
            }

            let mut c = Concrete;
            let init = State::<Concrete> { x: x.clone(), mem: Memory::new(seed) };
            let body: Vec<(u64, Instr)> = blk.body.iter().map(|&(pc, i, _)| (pc, i)).collect();
            let out = block(&mut c, init, &body, blk.term).unwrap();
            for r in 1..32 {
                assert_eq!(out.state.x[r], cpu.x(r as u8), "x{r} after {:?} / {:?}", blk.body, blk.term);
            }
            assert_eq!(out.next_pc, cpu.pc, "next pc after {:?}", blk.term);
            assert_eq!(out.state.mem, mem.0.into_inner(), "memory after {:?}", blk.body);
        }
    }
}
