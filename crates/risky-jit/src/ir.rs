//! Single-block SSA intermediate representation used by the optimizing
//! paths of the baseline compiler.
//!
//! A [`Block`] is a list of [`IrOp`]s, a list of guest registers to write
//! back on exit, and one [`Terminator`]. Every op defines exactly one 64-bit
//! value, named by the [`ValueId`] equal to its index in [`Block::ops`].
//! Operands always refer to earlier ops. There is no control flow inside a
//! block, and no op reads or writes guest registers other than
//! [`IrOp::ReadXreg`] (reads) and [`Block::live_out`] (writes at exit).
//!
//! [`crate::lower`] builds blocks from decoded guest instructions;
//! [`crate::cse`] and [`crate::dce`] rewrite them in place; the host backend
//! (`x86_64::compile_ir_for` or `codegen::compile_ir_for`) emits code. Passes
//! must preserve stores, potential faults, and the write-back set.
//!
//! Backend coverage differs: the x86-64 backend rejects `Load`, `Store`,
//! `Mulh*`, all division and remainder ops, and [`Terminator::Indirect`]; the
//! AArch64 backend handles all of them. Rejected blocks fall back to direct
//! code generation.

/// Branch condition. The discriminants are the AArch64 `cond` field
/// encodings, so the AArch64 emitter uses them directly.
///
/// Lowering produces only [`EQ`](Self::EQ), [`NE`](Self::NE),
/// [`LT`](Self::LT), [`GE`](Self::GE), [`LO`](Self::LO), and
/// [`HS`](Self::HS) (from `beq`, `bne`, `blt`, `bge`, `bltu`, `bgeu`). The
/// x86-64 and Cranelift backends reject the other conditions.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum Cond {
    /// Equal.
    EQ = 0b0000,
    /// Not equal.
    NE = 0b0001,
    /// Unsigned greater-than-or-equal.
    HS = 0b0010,
    /// Unsigned less-than.
    LO = 0b0011,
    /// Unsigned greater-than.
    HI = 0b1000,
    /// Unsigned less-than-or-equal.
    LS = 0b1001,
    /// Negative (N flag set).
    MI = 0b0100,
    /// Positive or zero (N flag clear).
    PL = 0b0101,
    /// Overflow, or unordered after a floating-point compare.
    VS = 0b0110,
    /// Signed greater-than-or-equal.
    GE = 0b1010,
    /// Signed less-than.
    LT = 0b1011,
    /// Signed greater-than.
    GT = 0b1100,
    /// Signed less-than-or-equal.
    LE = 0b1101,
    /// Always.
    AL = 0b1110,
}

/// Width and extension of an [`IrOp::Load`]. The loaded value is extended
/// to 64 bits.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum LoadKind {
    /// 1 byte, sign-extended (`lb`).
    I8,
    /// 1 byte, zero-extended (`lbu`).
    U8,
    /// 2 bytes, sign-extended (`lh`).
    I16,
    /// 2 bytes, zero-extended (`lhu`).
    U16,
    /// 4 bytes, sign-extended (`lw`).
    I32,
    /// 4 bytes, zero-extended (`lwu`).
    U32,
    /// 8 bytes (`ld`).
    I64,
}

/// Width of an [`IrOp::Store`]. The low bytes of the stored value are
/// written.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum StoreSize {
    /// 1 byte (`sb`).
    B,
    /// 2 bytes (`sh`).
    H,
    /// 4 bytes (`sw`).
    W,
    /// 8 bytes (`sd`).
    D,
}

/// Name of the value defined by `block.ops[N]`, where `N` is the wrapped
/// index.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ValueId(pub u16);

impl ValueId {
    /// Index of the defining op in [`Block::ops`].
    #[inline]
    pub fn idx(self) -> usize {
        self.0 as usize
    }
}

/// One operation. Each op defines one 64-bit value, named by its index in
/// [`Block::ops`].
///
/// Unless stated otherwise, operands and results are 64-bit integers,
/// arithmetic wraps, and immediates are already sign-extended to `i64`.
/// `W` forms operate on the low 32 bits and sign-extend the 32-bit result to
/// 64 bits, as RV64 does. Shift amounts use the low 6 bits of the operand
/// (low 5 bits for `W` forms).
///
/// Only [`Load`](Self::Load) and [`Store`](Self::Store) have side effects
/// ([`has_side_effects`](Self::has_side_effects)); DCE keeps them even when
/// their value is unused and may remove any other unused op. Division and
/// remainder never trap and follow RISC-V results for a zero divisor and
/// signed overflow.
///
/// `Eq` and `Hash` compare the variant, operand `ValueId`s, and immediates;
/// CSE relies on this.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum IrOp {
    /// Value of guest register `x{r}` (`cpu.xregs[r]`) at block entry. `r` is
    /// in `1..32`. Lowering emits at most one per register, the first time
    /// the block reads it before writing it; reads of `x0` lower to
    /// `ConstI64(0)` instead.
    ReadXreg(u8),

    /// The constant. Lowering uses it for `lui`, `auipc`, the fused
    /// constant forms, `x0` reads, and link-register values. CSE and load
    /// forwarding also leave `ConstI64(0)` placeholders in place of removed
    /// ops for DCE to delete.
    ConstI64(i64),

    /// `a + b`.
    Add(ValueId, ValueId),
    /// `a - b`.
    Sub(ValueId, ValueId),
    /// `a & b`.
    And(ValueId, ValueId),
    /// `a | b`.
    Or(ValueId, ValueId),
    /// `a ^ b`.
    Xor(ValueId, ValueId),

    /// `a + imm` (`addi`).
    AddI(ValueId, i64),
    /// `a & imm` (`andi`).
    AndI(ValueId, i64),
    /// `a | imm` (`ori`).
    OrI(ValueId, i64),
    /// `a ^ imm` (`xori`).
    XorI(ValueId, i64),

    /// 1 if `a < b` as signed integers, else 0 (`slt`).
    SltS(ValueId, ValueId),
    /// 1 if `a < b` as unsigned integers, else 0 (`sltu`).
    SltU(ValueId, ValueId),
    /// 1 if `a < imm` as signed integers, else 0 (`slti`).
    SltIS(ValueId, i64),
    /// 1 if `a < imm as u64` as unsigned integers, else 0 (`sltiu`).
    SltIU(ValueId, i64),

    /// `a << (b & 63)` (`sll`).
    Sll(ValueId, ValueId),
    /// `a >> (b & 63)`, logical (`srl`).
    Srl(ValueId, ValueId),
    /// `a >> (b & 63)`, arithmetic (`sra`).
    Sra(ValueId, ValueId),
    /// `a << shamt`, with `shamt` in `0..=63` (`slli`).
    SllI(ValueId, u8),
    /// `a >> shamt`, logical, with `shamt` in `0..=63` (`srli`).
    SrlI(ValueId, u8),
    /// `a >> shamt`, arithmetic, with `shamt` in `0..=63` (`srai`).
    SraI(ValueId, u8),

    /// Low 32 bits of `a` shifted left by `b & 31`, sign-extended (`sllw`).
    SllW(ValueId, ValueId),
    /// Low 32 bits of `a` shifted right logically by `b & 31`,
    /// sign-extended (`srlw`).
    SrlW(ValueId, ValueId),
    /// Low 32 bits of `a` shifted right arithmetically by `b & 31`,
    /// sign-extended (`sraw`).
    SraW(ValueId, ValueId),
    /// `W` form of [`SllI`](Self::SllI), with `shamt` in `0..=31`
    /// (`slliw`).
    SllIW(ValueId, u8),
    /// `W` form of [`SrlI`](Self::SrlI), with `shamt` in `0..=31`
    /// (`srliw`).
    SrlIW(ValueId, u8),
    /// `W` form of [`SraI`](Self::SraI), with `shamt` in `0..=31`
    /// (`sraiw`).
    SraIW(ValueId, u8),

    /// Low 32 bits of `a + imm`, sign-extended (`addiw`).
    AddIW(ValueId, i64),
    /// Low 32 bits of `a + b`, sign-extended (`addw`).
    AddW(ValueId, ValueId),
    /// Low 32 bits of `a - b`, sign-extended (`subw`).
    SubW(ValueId, ValueId),

    /// Low 64 bits of `a * b` (`mul`).
    Mul(ValueId, ValueId),
    /// High 64 bits of the signed 128-bit product (`mulh`).
    Mulh(ValueId, ValueId),
    /// High 64 bits of the product of signed `a` and unsigned `b`
    /// (`mulhsu`).
    Mulhsu(ValueId, ValueId),
    /// High 64 bits of the unsigned 128-bit product (`mulhu`).
    Mulhu(ValueId, ValueId),
    /// Signed `a / b`, rounding toward zero (`div`). `b == 0` gives -1;
    /// `i64::MIN / -1` gives `i64::MIN`.
    Div(ValueId, ValueId),
    /// Unsigned `a / b` (`divu`). `b == 0` gives `u64::MAX`.
    Divu(ValueId, ValueId),
    /// Signed remainder with the sign of `a` (`rem`). `b == 0` gives `a`;
    /// `i64::MIN % -1` gives 0.
    Rem(ValueId, ValueId),
    /// Unsigned remainder (`remu`). `b == 0` gives `a`.
    Remu(ValueId, ValueId),

    /// Low 32 bits of `a * b`, sign-extended (`mulw`).
    MulW(ValueId, ValueId),
    /// [`Div`](Self::Div) on the low 32 bits, sign-extended (`divw`).
    DivW(ValueId, ValueId),
    /// [`Divu`](Self::Divu) on the low 32 bits, sign-extended (`divuw`).
    DivuW(ValueId, ValueId),
    /// [`Rem`](Self::Rem) on the low 32 bits, sign-extended (`remw`).
    RemW(ValueId, ValueId),
    /// [`Remu`](Self::Remu) on the low 32 bits, sign-extended (`remuw`).
    RemuW(ValueId, ValueId),

    /// Guest memory read at `base + imm`; the value is the loaded data
    /// extended per `kind`. May fault.
    Load {
        /// Base address value.
        base: ValueId,
        /// Signed offset added to `base` (wrapping).
        imm: i64,
        /// Access width and extension.
        kind: LoadKind,
        /// Guest PC of the load instruction, reported in the trap if the
        /// access faults.
        pc: u64,
        /// Guest instructions in this block that retire before this load.
        /// On a fault the backend adds this count to `cpu.instret`.
        retired_before: u32,
    },

    /// Guest memory write of the low bytes of `val` to `base + imm`. May
    /// fault. Its own value is unspecified and has no consumers.
    Store {
        /// Base address value.
        base: ValueId,
        /// Value to store.
        val: ValueId,
        /// Signed offset added to `base` (wrapping).
        imm: i64,
        /// Access width.
        size: StoreSize,
        /// Guest PC of the store instruction, reported in the trap if the
        /// access faults.
        pc: u64,
        /// Guest instructions in this block that retire before this store.
        /// On a fault the backend adds this count to `cpu.instret`.
        retired_before: u32,
    },
}

impl IrOp {
    /// Returns `true` for the arithmetic ops and `ConstI64`: ops whose
    /// result depends only on their operands and immediates.
    ///
    /// Returns `false` for `ReadXreg`, `Load`, and `Store`. `ReadXreg` has no
    /// side effect but is excluded because its result depends on guest
    /// state. The passes in this crate do not call this function: DCE uses
    /// [`has_side_effects`](Self::has_side_effects) and CSE matches variants
    /// directly.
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

    /// Returns `true` for `Load` and `Store`: ops that may fault or write
    /// guest memory. DCE keeps these even when nothing uses their value.
    #[must_use]
    pub fn has_side_effects(self) -> bool {
        matches!(self, IrOp::Load { .. } | IrOp::Store { .. })
    }

    /// The op's [`ValueId`] operands, in field order (at most two).
    /// Immediates, register numbers, and PCs are not included.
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

/// How control leaves a [`Block`]. Evaluated after the [`Block::live_out`]
/// write-back.
#[derive(Copy, Clone, Debug)]
pub enum Terminator {
    /// Conditional branch: continue at `taken_pc` if `lhs cond rhs` holds,
    /// else at `fall_pc`. Both exits are linkable.
    Branch {
        /// Comparison applied as `lhs cond rhs`.
        cond: Cond,
        /// Left operand.
        lhs: ValueId,
        /// Right operand.
        rhs: ValueId,
        /// Guest PC when the condition holds.
        taken_pc: u64,
        /// Guest PC when it does not.
        fall_pc: u64,
    },
    /// Unconditional jump to a constant guest PC (`jal`, or fused
    /// `auipc`+`jalr`). Any link-register write is already in
    /// [`Block::live_out`].
    Jump {
        /// Guest PC to continue at.
        target_pc: u64,
    },
    /// Indirect jump (`jalr`) to `(rs1 + imm) & !1`, computed at run time.
    /// The link-register write, if any, is already in [`Block::live_out`];
    /// `link_reg` and `link_pc` repeat it for backends that need them.
    /// The AArch64 backend probes `cpu.ibc` and tail-calls on a hit; the
    /// x86-64 and Cranelift IR backends reject this terminator.
    Indirect {
        /// Base address value.
        rs1: ValueId,
        /// Signed offset added to `rs1`.
        imm: i64,
        /// Guest link register (`rd`); 0 for none.
        link_reg: u8,
        /// Return address written to `link_reg` (the PC after the jump).
        link_pc: u64,
    },
}

/// One guest basic block in IR form.
#[derive(Debug)]
pub struct Block {
    /// Guest PC of the first instruction.
    pub start_pc: u64,
    /// Guest PC immediately after the block's last instruction (its
    /// terminator).
    pub end_pc: u64,
    /// Guest instructions retired when the block runs to completion,
    /// including the terminator; a fused pair counts as 2. Added to
    /// `cpu.instret` at exit.
    pub instr_count: u32,
    /// Ops in execution order. `ValueId(i)` names `ops[i]`.
    pub ops: Vec<IrOp>,
    /// `(register, value)` pairs written to `cpu.xregs[register]` before
    /// the terminator. Each register in `1..32` appears at most once, with
    /// its final value; registers not listed keep their entry values.
    pub live_out: Vec<(u8, ValueId)>,
    /// How control leaves the block.
    pub terminator: Terminator,
}

impl Block {
    /// Append `op` to [`ops`](Self::ops) and return its [`ValueId`].
    ///
    /// # Panics
    ///
    /// Panics if the block already holds `u16::MAX + 1` ops.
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
