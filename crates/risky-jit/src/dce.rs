//! Dead-code elimination over IR blocks (M8.3.1).
//!
//! Mark-and-sweep liveness: seed with values consumed by the
//! terminator and the `live_out` set, propagate backwards through
//! each surviving op's operands, then sweep — drop every op whose
//! value never reaches a live consumer. After the sweep, surviving
//! ops get new sequential `ValueId`s and the block's operand-bearing
//! sites (other surviving ops, the terminator, `live_out`) are
//! rewritten to point at the new IDs.
//!
//! ## Why this works for every op in today's IR
//!
//! Every variant of [`IrOp`] currently in the IR — `ReadXreg`,
//! `ConstI64`, the ALU family — is pure modulo its produced value:
//! removing the op has no observable effect on cpu state if the
//! value is never consumed. (`ReadXreg` reads from `cpu.xregs[r]`
//! but writes nothing; dropping it just skips a wasted ldr.) The
//! liveness sweep can therefore treat the entire IR uniformly. When
//! `Load`/`Store` variants land in M8.3.2, they carry an
//! observable side effect (a guest-visible memory access + possible
//! fault) and must be pinned live regardless of consumer reach —
//! that work belongs to that sub-step, not this one.
//!
//! ## What it actually catches
//!
//! Guest compilers (LLVM/GCC) already DCE before they emit RISC-V,
//! so the inbound code is mostly tight. The wins surface from our
//! own lowering: chained writes to the same guest reg (`addi rd,
//! _, a; addi rd, _, b` — the first addi's value is dead),
//! statically-inlined JAL-with-link chains where the link reg is
//! never read again in the block, and `ConstI64`s materialized for
//! x0 reads that subsequently fold away.

use crate::ir::{Block, IrOp, Terminator, ValueId};

/// Run DCE in place on `block`. Pure ops whose values nothing
/// consumes are removed; surviving ops are re-numbered with new
/// `ValueId`s and every operand-bearing site (other ops, terminator,
/// `live_out`) is rewritten accordingly.
pub fn run(block: &mut Block) {
    let n = block.ops.len();
    if n == 0 {
        return;
    }

    // Step 1: mark — seed live set with values the terminator and
    // live_out reach, then walk ops in reverse to propagate to
    // operands.
    let mut live = vec![false; n];
    // Seed (1): values consumed by the terminator.
    match block.terminator {
        Terminator::Branch { lhs, rhs, .. } => {
            live[lhs.idx()] = true;
            live[rhs.idx()] = true;
        }
        Terminator::Jump { .. } => {}
        Terminator::Indirect { rs1, .. } => {
            live[rs1.idx()] = true;
        }
    }
    // Seed (2): values flushed to guest state at block exit.
    for &(_, v) in &block.live_out {
        live[v.idx()] = true;
    }
    // Seed (3): side-effecting ops (Store / Load — see has_side_effects)
    // are pinned live regardless of whether anything consumes their
    // produced value. A Store's `value` is typically dead, but the
    // store itself must execute.
    for (i, op) in block.ops.iter().enumerate() {
        if op.has_side_effects() {
            live[i] = true;
        }
    }
    // Propagate backwards through operands.
    for i in (0..n).rev() {
        if live[i] {
            for operand in block.ops[i].value_operands() {
                live[operand.idx()] = true;
            }
        }
    }

    // Step 2: sweep — compact ops, build old→new remap.
    let mut new_ops: Vec<IrOp> = Vec::with_capacity(n);
    let mut remap: Vec<Option<ValueId>> = vec![None; n];
    for (i, op) in block.ops.iter().enumerate() {
        if live[i] {
            let new_id =
                ValueId(u16::try_from(new_ops.len()).expect("ir block overflow"));
            new_ops.push(*op);
            remap[i] = Some(new_id);
        }
    }

    // If nothing was dropped, all old IDs map to themselves; bail
    // out of the rewrite loop early as a micro-optimization.
    if new_ops.len() == n {
        return;
    }

    // Step 3: rewrite — patch operands inside surviving ops, the
    // terminator, and live_out to refer to the new IDs.
    for op in &mut new_ops {
        *op = remap_op(*op, &remap);
    }
    block.terminator = match block.terminator {
        Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc } => Terminator::Branch {
            cond,
            lhs: remap[lhs.idx()].expect("live lhs survived"),
            rhs: remap[rhs.idx()].expect("live rhs survived"),
            taken_pc,
            fall_pc,
        },
        t @ Terminator::Jump { .. } => t,
        Terminator::Indirect { rs1, imm, link_reg, link_pc } => Terminator::Indirect {
            rs1: remap[rs1.idx()].expect("live indirect rs1 survived"),
            imm,
            link_reg,
            link_pc,
        },
    };
    for (_, v) in &mut block.live_out {
        *v = remap[v.idx()].expect("live_out value survived");
    }
    block.ops = new_ops;
}

fn remap_op(op: IrOp, remap: &[Option<ValueId>]) -> IrOp {
    let r = |v: ValueId| remap[v.idx()].expect("live operand survived");
    match op {
        IrOp::ReadXreg(_) | IrOp::ConstI64(_) => op,
        IrOp::Add(a, b) => IrOp::Add(r(a), r(b)),
        IrOp::Sub(a, b) => IrOp::Sub(r(a), r(b)),
        IrOp::And(a, b) => IrOp::And(r(a), r(b)),
        IrOp::Or(a, b) => IrOp::Or(r(a), r(b)),
        IrOp::Xor(a, b) => IrOp::Xor(r(a), r(b)),
        IrOp::AddI(a, imm) => IrOp::AddI(r(a), imm),
        IrOp::AndI(a, imm) => IrOp::AndI(r(a), imm),
        IrOp::OrI(a, imm) => IrOp::OrI(r(a), imm),
        IrOp::XorI(a, imm) => IrOp::XorI(r(a), imm),
        IrOp::SltS(a, b) => IrOp::SltS(r(a), r(b)),
        IrOp::SltU(a, b) => IrOp::SltU(r(a), r(b)),
        IrOp::SltIS(a, imm) => IrOp::SltIS(r(a), imm),
        IrOp::SltIU(a, imm) => IrOp::SltIU(r(a), imm),
        IrOp::Load { base, imm, kind, pc, retired_before } => IrOp::Load {
            base: r(base),
            imm,
            kind,
            pc,
            retired_before,
        },
        IrOp::Store { base, val, imm, size, pc, retired_before } => IrOp::Store {
            base: r(base),
            val: r(val),
            imm,
            size,
            pc,
            retired_before,
        },

        // M10.7 ALU completion: shifts (imm + reg, 64- and 32-bit),
        // W-form ALU, M-extension.
        IrOp::Sll(a, b) => IrOp::Sll(r(a), r(b)),
        IrOp::Srl(a, b) => IrOp::Srl(r(a), r(b)),
        IrOp::Sra(a, b) => IrOp::Sra(r(a), r(b)),
        IrOp::SllI(a, shamt) => IrOp::SllI(r(a), shamt),
        IrOp::SrlI(a, shamt) => IrOp::SrlI(r(a), shamt),
        IrOp::SraI(a, shamt) => IrOp::SraI(r(a), shamt),
        IrOp::SllW(a, b) => IrOp::SllW(r(a), r(b)),
        IrOp::SrlW(a, b) => IrOp::SrlW(r(a), r(b)),
        IrOp::SraW(a, b) => IrOp::SraW(r(a), r(b)),
        IrOp::SllIW(a, shamt) => IrOp::SllIW(r(a), shamt),
        IrOp::SrlIW(a, shamt) => IrOp::SrlIW(r(a), shamt),
        IrOp::SraIW(a, shamt) => IrOp::SraIW(r(a), shamt),
        IrOp::AddIW(a, imm) => IrOp::AddIW(r(a), imm),
        IrOp::AddW(a, b) => IrOp::AddW(r(a), r(b)),
        IrOp::SubW(a, b) => IrOp::SubW(r(a), r(b)),
        IrOp::Mul(a, b) => IrOp::Mul(r(a), r(b)),
        IrOp::Mulh(a, b) => IrOp::Mulh(r(a), r(b)),
        IrOp::Mulhsu(a, b) => IrOp::Mulhsu(r(a), r(b)),
        IrOp::Mulhu(a, b) => IrOp::Mulhu(r(a), r(b)),
        IrOp::Div(a, b) => IrOp::Div(r(a), r(b)),
        IrOp::Divu(a, b) => IrOp::Divu(r(a), r(b)),
        IrOp::Rem(a, b) => IrOp::Rem(r(a), r(b)),
        IrOp::Remu(a, b) => IrOp::Remu(r(a), r(b)),
        IrOp::MulW(a, b) => IrOp::MulW(r(a), r(b)),
        IrOp::DivW(a, b) => IrOp::DivW(r(a), r(b)),
        IrOp::DivuW(a, b) => IrOp::DivuW(r(a), r(b)),
        IrOp::RemW(a, b) => IrOp::RemW(r(a), r(b)),
        IrOp::RemuW(a, b) => IrOp::RemuW(r(a), r(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aarch64::Cond;
    use crate::ir::{IrOp, Terminator, ValueId};

    fn empty_block() -> Block {
        Block {
            start_pc: 0x1000,
            end_pc: 0x1004,
            instr_count: 0,
            ops: Vec::new(),
            live_out: Vec::new(),
            terminator: Terminator::Jump { target_pc: 0x1004 },
        }
    }

    #[test]
    fn empty_block_is_no_op() {
        let mut b = empty_block();
        run(&mut b);
        assert!(b.ops.is_empty());
        assert!(b.live_out.is_empty());
    }

    #[test]
    fn drops_unused_const() {
        let mut b = empty_block();
        let _dead = b.push(IrOp::ConstI64(42));
        run(&mut b);
        assert!(b.ops.is_empty(), "unconsumed ConstI64 must be dropped");
    }

    #[test]
    fn keeps_const_used_by_live_out() {
        let mut b = empty_block();
        let v = b.push(IrOp::ConstI64(7));
        b.live_out.push((1, v));
        run(&mut b);
        assert_eq!(b.ops.len(), 1);
        assert!(matches!(b.ops[0], IrOp::ConstI64(7)));
        assert_eq!(b.live_out, vec![(1, ValueId(0))]);
    }

    #[test]
    fn drops_overwritten_intermediate() {
        // Equivalent to lowering:
        //   addi x5, x6, 1     ; dead — overwritten before any read
        //   addi x5, x6, 2     ; live — survives in live_out
        let mut b = empty_block();
        let x6 = b.push(IrOp::ReadXreg(6));
        let _dead = b.push(IrOp::AddI(x6, 1));
        let live = b.push(IrOp::AddI(x6, 2));
        b.live_out.push((5, live));
        run(&mut b);
        // Should keep ReadXreg(6) and the live AddI; drop the dead AddI.
        assert_eq!(b.ops.len(), 2);
        assert!(matches!(b.ops[0], IrOp::ReadXreg(6)));
        assert!(matches!(b.ops[1], IrOp::AddI(_, 2)));
        assert_eq!(b.live_out, vec![(5, ValueId(1))]);
    }

    #[test]
    fn drops_chain_of_dead_values() {
        // ConstI64 feeds AddI feeds Add — none reach live_out.
        let mut b = empty_block();
        let c = b.push(IrOp::ConstI64(100));
        let a = b.push(IrOp::AddI(c, 1));
        let _ = b.push(IrOp::Add(a, c));
        run(&mut b);
        assert!(b.ops.is_empty(), "dead chain fully removed");
    }

    #[test]
    fn keeps_op_referenced_by_branch_terminator() {
        let mut b = empty_block();
        let lhs = b.push(IrOp::ReadXreg(1));
        let rhs = b.push(IrOp::ReadXreg(2));
        b.terminator = Terminator::Branch {
            cond: Cond::NE,
            lhs,
            rhs,
            taken_pc: 0x2000,
            fall_pc: 0x1008,
        };
        run(&mut b);
        assert_eq!(b.ops.len(), 2);
        // Branch operands now point at the compacted slot indices.
        let Terminator::Branch { lhs: l, rhs: r, .. } = b.terminator else {
            panic!("terminator shape lost");
        };
        assert_eq!(l, ValueId(0));
        assert_eq!(r, ValueId(1));
    }

    #[test]
    fn remaps_operands_across_a_drop() {
        // c0 = const 10  (DEAD)
        // c1 = const 20  (live via live_out via AddI)
        // s  = AddI(c1, 3) → live_out x5
        let mut b = empty_block();
        let _c0 = b.push(IrOp::ConstI64(10));
        let c1 = b.push(IrOp::ConstI64(20));
        let s = b.push(IrOp::AddI(c1, 3));
        b.live_out.push((5, s));
        run(&mut b);
        // After DCE: only c1 + AddI survive, renamed to 0 and 1.
        assert_eq!(b.ops.len(), 2);
        assert!(matches!(b.ops[0], IrOp::ConstI64(20)));
        match b.ops[1] {
            IrOp::AddI(operand, 3) => assert_eq!(operand, ValueId(0)),
            other => panic!("unexpected op {other:?}"),
        }
        assert_eq!(b.live_out, vec![(5, ValueId(1))]);
    }
}
