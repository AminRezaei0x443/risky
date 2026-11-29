//! Common-subexpression elimination and store-to-load forwarding within one
//! IR block.
//!
//! [`run`] makes one forward pass over [`Block::ops`]:
//!
//! 1. **CSE.** Each arithmetic op, `ConstI64`, and `ReadXreg` is
//!    canonicalized (operands replaced by their representatives) and looked
//!    up in a hash table keyed by variant, operands, and immediates. A
//!    repeated op is replaced by the earlier one. Deduplicating `ReadXreg` is
//!    sound because IR blocks never write guest registers before their exit.
//! 2. **Store-to-load forwarding.** The pass remembers the last `Store`. A
//!    later `Load` with the same canonical base value, the same `imm`, and
//!    the same width is not performed. For `sd`→`ld` the load's uses are
//!    redirected to the stored value. For `sw`→`lw`, `sw`→`lwu`,
//!    `sh`→`lhu`, and `sb`→`lbu` the load is replaced by one op that
//!    extends the stored value's low bytes (`AddIW(v, 0)` or
//!    `AndI(v, mask)`). `sh`→`lh` and `sb`→`lb` are not forwarded.
//!
//! Removed ops are overwritten in place (with `ConstI64(0)` when their uses
//! are redirected), so the block keeps its length and [`ValueId`]
//! numbering. Run [`crate::dce::run`] afterwards to delete the placeholders.
//!
//! ## Aliasing rules
//!
//! - Two accesses alias for forwarding only if they use the same base
//!   [`ValueId`] and the same `imm`. Different values that would compute the
//!   same address at run time are not matched; CSE runs first so that equal
//!   address computations share a `ValueId`.
//! - Every `Store` forgets all earlier stores, because without range
//!   analysis any store may alias any other.
//! - A forwarded load can no longer fault. The pass assumes that a load from
//!   an address and width that a preceding store wrote successfully would
//!   also succeed.

use crate::ir::{Block, IrOp, LoadKind, StoreSize, Terminator, ValueId};
use std::collections::HashMap;

/// Run CSE and store-to-load forwarding on `block` in place.
///
/// Rewrites operands of every op, the terminator, and
/// [`live_out`](Block::live_out). Leaves `ConstI64(0)` placeholders that
/// [`crate::dce::run`] removes.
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
            | IrOp::Add(_, _) | IrOp::Sub(_, _)
            | IrOp::And(_, _) | IrOp::Or(_, _) | IrOp::Xor(_, _)
            | IrOp::AddI(_, _) | IrOp::AndI(_, _) | IrOp::OrI(_, _) | IrOp::XorI(_, _)
            | IrOp::SltS(_, _) | IrOp::SltU(_, _)
            | IrOp::SltIS(_, _) | IrOp::SltIU(_, _)
            | IrOp::Sll(_, _) | IrOp::Srl(_, _) | IrOp::Sra(_, _)
            | IrOp::SllI(_, _) | IrOp::SrlI(_, _) | IrOp::SraI(_, _)
            | IrOp::SllW(_, _) | IrOp::SrlW(_, _) | IrOp::SraW(_, _)
            | IrOp::SllIW(_, _) | IrOp::SrlIW(_, _) | IrOp::SraIW(_, _)
            | IrOp::AddIW(_, _) | IrOp::AddW(_, _) | IrOp::SubW(_, _)
            | IrOp::Mul(_, _) | IrOp::Mulh(_, _) | IrOp::Mulhsu(_, _) | IrOp::Mulhu(_, _)
            | IrOp::Div(_, _) | IrOp::Divu(_, _) | IrOp::Rem(_, _) | IrOp::Remu(_, _)
            | IrOp::MulW(_, _) | IrOp::DivW(_, _) | IrOp::DivuW(_, _)
            | IrOp::RemW(_, _) | IrOp::RemuW(_, _) => {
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
                    && let Some(forward) = forward_store(stored_size, kind, stored_val)
                {
                    match forward {
                        // `sd` → `ld`: the loaded value is the stored value.
                        Forward::Value(v) => {
                            remap[i] = v;
                            block.ops[i] = IrOp::ConstI64(0);
                        }
                        // Narrower widths: this position now computes the
                        // load's extension of the stored value's low bytes.
                        Forward::Extend(op) => block.ops[i] = op,
                    }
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
/// width? The pass only forwards exact-size matches; mixed widths fall
/// through to the helper.
/// How a forwarded load is replaced.
enum Forward {
    /// The load's value is exactly `ValueId`.
    Value(ValueId),
    /// The load's value is computed by this single pure op on the stored
    /// value.
    Extend(IrOp),
}

/// Replacement for a load of `loaded` from the bytes written by a store of
/// `stored` with value `val`, or `None` if the pass does not forward this
/// pair. The load sees only the stored value's low bytes, extended per the
/// load kind. Mixed widths and the sign-extending byte and halfword loads
/// (which would need two ops) are not forwarded.
fn forward_store(stored: StoreSize, loaded: LoadKind, val: ValueId) -> Option<Forward> {
    Some(match (stored, loaded) {
        (StoreSize::D, LoadKind::I64) => Forward::Value(val),
        // `addiw rd, rs, 0` = sign-extend the low 32 bits.
        (StoreSize::W, LoadKind::I32) => Forward::Extend(IrOp::AddIW(val, 0)),
        (StoreSize::W, LoadKind::U32) => Forward::Extend(IrOp::AndI(val, 0xffff_ffff)),
        (StoreSize::H, LoadKind::U16) => Forward::Extend(IrOp::AndI(val, 0xffff)),
        (StoreSize::B, LoadKind::U8) => Forward::Extend(IrOp::AndI(val, 0xff)),
        _ => return None,
    })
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

        // ALU completion.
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
    use crate::ir::{Cond, IrOp, LoadKind, StoreSize, Terminator};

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

    /// shifts in the IR get the same CSE treatment as adds.
    /// Two `SrlI(x, 12)` ops with the same SSA source canonicalize
    /// to a single value.
    #[test]
    fn cse_dedupes_equivalent_shift_imm() {
        let mut b = empty_block();
        let x = b.push(IrOp::ReadXreg(5));
        let a = b.push(IrOp::SrlI(x, 12));
        let c = b.push(IrOp::SrlI(x, 12));
        b.live_out.push((6, a));
        b.live_out.push((7, c));
        run(&mut b);
        assert_eq!(b.live_out[0].1, b.live_out[1].1);
    }

    /// multiply by the same register pair dedupes.
    #[test]
    fn cse_dedupes_equivalent_mul() {
        let mut b = empty_block();
        let x = b.push(IrOp::ReadXreg(1));
        let y = b.push(IrOp::ReadXreg(2));
        let a = b.push(IrOp::Mul(x, y));
        let c = b.push(IrOp::Mul(x, y));
        b.live_out.push((3, a));
        b.live_out.push((4, c));
        run(&mut b);
        assert_eq!(b.live_out[0].1, b.live_out[1].1);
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

    fn store_then_load(size: StoreSize, kind: LoadKind) -> (Block, ValueId, ValueId) {
        let mut b = empty_block();
        let sp = b.push(IrOp::ReadXreg(2));
        let v = b.push(IrOp::ReadXreg(1));
        b.push(IrOp::Store { base: sp, val: v, imm: 0, size, pc: 0x1000, retired_before: 0 });
        let loaded = b.push(IrOp::Load { base: sp, imm: 0, kind, pc: 0x1004, retired_before: 1 });
        b.live_out.push((10, loaded));
        run(&mut b);
        (b, v, loaded)
    }

    #[test]
    fn narrow_forwarding_applies_the_load_extension() {
        // sw v, 0(sp); lw 0(sp) must yield sext32(v), not v itself.
        let (b, v, loaded) = store_then_load(StoreSize::W, LoadKind::I32);
        assert_eq!(b.live_out[0].1, loaded);
        assert_eq!(b.ops[loaded.idx()], IrOp::AddIW(v, 0));

        let (b, v, loaded) = store_then_load(StoreSize::W, LoadKind::U32);
        assert_eq!(b.ops[loaded.idx()], IrOp::AndI(v, 0xffff_ffff));
        let (b, v, loaded) = store_then_load(StoreSize::H, LoadKind::U16);
        assert_eq!(b.ops[loaded.idx()], IrOp::AndI(v, 0xffff));
        let (b, v, loaded) = store_then_load(StoreSize::B, LoadKind::U8);
        assert_eq!(b.ops[loaded.idx()], IrOp::AndI(v, 0xff));
    }

    #[test]
    fn sign_extending_byte_and_halfword_loads_are_not_forwarded() {
        for (size, kind) in [(StoreSize::B, LoadKind::I8), (StoreSize::H, LoadKind::I16)] {
            let (b, _, loaded) = store_then_load(size, kind);
            assert!(matches!(b.ops[loaded.idx()], IrOp::Load { .. }));
        }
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
