//! Semantics of a JIT IR block (`risky_jit::ir::Block`), over [`Bv`], as
//! the `IrOp` and `Terminator` documentation states them.

use crate::bv::Bv;
use crate::guest::{Access, Outcome, State, div};
use risky_jit::ir::{Block, Cond, IrOp, LoadKind, StoreSize, Terminator};

fn sh<B: Bv>(b: &mut B, v: &B::V, bits: u32) -> B::V {
    let m = b.konst((1 << bits) - 1);
    b.and(v, &m)
}

fn bool_value<B: Bv>(b: &mut B, c: &B::B) -> B::V {
    let one = b.konst(1);
    let zero = b.konst(0);
    b.ite(c, &one, &zero)
}

fn cond<B: Bv>(b: &mut B, c: Cond, x: &B::V, y: &B::V) -> Option<B::B> {
    Some(match c {
        Cond::EQ => b.eq(x, y),
        Cond::NE => {
            let e = b.eq(x, y);
            b.not(&e)
        }
        Cond::LT => b.slt(x, y),
        Cond::GE => {
            let l = b.slt(x, y);
            b.not(&l)
        }
        Cond::LO => b.ult(x, y),
        Cond::HS => {
            let l = b.ult(x, y);
            b.not(&l)
        }
        _ => return None,
    })
}

/// Execute `block` from `init`: every op in order, then the `live_out`
/// write-back and the terminator. `None` for a branch condition the
/// lowering never produces.
pub fn block<B: Bv>(b: &mut B, init: State<B>, block: &Block) -> Option<Outcome<B>> {
    let mut v: Vec<B::V> = Vec::with_capacity(block.ops.len());
    let mut mem = init.mem.clone();
    let mut accesses = Vec::new();
    for &op in &block.ops {
        macro_rules! o {
            ($id:expr) => {
                v[$id.idx()].clone()
            };
        }
        macro_rules! k {
            ($i:expr) => {
                b.konst($i as u64)
            };
        }
        let r = match op {
            IrOp::ReadXreg(r) => init.x[r as usize].clone(),
            IrOp::ConstI64(c) => k!(c),
            IrOp::Add(x, y) => { let (x, y) = (o!(x), o!(y)); b.add(&x, &y) }
            IrOp::Sub(x, y) => { let (x, y) = (o!(x), o!(y)); b.sub(&x, &y) }
            IrOp::And(x, y) => { let (x, y) = (o!(x), o!(y)); b.and(&x, &y) }
            IrOp::Or(x, y) => { let (x, y) = (o!(x), o!(y)); b.or(&x, &y) }
            IrOp::Xor(x, y) => { let (x, y) = (o!(x), o!(y)); b.xor(&x, &y) }
            IrOp::AddI(x, i) => { let (x, i) = (o!(x), k!(i)); b.add(&x, &i) }
            IrOp::AndI(x, i) => { let (x, i) = (o!(x), k!(i)); b.and(&x, &i) }
            IrOp::OrI(x, i) => { let (x, i) = (o!(x), k!(i)); b.or(&x, &i) }
            IrOp::XorI(x, i) => { let (x, i) = (o!(x), k!(i)); b.xor(&x, &i) }
            IrOp::SltS(x, y) => { let (x, y) = (o!(x), o!(y)); let c = b.slt(&x, &y); bool_value(b, &c) }
            IrOp::SltU(x, y) => { let (x, y) = (o!(x), o!(y)); let c = b.ult(&x, &y); bool_value(b, &c) }
            IrOp::SltIS(x, i) => { let (x, i) = (o!(x), k!(i)); let c = b.slt(&x, &i); bool_value(b, &c) }
            IrOp::SltIU(x, i) => { let (x, i) = (o!(x), k!(i)); let c = b.ult(&x, &i); bool_value(b, &c) }
            IrOp::Sll(x, y) => { let (x, y) = (o!(x), o!(y)); let n = sh(b, &y, 6); b.shl(&x, &n) }
            IrOp::Srl(x, y) => { let (x, y) = (o!(x), o!(y)); let n = sh(b, &y, 6); b.lshr(&x, &n) }
            IrOp::Sra(x, y) => { let (x, y) = (o!(x), o!(y)); let n = sh(b, &y, 6); b.ashr(&x, &n) }
            IrOp::SllI(x, s) => { let (x, s) = (o!(x), k!(s)); b.shl(&x, &s) }
            IrOp::SrlI(x, s) => { let (x, s) = (o!(x), k!(s)); b.lshr(&x, &s) }
            IrOp::SraI(x, s) => { let (x, s) = (o!(x), k!(s)); b.ashr(&x, &s) }
            IrOp::SllW(x, y) => { let (x, y) = (o!(x), o!(y)); let n = sh(b, &y, 5); let t = b.shl(&x, &n); b.sext(&t, 32) }
            IrOp::SrlW(x, y) => { let (x, y) = (o!(x), o!(y)); let x = b.zext(&x, 32); let n = sh(b, &y, 5); let t = b.lshr(&x, &n); b.sext(&t, 32) }
            IrOp::SraW(x, y) => { let (x, y) = (o!(x), o!(y)); let x = b.sext(&x, 32); let n = sh(b, &y, 5); let t = b.ashr(&x, &n); b.sext(&t, 32) }
            IrOp::SllIW(x, s) => { let (x, s) = (o!(x), k!(s)); let t = b.shl(&x, &s); b.sext(&t, 32) }
            IrOp::SrlIW(x, s) => { let (x, s) = (o!(x), k!(s)); let x = b.zext(&x, 32); let t = b.lshr(&x, &s); b.sext(&t, 32) }
            IrOp::SraIW(x, s) => { let (x, s) = (o!(x), k!(s)); let x = b.sext(&x, 32); let t = b.ashr(&x, &s); b.sext(&t, 32) }
            IrOp::AddIW(x, i) => { let (x, i) = (o!(x), k!(i)); let t = b.add(&x, &i); b.sext(&t, 32) }
            IrOp::AddW(x, y) => { let (x, y) = (o!(x), o!(y)); let t = b.add(&x, &y); b.sext(&t, 32) }
            IrOp::SubW(x, y) => { let (x, y) = (o!(x), o!(y)); let t = b.sub(&x, &y); b.sext(&t, 32) }
            IrOp::Mul(x, y) => { let (x, y) = (o!(x), o!(y)); b.mul(&x, &y) }
            IrOp::Mulh(x, y) => { let (x, y) = (o!(x), o!(y)); b.mul_hi(&x, true, &y, true) }
            IrOp::Mulhsu(x, y) => { let (x, y) = (o!(x), o!(y)); b.mul_hi(&x, true, &y, false) }
            IrOp::Mulhu(x, y) => { let (x, y) = (o!(x), o!(y)); b.mul_hi(&x, false, &y, false) }
            IrOp::Div(x, y) => { let (x, y) = (o!(x), o!(y)); div(b, &x, &y) }
            IrOp::Divu(x, y) => { let (x, y) = (o!(x), o!(y)); b.udiv(&x, &y) }
            IrOp::Rem(x, y) => { let (x, y) = (o!(x), o!(y)); b.srem(&x, &y) }
            IrOp::Remu(x, y) => { let (x, y) = (o!(x), o!(y)); b.urem(&x, &y) }
            IrOp::MulW(x, y) => { let (x, y) = (o!(x), o!(y)); let t = b.mul(&x, &y); b.sext(&t, 32) }
            IrOp::DivW(x, y) => { let (x, y) = (o!(x), o!(y)); let (x, y) = (b.sext(&x, 32), b.sext(&y, 32)); let t = div(b, &x, &y); b.sext(&t, 32) }
            IrOp::DivuW(x, y) => { let (x, y) = (o!(x), o!(y)); let (x, y) = (b.zext(&x, 32), b.zext(&y, 32)); let t = b.udiv(&x, &y); b.sext(&t, 32) }
            IrOp::RemW(x, y) => { let (x, y) = (o!(x), o!(y)); let (x, y) = (b.sext(&x, 32), b.sext(&y, 32)); let t = b.srem(&x, &y); b.sext(&t, 32) }
            IrOp::RemuW(x, y) => { let (x, y) = (o!(x), o!(y)); let (x, y) = (b.zext(&x, 32), b.zext(&y, 32)); let t = b.urem(&x, &y); b.sext(&t, 32) }
            IrOp::Load { base, imm, kind, pc, .. } => {
                let (bytes, signed) = match kind {
                    LoadKind::I8 => (1, true),
                    LoadKind::U8 => (1, false),
                    LoadKind::I16 => (2, true),
                    LoadKind::U16 => (2, false),
                    LoadKind::I32 => (4, true),
                    LoadKind::U32 => (4, false),
                    LoadKind::I64 => (8, false),
                };
                let (base, i) = (o!(base), k!(imm));
                let addr = b.add(&base, &i);
                accesses.push(Access { pc, store: false, bytes, addr: addr.clone() });
                let raw = b.load(&mem, &addr, bytes);
                if signed { b.sext(&raw, 8 * bytes) } else { raw }
            }
            IrOp::Store { base, val, imm, size, pc, .. } => {
                let bytes = match size {
                    StoreSize::B => 1,
                    StoreSize::H => 2,
                    StoreSize::W => 4,
                    StoreSize::D => 8,
                };
                let (base, val, i) = (o!(base), o!(val), k!(imm));
                let addr = b.add(&base, &i);
                accesses.push(Access { pc, store: true, bytes, addr: addr.clone() });
                mem = b.store(&mem, &addr, &val, bytes);
                // The value of a store is unspecified and unused.
                b.konst(0)
            }
        };
        v.push(r);
    }

    let next_pc = match block.terminator {
        Terminator::Branch { cond: c, lhs, rhs, taken_pc, fall_pc } => {
            let t = cond(b, c, &v[lhs.idx()], &v[rhs.idx()])?;
            let (tp, fp) = (b.konst(taken_pc), b.konst(fall_pc));
            b.ite(&t, &tp, &fp)
        }
        Terminator::Jump { target_pc } => b.konst(target_pc),
        Terminator::Indirect { rs1, imm, .. } => {
            let i = b.konst(imm as u64);
            let t = b.add(&v[rs1.idx()], &i);
            let m = b.konst(!1);
            b.and(&t, &m)
        }
    };
    let mut x = init.x.clone();
    for &(r, id) in &block.live_out {
        x[r as usize] = v[id.idx()].clone();
    }
    Some(Outcome { state: State { x, mem }, next_pc, accesses })
}
