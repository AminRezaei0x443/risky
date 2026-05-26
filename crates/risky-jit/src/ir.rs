//! Minimal per-block SSA IR for the JIT optimizer tier (M8.3).
//!
//! Each block is a linear list of [`IrOp`]s followed by a [`Terminator`].
//! A `ValueId` is just the index of the op that produces it — no
//! separate value table, no phi nodes (basic blocks are linear). Future
//! passes (DCE, CSE, load-fwd) walk `Block::ops` and rewrite in place.
//!
//! The IR currently covers the *pure ALU* subset of RV64I — enough to
//! exercise the lowering and codegen architecture end-to-end. Memory,
//! JALR, fused jumps, and the self-loop shape extend the surface in
//! follow-up sub-steps.
//!
//! Naming convention: variants named after the host operation (`Add`,
//! `Sub`, `SltS`, …), not the guest mnemonic. The lowering pass
//! [`crate::lower`] maps RISC-V `Instr` → IR; the backend `compile_ir`
//! maps IR → host asm. Both sides reason in terms of `IrOp`.

use crate::aarch64::Cond;

/// A single SSA-form value, identified by its position in
/// [`Block::ops`]. `ValueId(N)` refers to `block.ops[N]`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ValueId(pub u16);

impl ValueId {
    #[inline]
    pub fn idx(self) -> usize {
        self.0 as usize
    }
}

/// One SSA operation. Each op produces exactly one value, addressable
/// via its `ValueId` (= its index in [`Block::ops`]). Side-effecting
/// ops (currently only `ReadXreg`) cannot be dropped by DCE; pure ops
/// can.
#[derive(Copy, Clone, Debug)]
pub enum IrOp {
    /// Read `cpu.xregs[r]` into an SSA value. The lowering pass emits
    /// one `ReadXreg(r)` the first time guest reg `r` is read in the
    /// block; subsequent reads of the same guest reg reuse the same
    /// `ValueId` (or a later writer's `ValueId`).
    ReadXreg(u8),

    /// Materialize a 64-bit constant. Used for LUI, AUIPC,
    /// FusedLuiAddi, FusedAuipcAddi, and any constant folding the
    /// lowering pass performs at IR-construction time.
    ConstI64(i64),

    /// Pure binary ALU (no side effects, no faults). Both operands
    /// are SSA values; the produced value is the result.
    Add(ValueId, ValueId),
    Sub(ValueId, ValueId),
    And(ValueId, ValueId),
    Or(ValueId, ValueId),
    Xor(ValueId, ValueId),

    /// ALU with one immediate operand. Immediate stays in-IR so the
    /// backend can pick the right `add`/`sub`/`mov+add` host
    /// encoding without re-decoding the original guest instruction.
    AddI(ValueId, i64),
    AndI(ValueId, i64),
    OrI(ValueId, i64),
    XorI(ValueId, i64),

    /// Set-less-than. Produces 0 or 1 in an `I64` slot.
    SltS(ValueId, ValueId),
    SltU(ValueId, ValueId),
    SltIS(ValueId, i64),
    SltIU(ValueId, i64),
}

impl IrOp {
    /// True iff this op can be eliminated when nothing reads its value.
    /// `ReadXreg` is technically a pure load from architectural state,
    /// but flagging it impure keeps the M8.3 DCE simple — we only drop
    /// arithmetic that nothing consumes. A later pass can hoist
    /// `ReadXreg`s and DCE unused ones too.
    #[must_use]
    pub fn is_pure(self) -> bool {
        matches!(
            self,
            IrOp::ConstI64(_)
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
                | IrOp::SltIU(_, _)
        )
    }

    /// Iterate this op's value operands. Used by liveness analysis and
    /// future passes. Immediates and constants are *not* yielded.
    pub fn value_operands(self) -> impl Iterator<Item = ValueId> {
        let mut out: [Option<ValueId>; 2] = [None, None];
        match self {
            IrOp::ReadXreg(_) | IrOp::ConstI64(_) => {}
            IrOp::Add(a, b)
            | IrOp::Sub(a, b)
            | IrOp::And(a, b)
            | IrOp::Or(a, b)
            | IrOp::Xor(a, b)
            | IrOp::SltS(a, b)
            | IrOp::SltU(a, b) => {
                out[0] = Some(a);
                out[1] = Some(b);
            }
            IrOp::AddI(a, _)
            | IrOp::AndI(a, _)
            | IrOp::OrI(a, _)
            | IrOp::XorI(a, _)
            | IrOp::SltIS(a, _)
            | IrOp::SltIU(a, _) => {
                out[0] = Some(a);
            }
        }
        out.into_iter().flatten()
    }
}

/// Block-end action. Always at the tail of [`Block::ops`] — never in
/// the middle.
#[derive(Copy, Clone, Debug)]
pub enum Terminator {
    /// Direct conditional branch. The two SSA values are compared with
    /// `cond`; on taken, control flows to `taken_pc`; on fall-through,
    /// `fall_pc`. Both targets emit linking-exit sites.
    Branch {
        cond: Cond,
        lhs: ValueId,
        rhs: ValueId,
        taken_pc: u64,
        fall_pc: u64,
    },
    /// Unconditional jump to a constant target (Jal with rd = x0, or
    /// Jal-with-link where the link write is recorded as a live-out).
    Jump { target_pc: u64 },
}

/// One block of IR: a sequence of ops, the set of guest x-registers
/// that need to be flushed at exit, and the terminator.
#[derive(Debug)]
pub struct Block {
    /// Guest PC at block entry. Used by `Auipc`/branch lowering.
    pub start_pc: u64,
    /// Guest PC of the byte *just past* the last instruction in the
    /// block — the fall-through PC for the terminator.
    pub end_pc: u64,
    /// Number of guest instructions in this block (used for instret).
    pub instr_count: u32,
    /// Linear SSA list. `ValueId(i)` refers to `ops[i]`.
    pub ops: Vec<IrOp>,
    /// `(xreg_idx, value)` pairs to write back to `cpu.xregs` at the
    /// block exit. Only the *last* SSA value defined for each guest
    /// reg appears — the lowering pass overwrites the map on each
    /// write, and the live-out list is a snapshot at block end.
    pub live_out: Vec<(u8, ValueId)>,
    pub terminator: Terminator,
}

impl Block {
    /// Push an op and return its newly-allocated `ValueId`.
    pub fn push(&mut self, op: IrOp) -> ValueId {
        let id = ValueId(u16::try_from(self.ops.len()).expect("ir block overflow"));
        self.ops.push(op);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_id_round_trip() {
        let v = ValueId(7);
        assert_eq!(v.idx(), 7);
    }

    #[test]
    fn purity_flags() {
        assert!(IrOp::ConstI64(42).is_pure());
        assert!(IrOp::Add(ValueId(0), ValueId(1)).is_pure());
        assert!(IrOp::AddI(ValueId(0), 7).is_pure());
        assert!(!IrOp::ReadXreg(5).is_pure());
    }

    #[test]
    fn value_operands_enumeration() {
        let ops: Vec<ValueId> = IrOp::Add(ValueId(3), ValueId(4)).value_operands().collect();
        assert_eq!(ops, vec![ValueId(3), ValueId(4)]);

        let ops: Vec<ValueId> = IrOp::AddI(ValueId(2), 99).value_operands().collect();
        assert_eq!(ops, vec![ValueId(2)]);

        let ops: Vec<ValueId> = IrOp::ConstI64(0).value_operands().collect();
        assert!(ops.is_empty());

        let ops: Vec<ValueId> = IrOp::ReadXreg(1).value_operands().collect();
        assert!(ops.is_empty());
    }

    #[test]
    fn block_push_returns_sequential_ids() {
        let mut b = Block {
            start_pc: 0x1000,
            end_pc: 0x1010,
            instr_count: 0,
            ops: Vec::new(),
            live_out: Vec::new(),
            terminator: Terminator::Jump { target_pc: 0x1010 },
        };
        let a = b.push(IrOp::ConstI64(1));
        let c = b.push(IrOp::ConstI64(2));
        let s = b.push(IrOp::Add(a, c));
        assert_eq!(a, ValueId(0));
        assert_eq!(c, ValueId(1));
        assert_eq!(s, ValueId(2));
        assert!(matches!(b.ops[s.idx()], IrOp::Add(_, _)));
    }
}
