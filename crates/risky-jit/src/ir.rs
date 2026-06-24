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

/// Architecture-neutral branch condition codes used by the IR.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum Cond {
    EQ = 0b0000,
    NE = 0b0001,
    /// Unsigned greater-than-or-equal.
    HS = 0b0010,
    /// Unsigned less-than.
    LO = 0b0011,
    /// Unsigned greater-than.
    HI = 0b1000,
    /// Unsigned less-than-or-equal.
    LS = 0b1001,
    MI = 0b0100,
    PL = 0b0101,
    /// Overflow / NaN-unordered.
    VS = 0b0110,
    GE = 0b1010,
    LT = 0b1011,
    GT = 0b1100,
    LE = 0b1101,
    AL = 0b1110,
}

/// Load size + signedness, matching the RV64I `Lb/Lh/Lw/Ld/Lbu/Lhu/Lwu`
/// shape. Mirrored in the codegen-side `LoadKind` (kept separate so the
/// IR can stand alone if its backend gets factored out).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum LoadKind {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
}

/// Store size, matching `Sb/Sh/Sw/Sd`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum StoreSize {
    B,
    H,
    W,
    D,
}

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
///
/// `Hash + Eq` derived for the CSE pass's hash table — two ops hash
/// the same iff their discriminant + operand `ValueId`s + immediates
/// match, which is exactly the SSA-value equivalence we want.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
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

    // ---- M10.7 ALU completion in IR (mirrors the M10.1 direct-emit
    // surface). Shifts, W-form ALU, M-extension. All are pure.
    //
    /// 64-bit shift left by register (low 6 bits of `b` are the shamt).
    Sll(ValueId, ValueId),
    /// 64-bit logical shift right by register.
    Srl(ValueId, ValueId),
    /// 64-bit arithmetic shift right by register.
    Sra(ValueId, ValueId),
    /// 64-bit shift left by immediate shamt (0..=63).
    SllI(ValueId, u8),
    /// 64-bit logical shift right by immediate shamt.
    SrlI(ValueId, u8),
    /// 64-bit arithmetic shift right by immediate shamt.
    SraI(ValueId, u8),

    /// W-form (32-bit) shift left by register. Result sign-extended
    /// to 64 bits per RV64 spec.
    SllW(ValueId, ValueId),
    SrlW(ValueId, ValueId),
    SraW(ValueId, ValueId),
    /// W-form shifts by immediate (shamt 0..=31).
    SllIW(ValueId, u8),
    SrlIW(ValueId, u8),
    SraIW(ValueId, u8),

    /// W-form ALU. `AddIW` is the I-type form; `AddW`/`SubW` are R-type.
    AddIW(ValueId, i64),
    AddW(ValueId, ValueId),
    SubW(ValueId, ValueId),

    /// M-extension. `Mulh*` produce the high 64 bits of the 128-bit
    /// product; `Mul` produces the low 64.
    Mul(ValueId, ValueId),
    Mulh(ValueId, ValueId),
    Mulhsu(ValueId, ValueId),
    Mulhu(ValueId, ValueId),
    Div(ValueId, ValueId),
    Divu(ValueId, ValueId),
    Rem(ValueId, ValueId),
    Remu(ValueId, ValueId),

    /// M-extension W-form. Result sign-extended.
    MulW(ValueId, ValueId),
    DivW(ValueId, ValueId),
    DivuW(ValueId, ValueId),
    RemW(ValueId, ValueId),
    RemuW(ValueId, ValueId),

    /// Guest memory load. `base + imm` is the effective guest address;
    /// `kind` picks size + signedness. `pc` is the guest PC of the
    /// originating instruction (used for precise-fault reporting via
    /// `cpu.pending_trap`). `retired_before` is the count of guest
    /// instructions fully retired *before* this load — the backend
    /// pre-bumps `cpu.instret` up to that count so a fault reports
    /// the correct retired figure.
    Load {
        base: ValueId,
        imm: i64,
        kind: LoadKind,
        pc: u64,
        retired_before: u32,
    },

    /// Guest memory store. Same shape as `Load` plus the value to
    /// write. Stores are side-effecting (see [`Self::has_side_effects`])
    /// so DCE pins them live regardless of consumer reach. They still
    /// produce a `ValueId` (uniformity makes the allocator simpler) —
    /// that value just dies at its own def.
    Store {
        base: ValueId,
        val: ValueId,
        imm: i64,
        size: StoreSize,
        pc: u64,
        retired_before: u32,
    },
}

impl IrOp {
    /// True iff this op is observably side-effect-free *beyond* its
    /// produced value. DCE may drop pure ops with no consumer; impure
    /// ops are pinned live regardless (a `Store` writes guest memory;
    /// a `Load` may fault; a `ReadXreg` is technically pure but kept
    /// out of "purely droppable" to keep the M8.3 DCE simple).
    ///
    /// Note: a future pass may want to distinguish `ReadXreg`
    /// (DCE-able, no fault) from `Load` (potential fault) and
    /// `Store` (observable state change). For M8.3.1 onward, we only
    /// need a yes/no flag.
    #[must_use]
    pub fn is_pure(self) -> bool {
        matches!(
            self,
            IrOp::ConstI64(_)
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
                | IrOp::RemW(_, _) | IrOp::RemuW(_, _)
        )
    }

    /// True iff this op writes guest-visible state OR may trap. DCE
    /// must keep these regardless of whether their value has a
    /// consumer (e.g. a `Store rd, off(rs1)`'s "value" is unused, but
    /// the write must still happen). Load is included because a
    /// fault is observable through `cpu.pending_trap`.
    #[must_use]
    pub fn has_side_effects(self) -> bool {
        matches!(self, IrOp::Load { .. } | IrOp::Store { .. })
    }

    /// Iterate this op's value operands. Used by liveness analysis and
    /// future passes. Immediates and constants are *not* yielded.
    pub fn value_operands(self) -> impl Iterator<Item = ValueId> {
        let mut out: [Option<ValueId>; 2] = [None, None];
        match self {
            IrOp::ReadXreg(_) | IrOp::ConstI64(_) => {}
            // Binary ops with two ValueId operands.
            IrOp::Add(a, b) | IrOp::Sub(a, b)
            | IrOp::And(a, b) | IrOp::Or(a, b) | IrOp::Xor(a, b)
            | IrOp::SltS(a, b) | IrOp::SltU(a, b)
            | IrOp::Sll(a, b) | IrOp::Srl(a, b) | IrOp::Sra(a, b)
            | IrOp::SllW(a, b) | IrOp::SrlW(a, b) | IrOp::SraW(a, b)
            | IrOp::AddW(a, b) | IrOp::SubW(a, b)
            | IrOp::Mul(a, b) | IrOp::Mulh(a, b)
            | IrOp::Mulhsu(a, b) | IrOp::Mulhu(a, b)
            | IrOp::Div(a, b) | IrOp::Divu(a, b)
            | IrOp::Rem(a, b) | IrOp::Remu(a, b)
            | IrOp::MulW(a, b) | IrOp::DivW(a, b) | IrOp::DivuW(a, b)
            | IrOp::RemW(a, b) | IrOp::RemuW(a, b) => {
                out[0] = Some(a);
                out[1] = Some(b);
            }
            // Unary ops with one ValueId operand + an immediate / shamt.
            IrOp::AddI(a, _) | IrOp::AndI(a, _) | IrOp::OrI(a, _) | IrOp::XorI(a, _)
            | IrOp::SltIS(a, _) | IrOp::SltIU(a, _)
            | IrOp::SllI(a, _) | IrOp::SrlI(a, _) | IrOp::SraI(a, _)
            | IrOp::SllIW(a, _) | IrOp::SrlIW(a, _) | IrOp::SraIW(a, _)
            | IrOp::AddIW(a, _) => {
                out[0] = Some(a);
            }
            IrOp::Load { base, .. } => {
                out[0] = Some(base);
            }
            IrOp::Store { base, val, .. } => {
                out[0] = Some(base);
                out[1] = Some(val);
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
    /// Indirect jump (JALR) — target is `(rs1_val + imm) & ~1`,
    /// resolved at run time. The backend probes the per-CPU IBC for
    /// `target_pc`; on miss, returns to the runtime which resolves +
    /// refills the bucket. `link_pc` is written to `cpu.xregs[link_reg]`
    /// before the exit when `link_reg != 0`.
    Indirect {
        rs1: ValueId,
        imm: i64,
        link_reg: u8,
        link_pc: u64,
    },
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
