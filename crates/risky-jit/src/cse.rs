//! Intra-block CSE + load forwarding (M8.4).
//!
//! Runs over a single IR block. Two passes are fused into one walk:
//!
//! 1. **CSE for pure ops.** Hash each canonical pure-op shape (op
//!    discriminant + operand ValueIds + immediate); if it's seen
//!    before, route consumers to the original. This collapses things
//!    like two `AddI(sp_val, 0x10)`s into one.
//!
//! 2. **Load forwarding.** Track the most-recent `Store` per
//!    `(base_value, imm)` key. When a later `Load` references the
//!    same key with a compatible size, replace the Load with the
//!    stored value — eliminating one helper call (or even an inline
//!    ldr) per push/pop pair.
//!
//! Each forwarded Load gets replaced *in place* with a pure
//! `ConstI64(0)` so the follow-up DCE pass drops it. The Load's
//! original `pc`/`retired_before` are discarded — the Store
//! immediately preceding it on the same value path has already
//! retired (or it wouldn't have written), so its fault accounting
//! supersedes.
//!
//! ## Aliasing policy (intentionally conservative)
//!
//! Two key simplifications:
//!
//! - **Equal base ValueId + equal `imm` = same address.** SSA values
//!   are immutable per definition — two ops with the same ValueId
//!   compute the same bit pattern. If CSE collapsed `addi sp, 0x10`
//!   into one ValueId, both load and store reference it, and we know
//!   the addresses match. Different ValueIds we treat as "may alias"
//!   even if they'd compute the same address at run time (the better
//!   answer is to CSE first, then forward — which is exactly the
//!   order here).
//!
//! - **Any intervening Store kills the table.** Without value-range
//!   analysis we can't prove a later Store doesn't alias an earlier
//!   one. So a Store clears every prior record except its own.
//!
//! - **Size-exact forwarding only.** A `sd` followed by `lw` returns
//!   the sign-extended low 32 bits of the stored value, which we
//!   could materialize with an `Sxtw`-equivalent op. M8.4 ships the
//!   exact-size case (`sd`→`ld`, `sw`→`lw`/`lwu`, etc.) since that's
//!   the push-pop pattern. Mixed widths fall through.

use crate::ir::{Block, IrOp, LoadKind, StoreSize, Terminator, ValueId};
use std::collections::HashMap;

/// Run CSE + load-forwarding in place on `block`. Pair with
/// [`crate::dce::run`] afterwards to clear the placeholder ops that
/// successful forwards leave behind.
pub fn run(block: &mut Block) {
    let n = block.ops.len();
    if n == 0 {
        return;
    }

    // old_id → canonical_id mapping. Initially every op maps to
    // itself; remap[i] is updated when we discover an equivalent op
    // earlier in the block or when we forward a Load to a Store's
    // value.
    let mut remap: Vec<ValueId> = (0..u16::try_from(n).unwrap_or(u16::MAX))
        .map(ValueId)
        .collect();

    // CSE table for pure ops. The key is the *canonical* op shape —
    // operands have already been remapped to their representatives.
    let mut pure_cse: HashMap<IrOp, ValueId> = HashMap::new();

    // Load-forwarding store record. Key is (canonical base, imm);
    // value is (stored value's canonical id, size). A single-entry
    // policy would suffice for push-pop loops, but a small map is
    // free and catches multiple-slot frame layouts.
    let mut store_record: HashMap<(ValueId, i64), (ValueId, StoreSize)> =
        HashMap::new();

    for i in 0..n {
        let canon = remap_op(block.ops[i], &remap);
        block.ops[i] = canon;

        match canon {
            // Pure ops + ReadXreg: dedupe through the CSE table.
            IrOp::ConstI64(_)
            | IrOp::ReadXreg(_)
            | IrOp::Add(_, _)
            | IrOp::Sub(_, _)
            | IrOp::And(_, _)
            | IrOp::Or(_, _)
            | IrOp::Xor(_, _)
            | IrOp::AddI(_, _)
            | IrOp::AndI(_, _)
            | IrOp::OrI(_, _)
            | IrOp::XorI(_, _)
            | IrOp::SltS(_, _)
            | IrOp::SltU(_, _)
            | IrOp::SltIS(_, _)
            | IrOp::SltIU(_, _) => {
                if let Some(&existing) = pure_cse.get(&canon) {
                    remap[i] = existing;
                    // Replace this position with a pure placeholder so
                    // DCE drops it (the original `canon` is still in
                    // the CSE map at its original index).
                    block.ops[i] = IrOp::ConstI64(0);
                } else {
                    pure_cse.insert(
                        canon,
                        ValueId(u16::try_from(i).expect("ir block overflow")),
                    );
                }
            }

            IrOp::Load { base, imm, kind, .. } => {
                if let Some(&(stored_val, stored_size)) =
                    store_record.get(&(base, imm))
                    && load_matches_store(stored_size, kind)
                {
                    remap[i] = stored_val;
                    block.ops[i] = IrOp::ConstI64(0);
                    continue;
                }
                // Not forwardable; this Load stays as-is.
            }

            IrOp::Store { base, val, imm, size, .. } => {
                // Conservative aliasing: any Store invalidates every
                // prior entry. Then we record this one as the new
                // most-recent for its key.
                store_record.clear();
                store_record.insert((base, imm), (val, size));
            }
        }
    }

    // After the walk, the terminator and live_out still hold
    // pre-remap ValueIds; canonicalize them.
    block.terminator = match block.terminator {
        Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc } => Terminator::Branch {
            cond,
            lhs: remap[lhs.idx()],
            rhs: remap[rhs.idx()],
            taken_pc,
            fall_pc,
        },
        t @ Terminator::Jump { .. } => t,
        Terminator::Indirect { rs1, imm, link_reg, link_pc } => Terminator::Indirect {
            rs1: remap[rs1.idx()],
            imm,
            link_reg,
            link_pc,
        },
    };
    for (_, v) in &mut block.live_out {
        *v = remap[v.idx()];
    }
}

/// Are a Store of `stored` and a Load of `loaded` the exact-same
/// width? M8.4 only forwards exact-size matches; mixed widths fall
/// through to the helper.
fn load_matches_store(stored: StoreSize, loaded: LoadKind) -> bool {
    matches!(
        (stored, loaded),
        (StoreSize::B, LoadKind::I8 | LoadKind::U8)
            | (StoreSize::H, LoadKind::I16 | LoadKind::U16)
            | (StoreSize::W, LoadKind::I32 | LoadKind::U32)
            | (StoreSize::D, LoadKind::I64)
    )
}

fn remap_op(op: IrOp, remap: &[ValueId]) -> IrOp {
    let r = |v: ValueId| remap[v.idx()];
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aarch64::Cond;
    use crate::ir::{IrOp, LoadKind, StoreSize, Terminator};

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
    fn cse_dedupes_identical_constants() {
        let mut b = empty_block();
        let a = b.push(IrOp::ConstI64(42));
        let c = b.push(IrOp::ConstI64(42));
        b.live_out.push((1, a));
        b.live_out.push((2, c));
        run(&mut b);
        // live_out for x2 should now reference the same canonical id.
        let canonical_for_a = b.live_out[0].1;
        let canonical_for_c = b.live_out[1].1;
        assert_eq!(canonical_for_a, canonical_for_c);
    }

    #[test]
    fn cse_dedupes_equivalent_addi() {
        // sp = read x2;  a = AddI(sp, 8);  b = AddI(sp, 8)
        let mut b = empty_block();
        let sp = b.push(IrOp::ReadXreg(2));
        let a = b.push(IrOp::AddI(sp, 8));
        let c = b.push(IrOp::AddI(sp, 8));
        b.live_out.push((3, a));
        b.live_out.push((4, c));
        run(&mut b);
        assert_eq!(b.live_out[0].1, b.live_out[1].1);
    }

    #[test]
    fn load_forward_basic_push_pop() {
        // Effective sequence:
        //   sp = read x2
        //   addr = AddI(sp, -8)
        //   val = read x1
        //   Store sd val, -8(sp)
        //   loaded = Load ld 0(addr)   -- but our addr matches the store's key
        //   live_out: x10 = loaded
        //
        // We arrange the store and load with the same (base, imm) key
        // so the forwarder can match: store(base=sp, imm=-8) vs
        // load(base=sp, imm=-8).
        let mut b = empty_block();
        let sp = b.push(IrOp::ReadXreg(2));
        let val = b.push(IrOp::ReadXreg(1));
        let _store = b.push(IrOp::Store {
            base: sp,
            val,
            imm: -8,
            size: StoreSize::D,
            pc: 0x1000,
            retired_before: 0,
        });
        let loaded = b.push(IrOp::Load {
            base: sp,
            imm: -8,
            kind: LoadKind::I64,
            pc: 0x1004,
            retired_before: 1,
        });
        b.live_out.push((10, loaded));
        run(&mut b);
        // live_out x10 should now point at `val` (the stored value).
        let canon = b.live_out[0].1;
        assert_eq!(canon, val);
    }

    #[test]
    fn intervening_store_invalidates_forward() {
        // Store sd v1, 0(sp); Store sd v2, 8(sp); Load 0(sp)
        // The second store doesn't alias the first, but our
        // conservative aliasing policy clears the table on every
        // store — so the load *won't* forward. Validate that.
        let mut b = empty_block();
        let sp = b.push(IrOp::ReadXreg(2));
        let v1 = b.push(IrOp::ReadXreg(1));
        let v2 = b.push(IrOp::ReadXreg(3));
        let _s1 = b.push(IrOp::Store {
            base: sp,
            val: v1,
            imm: 0,
            size: StoreSize::D,
            pc: 0x1000,
            retired_before: 0,
        });
        let _s2 = b.push(IrOp::Store {
            base: sp,
            val: v2,
            imm: 8,
            size: StoreSize::D,
            pc: 0x1004,
            retired_before: 1,
        });
        let loaded = b.push(IrOp::Load {
            base: sp,
            imm: 0,
            kind: LoadKind::I64,
            pc: 0x1008,
            retired_before: 2,
        });
        b.live_out.push((10, loaded));
        run(&mut b);
        // The load should NOT have been forwarded — live_out should
        // still point at the load itself, not at v1.
        assert_eq!(b.live_out[0].1, loaded);
    }

    #[test]
    fn size_mismatch_does_not_forward() {
        // sd v, 0(sp);  lw 0(sp) — Stack value is 64-bit; the load
        // wants sign-extended low 32. Don't forward — would skip the
        // truncation.
        let mut b = empty_block();
        let sp = b.push(IrOp::ReadXreg(2));
        let v = b.push(IrOp::ReadXreg(1));
        let _store = b.push(IrOp::Store {
            base: sp,
            val: v,
            imm: 0,
            size: StoreSize::D,
            pc: 0x1000,
            retired_before: 0,
        });
        let loaded = b.push(IrOp::Load {
            base: sp,
            imm: 0,
            kind: LoadKind::I32,
            pc: 0x1004,
            retired_before: 1,
        });
        b.live_out.push((10, loaded));
        run(&mut b);
        assert_eq!(b.live_out[0].1, loaded);
    }

    #[test]
    fn rewrites_terminator_after_cse() {
        // Two redundant ReadXreg(1)s; branch compares them with
        // ReadXreg(2). After CSE, both operands should be canonical
        // and not the duplicates.
        let mut b = empty_block();
        let r1a = b.push(IrOp::ReadXreg(1));
        let r2 = b.push(IrOp::ReadXreg(2));
        let r1b = b.push(IrOp::ReadXreg(1)); // duplicate
        b.terminator = Terminator::Branch {
            cond: Cond::EQ,
            lhs: r1b,
            rhs: r2,
            taken_pc: 0x2000,
            fall_pc: 0x1010,
        };
        run(&mut b);
        let Terminator::Branch { lhs, rhs, .. } = b.terminator else {
            panic!("terminator shape lost");
        };
        assert_eq!(lhs, r1a);
        assert_eq!(rhs, r2);
    }
}
