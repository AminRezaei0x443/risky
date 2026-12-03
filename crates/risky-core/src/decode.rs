//! Decoding of 32-bit RISC-V instruction words into [`Instr`].
//!
//! [`decode`] recognizes RV64I, M, A, F, D, Zicsr, and Zifencei, plus `MRET`,
//! `SRET`, and `WFI`. Compressed (C) instructions are expanded to their 32-bit
//! equivalents by [`crate::rvc::decompress`] before decoding. Encodings outside
//! this set decode as [`Instr::Illegal`].

#[cfg(doc)]
use crate::{Cpu64, Trap};

/// One decoded RISC-V instruction, as produced by [`decode`] or by the
/// predecoder's fusion pass.
///
/// # Conventions
///
/// - Register fields (`rd`, `rs1`, `rs2`, `rs3`) hold register indices in
///   `0..=31`. Each field's docs say whether it names an integer (`x`) or a
///   floating-point (`f`) register.
/// - In the variant descriptions, `rs1`, `rs2`, and `rs3` stand for the values
///   held in those registers, `pc` for the address of the instruction, and
///   `length` for its length in bytes (the `length` argument of
///   [`step_with_instr`](crate::step_with_instr)). Writes to `x0` are
///   discarded.
/// - Immediates are stored decoded: sign-extended to `i64`, and for jumps and
///   branches as a byte offset. Integer arithmetic wraps modulo 2^64.
/// - Memory accesses go through [`GuestMemory`](crate::GuestMemory). The
///   backend decides whether a misaligned access succeeds; a failed access
///   becomes one of the [`Trap`] variants.
///
/// # Implementation-defined behavior
///
/// - **Atomics.** There is a single hart, so `aq` and `rl` are ignored. LR, SC,
///   and AMO addresses must be naturally aligned; otherwise the instruction
///   traps before accessing memory, with [`Trap::MisalignedLoad`] for LR and
///   [`Trap::MisalignedStore`] for SC and AMOs. An AMO whose read fails traps
///   with [`Trap::LoadFault`]; one whose write fails traps with
///   [`Trap::StoreFault`].
/// - **CSRs.** Every CSR address is accepted, with no privilege or read-only
///   checks; see [`Cpu64::read_csr`] and [`Cpu64::write_csr`] for the
///   registers that are modeled. Writes to read-only counters are discarded
///   instead of trapping.
/// - **Floating point.** Every rounding mode is implemented, including the
///   dynamic mode, which reads `frm` when the instruction executes; an `frm`
///   of 5, 6, or 7 then traps with [`Trap::IllegalInstruction`].
///   Single-precision operands that are not NaN-boxed read as the canonical
///   NaN. NaN results of arithmetic, square root, min/max, FMA, and
///   `FCVT.S.D`/`FCVT.D.S` are the canonical NaN. Exception flags accrue into
///   [`Cpu64::fcsr`] as the spec requires, with tininess detected after
///   rounding.
/// - **Privileged instructions.** `MRET` and `SRET` only jump to `mepc` or
///   `sepc`; `WFI`, `FENCE`, and `FENCE.I` do nothing.
/// - **Fused variants** (`Fused*`) are produced only by
///   [`PredecodedRegion::from_bytes`](crate::PredecodedRegion::from_bytes),
///   never by [`decode`]. Each one replaces two adjacent 4-byte instructions,
///   has a `length` of 8, and adds 2 to `instret`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instr {
    // ---- U-type
    /// `LUI`: write `imm` to `rd`.
    Lui {
        /// Destination integer register index.
        rd: u8,
        /// Encoding bits 31:12 placed in bits 31:12, low 12 bits zero, sign-extended to 64 bits.
        imm: i64,
    },
    /// `AUIPC`: write `pc + imm` to `rd`.
    Auipc {
        /// Destination integer register index.
        rd: u8,
        /// Encoding bits 31:12 placed in bits 31:12, low 12 bits zero, sign-extended to 64 bits.
        imm: i64,
    },

    // ---- J-type
    /// `JAL`: write `pc + length` to `rd` and jump to `pc + imm`. If the target is odd (possible
    /// only when `pc` is odd), the step traps with [`Trap::MisalignedFetch`] after `rd` has been
    /// written.
    Jal {
        /// Link (destination) integer register index.
        rd: u8,
        /// Byte offset from `pc`: sign-extended and even, in `-1048576..=1048574`.
        imm: i64,
    },

    // ---- I-type jumps and loads
    /// `JALR`: jump to `rs1 + imm` with bit 0 cleared and write `pc + length` to `rd`. `rs1` is
    /// read before `rd` is written.
    Jalr {
        /// Link (destination) integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `LB`: load the byte at `rs1 + imm`, sign-extend it to 64 bits, and write it to `rd`.
    Lb {
        /// Destination integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `LH`: load the 16-bit value at `rs1 + imm`, sign-extend it to 64 bits, and write it to `rd`.
    Lh {
        /// Destination integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `LW`: load the 32-bit value at `rs1 + imm`, sign-extend it to 64 bits, and write it to `rd`.
    Lw {
        /// Destination integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `LD`: load the 64-bit value at `rs1 + imm` and write it to `rd`.
    Ld {
        /// Destination integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `LBU`: load the byte at `rs1 + imm`, zero-extend it to 64 bits, and write it to `rd`.
    Lbu {
        /// Destination integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `LHU`: load the 16-bit value at `rs1 + imm`, zero-extend it to 64 bits, and write it to
    /// `rd`.
    Lhu {
        /// Destination integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `LWU`: load the 32-bit value at `rs1 + imm`, zero-extend it to 64 bits, and write it to
    /// `rd`.
    Lwu {
        /// Destination integer register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },

    // ---- B-type
    /// `BEQ`: branch to `pc + imm` if `rs1 == rs2`.
    Beq {
        /// First compared integer register index.
        rs1: u8,
        /// Second compared integer register index.
        rs2: u8,
        /// Byte offset from `pc`: sign-extended and even, in `-4096..=4094`.
        imm: i64,
    },
    /// `BNE`: branch to `pc + imm` if `rs1 != rs2`.
    Bne {
        /// First compared integer register index.
        rs1: u8,
        /// Second compared integer register index.
        rs2: u8,
        /// Byte offset from `pc`: sign-extended and even, in `-4096..=4094`.
        imm: i64,
    },
    /// `BLT`: branch to `pc + imm` if `rs1 < rs2` as signed integers.
    Blt {
        /// First compared integer register index.
        rs1: u8,
        /// Second compared integer register index.
        rs2: u8,
        /// Byte offset from `pc`: sign-extended and even, in `-4096..=4094`.
        imm: i64,
    },
    /// `BGE`: branch to `pc + imm` if `rs1 >= rs2` as signed integers.
    Bge {
        /// First compared integer register index.
        rs1: u8,
        /// Second compared integer register index.
        rs2: u8,
        /// Byte offset from `pc`: sign-extended and even, in `-4096..=4094`.
        imm: i64,
    },
    /// `BLTU`: branch to `pc + imm` if `rs1 < rs2` as unsigned integers.
    Bltu {
        /// First compared integer register index.
        rs1: u8,
        /// Second compared integer register index.
        rs2: u8,
        /// Byte offset from `pc`: sign-extended and even, in `-4096..=4094`.
        imm: i64,
    },
    /// `BGEU`: branch to `pc + imm` if `rs1 >= rs2` as unsigned integers.
    Bgeu {
        /// First compared integer register index.
        rs1: u8,
        /// Second compared integer register index.
        rs2: u8,
        /// Byte offset from `pc`: sign-extended and even, in `-4096..=4094`.
        imm: i64,
    },

    // ---- S-type stores
    /// `SB`: store the low 8 bits of `rs2` at `rs1 + imm`.
    Sb {
        /// Base address integer register index.
        rs1: u8,
        /// Integer register index of the value to store.
        rs2: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `SH`: store the low 16 bits of `rs2` at `rs1 + imm`.
    Sh {
        /// Base address integer register index.
        rs1: u8,
        /// Integer register index of the value to store.
        rs2: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `SW`: store the low 32 bits of `rs2` at `rs1 + imm`.
    Sw {
        /// Base address integer register index.
        rs1: u8,
        /// Integer register index of the value to store.
        rs2: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `SD`: store `rs2` at `rs1 + imm`.
    Sd {
        /// Base address integer register index.
        rs1: u8,
        /// Integer register index of the value to store.
        rs2: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },

    // ---- I-type ALU (imm)
    /// `ADDI`: write `rs1 + imm` to `rd`.
    Addi {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `SLTI`: write 1 to `rd` if `rs1 < imm` as signed integers, otherwise 0.
    Slti {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `SLTIU`: write 1 to `rd` if `rs1 < imm` as unsigned integers, otherwise 0. `imm` is
    /// sign-extended before the unsigned comparison.
    Sltiu {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `XORI`: write `rs1 ^ imm` to `rd`.
    Xori {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `ORI`: write `rs1 | imm` to `rd`.
    Ori {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `ANDI`: write `rs1 & imm` to `rd`.
    Andi {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `SLLI`: write `rs1 << shamt` to `rd`.
    Slli {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Shift amount, in `0..=63`.
        shamt: u8,
    },
    /// `SRLI`: write `rs1 >> shamt` to `rd`, filling with zeros.
    Srli {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Shift amount, in `0..=63`.
        shamt: u8,
    },
    /// `SRAI`: write `rs1 >> shamt` to `rd`, filling with copies of bit 63.
    Srai {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Shift amount, in `0..=63`.
        shamt: u8,
    },

    // ---- I-type ALU (imm) RV64-only word
    /// `ADDIW`: add `imm` to the low 32 bits of `rs1` and write the 32-bit result, sign-extended to
    /// 64 bits, to `rd`.
    Addiw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `SLLIW`: shift the low 32 bits of `rs1` left by `shamt` and write the 32-bit result,
    /// sign-extended to 64 bits, to `rd`.
    Slliw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Shift amount, in `0..=31`.
        shamt: u8,
    },
    /// `SRLIW`: shift the low 32 bits of `rs1` right by `shamt`, filling with zeros, and write the
    /// 32-bit result, sign-extended to 64 bits, to `rd`.
    Srliw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Shift amount, in `0..=31`.
        shamt: u8,
    },
    /// `SRAIW`: shift the low 32 bits of `rs1` right by `shamt`, filling with copies of bit 31, and
    /// write the 32-bit result, sign-extended to 64 bits, to `rd`.
    Sraiw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Shift amount, in `0..=31`.
        shamt: u8,
    },

    // ---- R-type ALU
    /// `ADD`: write `rs1 + rs2` to `rd`.
    Add {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SUB`: write `rs1 - rs2` to `rd`.
    Sub {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SLL`: write `rs1 << (rs2 & 63)` to `rd`.
    Sll {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SLT`: write 1 to `rd` if `rs1 < rs2` as signed integers, otherwise 0.
    Slt {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SLTU`: write 1 to `rd` if `rs1 < rs2` as unsigned integers, otherwise 0.
    Sltu {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `XOR`: write `rs1 ^ rs2` to `rd`.
    Xor {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SRL`: write `rs1 >> (rs2 & 63)` to `rd`, filling with zeros.
    Srl {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SRA`: write `rs1 >> (rs2 & 63)` to `rd`, filling with copies of bit 63.
    Sra {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `OR`: write `rs1 | rs2` to `rd`.
    Or {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `AND`: write `rs1 & rs2` to `rd`.
    And {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },

    // ---- R-type ALU RV64-only word
    /// `ADDW`: add the low 32 bits of `rs1` and `rs2` and write the 32-bit result, sign-extended to
    /// 64 bits, to `rd`.
    Addw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SUBW`: subtract the low 32 bits of `rs2` from the low 32 bits of `rs1` and write the 32-bit
    /// result, sign-extended to 64 bits, to `rd`.
    Subw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SLLW`: shift the low 32 bits of `rs1` left by `rs2 & 31` and write the 32-bit result,
    /// sign-extended to 64 bits, to `rd`.
    Sllw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SRLW`: shift the low 32 bits of `rs1` right by `rs2 & 31`, filling with zeros, and write
    /// the 32-bit result, sign-extended to 64 bits, to `rd`.
    Srlw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `SRAW`: shift the low 32 bits of `rs1` right by `rs2 & 31`, filling with copies of bit 31,
    /// and write the 32-bit result, sign-extended to 64 bits, to `rd`.
    Sraw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },

    // ---- M extension
    /// `MUL`: write the low 64 bits of `rs1 * rs2` to `rd`.
    Mul {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `MULH`: write the high 64 bits of the 128-bit product of `rs1` and `rs2`, both signed, to
    /// `rd`.
    Mulh {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `MULHSU`: write the high 64 bits of the 128-bit product of signed `rs1` and unsigned `rs2`
    /// to `rd`.
    Mulhsu {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `MULHU`: write the high 64 bits of the 128-bit product of `rs1` and `rs2`, both unsigned, to
    /// `rd`.
    Mulhu {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `DIV`: write `rs1 / rs2` (signed, rounded toward zero) to `rd`. A zero divisor gives -1 and
    /// `i64::MIN / -1` gives `i64::MIN`; neither traps.
    Div {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `DIVU`: write `rs1 / rs2` (unsigned) to `rd`. A zero divisor gives `u64::MAX`.
    Divu {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `REM`: write the signed remainder of `rs1 / rs2`, which has the sign of `rs1`, to `rd`. A
    /// zero divisor gives `rs1`; `i64::MIN % -1` gives 0.
    Rem {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `REMU`: write `rs1 % rs2` (unsigned) to `rd`. A zero divisor gives `rs1`.
    Remu {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },

    // ---- M extension RV64-only word
    /// `MULW`: multiply the low 32 bits of `rs1` and `rs2` and write the low 32 bits of the
    /// product, sign-extended to 64 bits, to `rd`.
    Mulw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `DIVW`: divide the low 32 bits of `rs1` by the low 32 bits of `rs2` as signed integers and
    /// write the quotient, sign-extended to 64 bits, to `rd`. A zero divisor gives -1; `i32::MIN /
    /// -1` gives `i32::MIN`.
    Divw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `DIVUW`: divide the low 32 bits of `rs1` by the low 32 bits of `rs2` as unsigned integers
    /// and write the 32-bit quotient, sign-extended to 64 bits, to `rd`. A zero divisor gives
    /// `u64::MAX`.
    Divuw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `REMW`: write the signed remainder of the low 32 bits of `rs1` divided by the low 32 bits of
    /// `rs2`, sign-extended to 64 bits, to `rd`. A zero divisor gives the low 32 bits of `rs1`,
    /// sign-extended; `i32::MIN % -1` gives 0.
    Remw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },
    /// `REMUW`: write the unsigned remainder of the low 32 bits of `rs1` divided by the low 32 bits
    /// of `rs2`, sign-extended to 64 bits, to `rd`. A zero divisor gives the low 32 bits of `rs1`,
    /// sign-extended.
    Remuw {
        /// Destination integer register index.
        rd: u8,
        /// First source integer register index.
        rs1: u8,
        /// Second source integer register index.
        rs2: u8,
    },

    // ---- A extension. The `aq` and `rl` bits are ignored and not retained.
    /// `LR.W`: load the 32-bit value at `rs1`, write it sign-extended to `rd`, and set
    /// [`Cpu64::reservation`](crate::Cpu64::reservation) to that 4-byte range. Traps with
    /// [`Trap::MisalignedLoad`] if `rs1` is not a multiple of 4.
    LrW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
    },
    /// `LR.D`: load the 64-bit value at `rs1`, write it to `rd`, and set
    /// [`Cpu64::reservation`](crate::Cpu64::reservation) to that 8-byte range. Traps with
    /// [`Trap::MisalignedLoad`] if `rs1` is not a multiple of 8.
    LrD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
    },
    /// `SC.W`: if the reservation covers exactly the 4 bytes at `rs1`, store the low 32 bits of
    /// `rs2` there and write 0 to `rd`; otherwise write 1 to `rd` without accessing memory. The
    /// reservation is cleared unless the store faults. Traps with [`Trap::MisalignedStore`] if
    /// `rs1` is not a multiple of 4.
    ScW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the value to store.
        rs2: u8,
    },
    /// `SC.D`: if the reservation covers exactly the 8 bytes at `rs1`, store `rs2` there and write
    /// 0 to `rd`; otherwise write 1 to `rd` without accessing memory. The reservation is cleared
    /// unless the store faults. Traps with [`Trap::MisalignedStore`] if `rs1` is not a multiple of
    /// 8.
    ScD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the value to store.
        rs2: u8,
    },
    /// `AMOSWAP.W`: replace the 32-bit value at `rs1` with the low 32 bits of `rs2`, and write the
    /// old value, sign-extended to 64 bits, to `rd`.
    AmoSwapW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOSWAP.D`: replace the 64-bit value at `rs1` with `rs2`, and write the old value to `rd`.
    AmoSwapD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOADD.W`: replace the 32-bit value at `rs1` with its sum with the low 32 bits of `rs2`,
    /// and write the old value, sign-extended to 64 bits, to `rd`.
    AmoAddW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOADD.D`: replace the 64-bit value at `rs1` with its sum with `rs2`, and write the old
    /// value to `rd`.
    AmoAddD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOXOR.W`: replace the 32-bit value at `rs1` with its bitwise XOR with the low 32 bits of
    /// `rs2`, and write the old value, sign-extended to 64 bits, to `rd`.
    AmoXorW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOXOR.D`: replace the 64-bit value at `rs1` with its bitwise XOR with `rs2`, and write the
    /// old value to `rd`.
    AmoXorD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOAND.W`: replace the 32-bit value at `rs1` with its bitwise AND with the low 32 bits of
    /// `rs2`, and write the old value, sign-extended to 64 bits, to `rd`.
    AmoAndW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOAND.D`: replace the 64-bit value at `rs1` with its bitwise AND with `rs2`, and write the
    /// old value to `rd`.
    AmoAndD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOOR.W`: replace the 32-bit value at `rs1` with its bitwise OR with the low 32 bits of
    /// `rs2`, and write the old value, sign-extended to 64 bits, to `rd`.
    AmoOrW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOOR.D`: replace the 64-bit value at `rs1` with its bitwise OR with `rs2`, and write the
    /// old value to `rd`.
    AmoOrD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMIN.W`: replace the 32-bit value at `rs1` with the signed minimum of it and the low 32
    /// bits of `rs2`, and write the old value, sign-extended to 64 bits, to `rd`.
    AmoMinW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMIN.D`: replace the 64-bit value at `rs1` with the signed minimum of it and `rs2`, and
    /// write the old value to `rd`.
    AmoMinD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMAX.W`: replace the 32-bit value at `rs1` with the signed maximum of it and the low 32
    /// bits of `rs2`, and write the old value, sign-extended to 64 bits, to `rd`.
    AmoMaxW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMAX.D`: replace the 64-bit value at `rs1` with the signed maximum of it and `rs2`, and
    /// write the old value to `rd`.
    AmoMaxD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMINU.W`: replace the 32-bit value at `rs1` with the unsigned minimum of it and the low
    /// 32 bits of `rs2`, and write the old value, sign-extended to 64 bits, to `rd`.
    AmoMinuW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMINU.D`: replace the 64-bit value at `rs1` with the unsigned minimum of it and `rs2`,
    /// and write the old value to `rd`.
    AmoMinuD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMAXU.W`: replace the 32-bit value at `rs1` with the unsigned maximum of it and the low
    /// 32 bits of `rs2`, and write the old value, sign-extended to 64 bits, to `rd`.
    AmoMaxuW {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },
    /// `AMOMAXU.D`: replace the 64-bit value at `rs1` with the unsigned maximum of it and `rs2`,
    /// and write the old value to `rd`.
    AmoMaxuD {
        /// Destination integer register index.
        rd: u8,
        /// Integer register index holding the address.
        rs1: u8,
        /// Integer register index of the second operand.
        rs2: u8,
    },

    // ---- Fence / system
    /// `FENCE`: no-op. The `fm`, `pred`, `succ`, `rs1`, and `rd` fields are ignored.
    Fence,
    /// `FENCE.I`: no-op. It does not refresh [`Predecoded`](crate::Predecoded) slots.
    FenceI,
    /// `ECALL`: trap with [`Trap::EnvCall`], leaving `pc` and `instret` unchanged. The caller
    /// services the call and advances `pc`.
    Ecall,
    /// `EBREAK` (also produced by `C.EBREAK`): trap with [`Trap::Breakpoint`].
    Ebreak,
    /// `MRET`: jump to the value of the `mepc` CSR (`0x341`). No privilege mode, `mstatus` update,
    /// or alignment check is applied.
    Mret,
    /// `SRET`: jump to the value of the `sepc` CSR (`0x141`). No privilege mode, `sstatus` update,
    /// or alignment check is applied.
    Sret,
    /// `WFI`: no-op.
    Wfi,

    // ---- Zicsr
    /// `CSRRW`: write `rs1` to the CSR and the CSR's previous value to `rd`. The CSR is not read
    /// when `rd` is `x0`.
    Csrrw {
        /// Destination integer register index; receives the previous CSR value.
        rd: u8,
        /// Source integer register index; its value is the write operand.
        rs1: u8,
        /// 12-bit CSR address.
        csr: u16,
    },
    /// `CSRRS`: write the CSR's value to `rd`, then, if `rs1` is not `x0`, set the CSR bits that
    /// are set in `rs1`.
    Csrrs {
        /// Destination integer register index; receives the previous CSR value.
        rd: u8,
        /// Source integer register index; its value is the write operand.
        rs1: u8,
        /// 12-bit CSR address.
        csr: u16,
    },
    /// `CSRRC`: write the CSR's value to `rd`, then, if `rs1` is not `x0`, clear the CSR bits that
    /// are set in `rs1`.
    Csrrc {
        /// Destination integer register index; receives the previous CSR value.
        rd: u8,
        /// Source integer register index; its value is the write operand.
        rs1: u8,
        /// 12-bit CSR address.
        csr: u16,
    },
    /// `CSRRWI`: write `uimm` to the CSR and the CSR's previous value to `rd`. The CSR is not read
    /// when `rd` is `x0`.
    Csrrwi {
        /// Destination integer register index; receives the previous CSR value.
        rd: u8,
        /// Zero-extended 5-bit immediate from the encoding's `rs1` field, in `0..=31`.
        uimm: u8,
        /// 12-bit CSR address.
        csr: u16,
    },
    /// `CSRRSI`: write the CSR's value to `rd`, then, if `uimm` is not 0, set the CSR bits that are
    /// set in `uimm`.
    Csrrsi {
        /// Destination integer register index; receives the previous CSR value.
        rd: u8,
        /// Zero-extended 5-bit immediate from the encoding's `rs1` field, in `0..=31`.
        uimm: u8,
        /// 12-bit CSR address.
        csr: u16,
    },
    /// `CSRRCI`: write the CSR's value to `rd`, then, if `uimm` is not 0, clear the CSR bits that
    /// are set in `uimm`.
    Csrrci {
        /// Destination integer register index; receives the previous CSR value.
        rd: u8,
        /// Zero-extended 5-bit immediate from the encoding's `rs1` field, in `0..=31`.
        uimm: u8,
        /// 12-bit CSR address.
        csr: u16,
    },

    // ---- F/D load/store
    /// `FLW`: load the 32-bit value at `rs1 + imm` and write it, NaN-boxed, to `rd`.
    Flw {
        /// Destination floating-point register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `FLD`: load the 64-bit value at `rs1 + imm` and write it to `rd`.
    Fld {
        /// Destination floating-point register index.
        rd: u8,
        /// Base address integer register index.
        rs1: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `FSW`: store the low 32 bits of `rs2` at `rs1 + imm`. The NaN box is not checked.
    Fsw {
        /// Base address integer register index.
        rs1: u8,
        /// Floating-point register index of the value to store.
        rs2: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },
    /// `FSD`: store the 64 bits of `rs2` at `rs1 + imm`.
    Fsd {
        /// Base address integer register index.
        rs1: u8,
        /// Floating-point register index of the value to store.
        rs2: u8,
        /// Byte offset added to `rs1`: a sign-extended 12-bit immediate, in `-2048..=2047`.
        imm: i64,
    },

    // ---- F: arithmetic
    /// `FADD.S`: write `rs1 + rs2` to `rd`.
    FaddS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FSUB.S`: write `rs1 - rs2` to `rd`.
    FsubS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FMUL.S`: write `rs1 * rs2` to `rd`.
    FmulS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FDIV.S`: write `rs1 / rs2` to `rd`. A finite non-zero `rs1` divided by zero gives a
    /// correctly signed infinity and sets DZ only.
    FdivS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FSQRT.S`: write the square root of `rs1` to `rd`. Inputs less than zero give the canonical
    /// NaN and set NV; `-0.0` gives `-0.0`.
    FsqrtS {
        /// Destination floating-point register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FMIN.S`: write the smaller of `rs1` and `rs2` to `rd`, treating `-0.0` as less than `+0.0`.
    /// If one operand is NaN the other is returned; if both are, the canonical NaN. Signaling NaN
    /// operands set NV.
    FminS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FMAX.S`: write the larger of `rs1` and `rs2` to `rd`, treating `+0.0` as greater than
    /// `-0.0`. If one operand is NaN the other is returned; if both are, the canonical NaN.
    /// Signaling NaN operands set NV.
    FmaxS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },

    // ---- F: FMA
    /// `FMADD.S`: write `rs1 * rs2 + rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when the
    /// addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FmaddS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FMSUB.S`: write `rs1 * rs2 - rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when the
    /// addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FmsubS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FNMSUB.S`: write `-(rs1 * rs2) + rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when
    /// the addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FnmsubS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FNMADD.S`: write `-(rs1 * rs2) - rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when
    /// the addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FnmaddS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },

    // ---- F: conversions
    /// `FCVT.W.S`: convert `rs1` to a signed 32-bit integer, rounding as `rm` selects, and write it
    /// sign-extended to `rd`. NaN and values that round above the largest integer give `i32::MAX`; values that
    /// round below the smallest give `i32::MIN`. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtWS {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.WU.S`: convert `rs1` to an unsigned 32-bit integer, rounding as `rm` selects, and write it
    /// sign-extended to `rd`. NaN and values that round above the largest integer give `u32::MAX`; values that
    /// round below the smallest give 0. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtWuS {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.L.S`: convert `rs1` to a signed 64-bit integer, rounding as `rm` selects, and write it
    /// to `rd`. NaN and values that round above the largest integer give `i64::MAX`; values that
    /// round below the smallest give `i64::MIN`. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtLS {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.LU.S`: convert `rs1` to an unsigned 64-bit integer, rounding as `rm` selects, and write it
    /// to `rd`. NaN and values that round above the largest integer give `u64::MAX`; values that
    /// round below the smallest give 0. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtLuS {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.S.W`: convert the low 32 bits of `rs1`, as a signed integer, to single precision and
    /// write the result to `rd`. Rounds as `rm` selects; sets NX if the result is inexact.
    FcvtSW {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.S.WU`: convert the low 32 bits of `rs1`, as an unsigned integer, to single precision
    /// and write the result to `rd`. Rounds as `rm` selects; sets NX if the result is
    /// inexact.
    FcvtSWu {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.S.L`: convert `rs1`, as a signed 64-bit integer, to single precision and write the
    /// result to `rd`. Rounds as `rm` selects; sets NX if the result is inexact.
    FcvtSL {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.S.LU`: convert `rs1`, as an unsigned 64-bit integer, to single precision and write the
    /// result to `rd`. Rounds as `rm` selects; sets NX if the result is inexact.
    FcvtSLu {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },

    // ---- F: sign-injection / move / compare / classify
    /// `FSGNJ.S`: write `rs1` with its sign bit replaced by the sign bit of `rs2` to `rd`.
    FsgnjS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FSGNJN.S`: write `rs1` with its sign bit replaced by the inverted sign bit of `rs2` to
    /// `rd`.
    FsgnjnS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FSGNJX.S`: write `rs1` with its sign bit replaced by the XOR of the sign bits of `rs1` and
    /// `rs2` to `rd`.
    FsgnjxS {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FMV.X.W`: write the low 32 bits of `rs1`, sign-extended to 64 bits, to `rd`. The NaN box is
    /// not checked.
    FmvXW {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
    },
    /// `FMV.W.X`: write the low 32 bits of `rs1`, NaN-boxed, to `rd`.
    FmvWX {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
    },
    /// `FEQ.S`: write 1 to `rd` if `rs1 == rs2`, otherwise 0. NaN operands compare unequal; only
    /// signaling NaNs set NV.
    FeqS {
        /// Destination integer register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FLT.S`: write 1 to `rd` if `rs1 < rs2`, otherwise 0. Any NaN operand gives 0 and sets NV.
    FltS {
        /// Destination integer register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FLE.S`: write 1 to `rd` if `rs1 <= rs2`, otherwise 0. Any NaN operand gives 0 and sets NV.
    FleS {
        /// Destination integer register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FCLASS.S`: write a mask with one of bits 0-9 set to `rd`, classifying `rs1` as, in bit
    /// order: -infinity, negative normal, negative subnormal, -0, +0, positive subnormal, positive
    /// normal, +infinity, signaling NaN, quiet NaN.
    FclassS {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
    },

    // ---- D: arithmetic
    /// `FADD.D`: write `rs1 + rs2` to `rd`.
    FaddD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FSUB.D`: write `rs1 - rs2` to `rd`.
    FsubD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FMUL.D`: write `rs1 * rs2` to `rd`.
    FmulD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FDIV.D`: write `rs1 / rs2` to `rd`. A finite non-zero `rs1` divided by zero gives a
    /// correctly signed infinity and sets DZ only.
    FdivD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FSQRT.D`: write the square root of `rs1` to `rd`. Inputs less than zero give the canonical
    /// NaN and set NV; `-0.0` gives `-0.0`.
    FsqrtD {
        /// Destination floating-point register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FMIN.D`: write the smaller of `rs1` and `rs2` to `rd`, treating `-0.0` as less than `+0.0`.
    /// If one operand is NaN the other is returned; if both are, the canonical NaN. Signaling NaN
    /// operands set NV.
    FminD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FMAX.D`: write the larger of `rs1` and `rs2` to `rd`, treating `+0.0` as greater than
    /// `-0.0`. If one operand is NaN the other is returned; if both are, the canonical NaN.
    /// Signaling NaN operands set NV.
    FmaxD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FMADD.D`: write `rs1 * rs2 + rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when the
    /// addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FmaddD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FMSUB.D`: write `rs1 * rs2 - rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when the
    /// addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FmsubD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FNMSUB.D`: write `-(rs1 * rs2) + rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when
    /// the addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FnmsubD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FNMADD.D`: write `-(rs1 * rs2) - rs3`, rounded once, to `rd`. Sets NV for 0 × ∞ (even when
    /// the addend is a quiet NaN) and for ∞ − ∞ in the addition.
    FnmaddD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
        /// Third source (addend) floating-point register index.
        rs3: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },

    // ---- D: conversions
    /// `FCVT.W.D`: convert `rs1` to a signed 32-bit integer, rounding as `rm` selects, and write it
    /// sign-extended to `rd`. NaN and values that round above the largest integer give `i32::MAX`; values that
    /// round below the smallest give `i32::MIN`. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtWD {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.WU.D`: convert `rs1` to an unsigned 32-bit integer, rounding as `rm` selects, and write it
    /// sign-extended to `rd`. NaN and values that round above the largest integer give `u32::MAX`; values that
    /// round below the smallest give 0. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtWuD {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.L.D`: convert `rs1` to a signed 64-bit integer, rounding as `rm` selects, and write it
    /// to `rd`. NaN and values that round above the largest integer give `i64::MAX`; values that
    /// round below the smallest give `i64::MIN`. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtLD {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.LU.D`: convert `rs1` to an unsigned 64-bit integer, rounding as `rm` selects, and write it
    /// to `rd`. NaN and values that round above the largest integer give `u64::MAX`; values that
    /// round below the smallest give 0. NaN, infinities, and out-of-range values set NV
    /// only; otherwise an inexact result sets NX.
    FcvtLuD {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.D.W`: convert the low 32 bits of `rs1`, as a signed integer, to double precision and
    /// write the result to `rd`. The conversion is always exact.
    FcvtDW {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.D.WU`: convert the low 32 bits of `rs1`, as an unsigned integer, to double precision
    /// and write the result to `rd`. The conversion is always exact.
    FcvtDWu {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.D.L`: convert `rs1`, as a signed 64-bit integer, to double precision and write the
    /// result to `rd`. Rounds as `rm` selects; sets NX if the result is inexact.
    FcvtDL {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.D.LU`: convert `rs1`, as an unsigned 64-bit integer, to double precision and write the
    /// result to `rd`. Rounds as `rm` selects; sets NX if the result is inexact.
    FcvtDLu {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.S.D`: convert `rs1` to single precision, rounding as `rm` selects, and write
    /// it to `rd`. NaN inputs give the canonical single-precision NaN and set NV only if signaling.
    /// Otherwise an inexact result sets NX; a finite input that rounds to infinity also sets OF;
    /// and a tiny inexact result, with tininess detected after rounding, also sets UF.
    FcvtSD {
        /// Destination floating-point register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },
    /// `FCVT.D.S`: convert `rs1` to double precision (exact) and write it to `rd`. NaN inputs give
    /// the canonical double-precision NaN; signaling NaNs set NV.
    FcvtDS {
        /// Destination floating-point register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
        /// Rounding mode from the `rm` field: 0 to 4, or 7 to use `frm`. The
        /// decoder turns the reserved values 5 and 6 into [`Instr::Illegal`].
        rm: u8,
    },

    // ---- D: sign-injection / move / compare / classify
    /// `FSGNJ.D`: write `rs1` with its sign bit replaced by the sign bit of `rs2` to `rd`.
    FsgnjD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FSGNJN.D`: write `rs1` with its sign bit replaced by the inverted sign bit of `rs2` to
    /// `rd`.
    FsgnjnD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FSGNJX.D`: write `rs1` with its sign bit replaced by the XOR of the sign bits of `rs1` and
    /// `rs2` to `rd`.
    FsgnjxD {
        /// Destination floating-point register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FMV.X.D`: copy the 64 bits of `rs1` to `rd`.
    FmvXD {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
    },
    /// `FMV.D.X`: copy the 64 bits of `rs1` to `rd`.
    FmvDX {
        /// Destination floating-point register index.
        rd: u8,
        /// Source integer register index.
        rs1: u8,
    },
    /// `FEQ.D`: write 1 to `rd` if `rs1 == rs2`, otherwise 0. NaN operands compare unequal; only
    /// signaling NaNs set NV.
    FeqD {
        /// Destination integer register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FLT.D`: write 1 to `rd` if `rs1 < rs2`, otherwise 0. Any NaN operand gives 0 and sets NV.
    FltD {
        /// Destination integer register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FLE.D`: write 1 to `rd` if `rs1 <= rs2`, otherwise 0. Any NaN operand gives 0 and sets NV.
    FleD {
        /// Destination integer register index.
        rd: u8,
        /// First source floating-point register index.
        rs1: u8,
        /// Second source floating-point register index.
        rs2: u8,
    },
    /// `FCLASS.D`: write a mask with one of bits 0-9 set to `rd`, classifying `rs1` as, in bit
    /// order: -infinity, negative normal, negative subnormal, -0, +0, positive subnormal, positive
    /// normal, +infinity, signaling NaN, quiet NaN.
    FclassD {
        /// Destination integer register index.
        rd: u8,
        /// Source floating-point register index.
        rs1: u8,
    },

    // ---- Macro-op fusion. Produced only by the predecoder.
    /// Fused `AUIPC rd, hi` + `ADDI rd, rd, lo`: write `pc + imm` to `rd`.
    FusedAuipcAddi {
        /// Destination integer register index (the `rd` of both original instructions).
        rd: u8,
        /// Sum of the `AUIPC` immediate and the `ADDI` immediate.
        imm: i64,
    },
    /// Fused `LUI rd, hi` + `ADDI rd, rd, lo`: write `imm` to `rd`.
    FusedLuiAddi {
        /// Destination integer register index (the `rd` of both original instructions).
        rd: u8,
        /// Sum of the `LUI` immediate and the `ADDI` immediate.
        imm: i64,
    },
    /// Fused `AUIPC rd, hi` + `JALR rd, rd, lo` (the `call` form): write `pc + length` to `rd`
    /// and jump to `pc + imm` with bit 0 cleared. The predecoder fuses the pair only when the
    /// `AUIPC` destination, the `JALR` base, and the `JALR` link register are the same register,
    /// so the `AUIPC` result is always overwritten by the link value.
    FusedAuipcJalr {
        /// Link (destination) integer register index (the `rd` of both original instructions).
        rd: u8,
        /// Sum of the `AUIPC` immediate and the `JALR` offset.
        imm: i64,
    },
    /// Fused `SLLI rd, rs1, 32` + `SRLI rd, rd, 32`: write the low 32 bits of `rs1`, zero-extended,
    /// to `rd`.
    FusedZext32 {
        /// Destination integer register index (the `rd` of both original instructions).
        rd: u8,
        /// Source integer register index of the `SLLI`.
        rs1: u8,
    },
    /// Fused `SLLI rd, rs1, 32` + `SRAI rd, rd, 32`: write the low 32 bits of `rs1`, sign-extended,
    /// to `rd`.
    FusedSext32 {
        /// Destination integer register index (the `rd` of both original instructions).
        rd: u8,
        /// Source integer register index of the `SLLI`.
        rs1: u8,
    },

    /// An encoding the decoder does not recognize, including reserved encodings and compressed
    /// halfwords that [`decompress`](crate::rvc::decompress) maps to 0. Executing it traps with
    /// [`Trap::IllegalInstruction`].
    Illegal,
}

impl Instr {
    /// The `rm` field of a floating-point instruction that rounds, or `None`
    /// for every other instruction.
    ///
    /// Values 0 to 4 select a static rounding mode (RNE, RTZ, RDN, RUP, RMM)
    /// and 7 selects the dynamic mode in `frm`. [`decode`] never returns an
    /// instruction whose `rm` is 5 or 6.
    ///
    /// ```
    /// use risky_core::{Instr, decode};
    ///
    /// // fadd.s f1, f2, f3, rtz
    /// assert_eq!(decode(0x0031_10d3).rounding_mode(), Some(1));
    /// assert_eq!(decode(0x02a0_0093).rounding_mode(), None); // addi
    /// ```
    #[inline]
    pub fn rounding_mode(&self) -> Option<u8> {
        match *self {
            Instr::FaddS { rm, .. }
            | Instr::FsubS { rm, .. }
            | Instr::FmulS { rm, .. }
            | Instr::FdivS { rm, .. }
            | Instr::FsqrtS { rm, .. }
            | Instr::FmaddS { rm, .. }
            | Instr::FmsubS { rm, .. }
            | Instr::FnmaddS { rm, .. }
            | Instr::FnmsubS { rm, .. }
            | Instr::FcvtWS { rm, .. }
            | Instr::FcvtWuS { rm, .. }
            | Instr::FcvtLS { rm, .. }
            | Instr::FcvtLuS { rm, .. }
            | Instr::FcvtSW { rm, .. }
            | Instr::FcvtSWu { rm, .. }
            | Instr::FcvtSL { rm, .. }
            | Instr::FcvtSLu { rm, .. }
            | Instr::FaddD { rm, .. }
            | Instr::FsubD { rm, .. }
            | Instr::FmulD { rm, .. }
            | Instr::FdivD { rm, .. }
            | Instr::FsqrtD { rm, .. }
            | Instr::FmaddD { rm, .. }
            | Instr::FmsubD { rm, .. }
            | Instr::FnmaddD { rm, .. }
            | Instr::FnmsubD { rm, .. }
            | Instr::FcvtWD { rm, .. }
            | Instr::FcvtWuD { rm, .. }
            | Instr::FcvtLD { rm, .. }
            | Instr::FcvtLuD { rm, .. }
            | Instr::FcvtDW { rm, .. }
            | Instr::FcvtDWu { rm, .. }
            | Instr::FcvtDL { rm, .. }
            | Instr::FcvtDLu { rm, .. }
            | Instr::FcvtSD { rm, .. }
            | Instr::FcvtDS { rm, .. } => Some(rm),
            _ => None,
        }
    }
}

/// Decode one 32-bit instruction word.
///
/// `raw` is the instruction as read from little-endian memory. Expand 16-bit
/// compressed instructions with [`decompress`](crate::rvc::decompress) first.
/// Any word outside the supported set decodes as [`Instr::Illegal`], including
/// every word whose low two bits are not `0b11`. Never returns a `Fused*`
/// variant.
///
/// A floating-point instruction with an `rm` field decodes as
/// [`Instr::Illegal`] when `rm` is one of the reserved values 5 and 6. Some
/// fields are ignored rather than validated: the `aq`/`rl` bits of atomics,
/// and every `FENCE`/`FENCE.I` field other than the opcode and `funct3`.
///
/// # Examples
///
/// ```
/// use risky_core::{Instr, decode};
///
/// // addi x1, x0, 42
/// assert_eq!(decode(0x02a0_0093), Instr::Addi { rd: 1, rs1: 0, imm: 42 });
/// // sd x5, -8(x2): the split S-type immediate is reassembled and sign-extended.
/// assert_eq!(decode(0xfe51_3c23), Instr::Sd { rs1: 2, rs2: 5, imm: -8 });
/// assert_eq!(decode(0), Instr::Illegal);
/// ```
#[inline]
pub fn decode(raw: u32) -> Instr {
    let opcode = raw & 0x7f;
    let rd = ((raw >> 7) & 0x1f) as u8;
    let rs1 = ((raw >> 15) & 0x1f) as u8;
    let rs2 = ((raw >> 20) & 0x1f) as u8;
    let funct3 = ((raw >> 12) & 0x7) as u8;
    let funct7 = ((raw >> 25) & 0x7f) as u8;

    match opcode {
        0b0110111 => Instr::Lui { rd, imm: u_imm(raw) },
        0b0010111 => Instr::Auipc { rd, imm: u_imm(raw) },
        0b1101111 => Instr::Jal { rd, imm: j_imm(raw) },
        0b1100111 if funct3 == 0 => Instr::Jalr { rd, rs1, imm: i_imm(raw) },

        0b1100011 => {
            let imm = b_imm(raw);
            match funct3 {
                0b000 => Instr::Beq { rs1, rs2, imm },
                0b001 => Instr::Bne { rs1, rs2, imm },
                0b100 => Instr::Blt { rs1, rs2, imm },
                0b101 => Instr::Bge { rs1, rs2, imm },
                0b110 => Instr::Bltu { rs1, rs2, imm },
                0b111 => Instr::Bgeu { rs1, rs2, imm },
                _ => Instr::Illegal,
            }
        }

        0b0000011 => {
            let imm = i_imm(raw);
            match funct3 {
                0b000 => Instr::Lb { rd, rs1, imm },
                0b001 => Instr::Lh { rd, rs1, imm },
                0b010 => Instr::Lw { rd, rs1, imm },
                0b011 => Instr::Ld { rd, rs1, imm },
                0b100 => Instr::Lbu { rd, rs1, imm },
                0b101 => Instr::Lhu { rd, rs1, imm },
                0b110 => Instr::Lwu { rd, rs1, imm },
                _ => Instr::Illegal,
            }
        }

        0b0100011 => {
            let imm = s_imm(raw);
            match funct3 {
                0b000 => Instr::Sb { rs1, rs2, imm },
                0b001 => Instr::Sh { rs1, rs2, imm },
                0b010 => Instr::Sw { rs1, rs2, imm },
                0b011 => Instr::Sd { rs1, rs2, imm },
                _ => Instr::Illegal,
            }
        }

        0b0010011 => decode_op_imm(raw, rd, rs1, funct3),
        0b0011011 => decode_op_imm_32(raw, rd, rs1, funct3),
        0b0110011 => decode_op(rd, rs1, rs2, funct3, funct7),
        0b0111011 => decode_op_32(rd, rs1, rs2, funct3, funct7),

        0b0101111 => decode_amo(raw, rd, rs1, rs2, funct3),

        // ---- F/D loads/stores
        0b0000111 => {
            let imm = i_imm(raw);
            match funct3 {
                0b010 => Instr::Flw { rd, rs1, imm },
                0b011 => Instr::Fld { rd, rs1, imm },
                _ => Instr::Illegal,
            }
        }
        0b0100111 => {
            let imm = s_imm(raw);
            match funct3 {
                0b010 => Instr::Fsw { rs1, rs2, imm },
                0b011 => Instr::Fsd { rs1, rs2, imm },
                _ => Instr::Illegal,
            }
        }

        // ---- FMA family (R4-type: rs3 in bits 31:27, fmt in 26:25)
        0b1000011 => reject_reserved_rm(decode_fma(raw, rd, rs1, rs2, funct3, FmaKind::Madd)),
        0b1000111 => reject_reserved_rm(decode_fma(raw, rd, rs1, rs2, funct3, FmaKind::Msub)),
        0b1001011 => reject_reserved_rm(decode_fma(raw, rd, rs1, rs2, funct3, FmaKind::Nmsub)),
        0b1001111 => reject_reserved_rm(decode_fma(raw, rd, rs1, rs2, funct3, FmaKind::Nmadd)),

        // ---- OP-FP (single/double precision arithmetic, compare, etc.)
        0b1010011 => reject_reserved_rm(decode_op_fp(rd, rs1, rs2, funct3, funct7)),

        0b0001111 => match funct3 {
            0b000 => Instr::Fence,
            0b001 => Instr::FenceI,
            _ => Instr::Illegal,
        },

        0b1110011 => {
            let csr = ((raw >> 20) & 0xfff) as u16;
            match funct3 {
                0b000 => {
                    // PRIV: ECALL/EBREAK/MRET/SRET/WFI
                    if rd != 0 || rs1 != 0 {
                        return Instr::Illegal;
                    }
                    match csr {
                        0x000 => Instr::Ecall,
                        0x001 => Instr::Ebreak,
                        0x102 => Instr::Sret,
                        0x302 => Instr::Mret,
                        0x105 => Instr::Wfi,
                        _ => Instr::Illegal,
                    }
                }
                0b001 => Instr::Csrrw { rd, rs1, csr },
                0b010 => Instr::Csrrs { rd, rs1, csr },
                0b011 => Instr::Csrrc { rd, rs1, csr },
                0b101 => Instr::Csrrwi { rd, uimm: rs1, csr },
                0b110 => Instr::Csrrsi { rd, uimm: rs1, csr },
                0b111 => Instr::Csrrci { rd, uimm: rs1, csr },
                _ => Instr::Illegal,
            }
        }

        _ => Instr::Illegal,
    }
}

fn decode_op_imm(raw: u32, rd: u8, rs1: u8, funct3: u8) -> Instr {
    let imm = i_imm(raw);
    let shamt = ((raw >> 20) & 0x3f) as u8; // RV64I: 6-bit shift
    let funct6 = ((raw >> 26) & 0x3f) as u8;
    match funct3 {
        0b000 => Instr::Addi { rd, rs1, imm },
        0b010 => Instr::Slti { rd, rs1, imm },
        0b011 => Instr::Sltiu { rd, rs1, imm },
        0b100 => Instr::Xori { rd, rs1, imm },
        0b110 => Instr::Ori { rd, rs1, imm },
        0b111 => Instr::Andi { rd, rs1, imm },
        0b001 if funct6 == 0 => Instr::Slli { rd, rs1, shamt },
        0b101 if funct6 == 0 => Instr::Srli { rd, rs1, shamt },
        0b101 if funct6 == 0b010000 => Instr::Srai { rd, rs1, shamt },
        _ => Instr::Illegal,
    }
}

fn decode_op_imm_32(raw: u32, rd: u8, rs1: u8, funct3: u8) -> Instr {
    let imm = i_imm(raw);
    let shamt = ((raw >> 20) & 0x1f) as u8; // RV64I word ops: 5-bit shift
    let funct7 = ((raw >> 25) & 0x7f) as u8;
    match funct3 {
        0b000 => Instr::Addiw { rd, rs1, imm },
        0b001 if funct7 == 0 => Instr::Slliw { rd, rs1, shamt },
        0b101 if funct7 == 0 => Instr::Srliw { rd, rs1, shamt },
        0b101 if funct7 == 0b0100000 => Instr::Sraiw { rd, rs1, shamt },
        _ => Instr::Illegal,
    }
}

fn decode_op(rd: u8, rs1: u8, rs2: u8, funct3: u8, funct7: u8) -> Instr {
    match (funct3, funct7) {
        // RV64I OP
        (0b000, 0b0000000) => Instr::Add { rd, rs1, rs2 },
        (0b000, 0b0100000) => Instr::Sub { rd, rs1, rs2 },
        (0b001, 0b0000000) => Instr::Sll { rd, rs1, rs2 },
        (0b010, 0b0000000) => Instr::Slt { rd, rs1, rs2 },
        (0b011, 0b0000000) => Instr::Sltu { rd, rs1, rs2 },
        (0b100, 0b0000000) => Instr::Xor { rd, rs1, rs2 },
        (0b101, 0b0000000) => Instr::Srl { rd, rs1, rs2 },
        (0b101, 0b0100000) => Instr::Sra { rd, rs1, rs2 },
        (0b110, 0b0000000) => Instr::Or { rd, rs1, rs2 },
        (0b111, 0b0000000) => Instr::And { rd, rs1, rs2 },
        // M extension (funct7 = 0b0000001)
        (0b000, 0b0000001) => Instr::Mul { rd, rs1, rs2 },
        (0b001, 0b0000001) => Instr::Mulh { rd, rs1, rs2 },
        (0b010, 0b0000001) => Instr::Mulhsu { rd, rs1, rs2 },
        (0b011, 0b0000001) => Instr::Mulhu { rd, rs1, rs2 },
        (0b100, 0b0000001) => Instr::Div { rd, rs1, rs2 },
        (0b101, 0b0000001) => Instr::Divu { rd, rs1, rs2 },
        (0b110, 0b0000001) => Instr::Rem { rd, rs1, rs2 },
        (0b111, 0b0000001) => Instr::Remu { rd, rs1, rs2 },
        _ => Instr::Illegal,
    }
}

enum FmaKind { Madd, Msub, Nmsub, Nmadd }

fn decode_fma(raw: u32, rd: u8, rs1: u8, rs2: u8, funct3: u8, kind: FmaKind) -> Instr {
    let rs3 = ((raw >> 27) & 0x1f) as u8;
    let fmt = (raw >> 25) & 0x3;
    match (kind, fmt) {
        (FmaKind::Madd, 0)  => Instr::FmaddS { rd, rs1, rs2, rs3, rm: funct3 },
        (FmaKind::Msub, 0)  => Instr::FmsubS { rd, rs1, rs2, rs3, rm: funct3 },
        (FmaKind::Nmsub, 0) => Instr::FnmsubS { rd, rs1, rs2, rs3, rm: funct3 },
        (FmaKind::Nmadd, 0) => Instr::FnmaddS { rd, rs1, rs2, rs3, rm: funct3 },
        (FmaKind::Madd, 1)  => Instr::FmaddD { rd, rs1, rs2, rs3, rm: funct3 },
        (FmaKind::Msub, 1)  => Instr::FmsubD { rd, rs1, rs2, rs3, rm: funct3 },
        (FmaKind::Nmsub, 1) => Instr::FnmsubD { rd, rs1, rs2, rs3, rm: funct3 },
        (FmaKind::Nmadd, 1) => Instr::FnmaddD { rd, rs1, rs2, rs3, rm: funct3 },
        _ => Instr::Illegal,
    }
}

/// The reserved rounding modes 5 and 6 make an instruction that has an `rm`
/// field illegal, as in the Sail model.
fn reject_reserved_rm(instr: Instr) -> Instr {
    match instr.rounding_mode() {
        Some(5 | 6) => Instr::Illegal,
        _ => instr,
    }
}

fn decode_op_fp(rd: u8, rs1: u8, rs2: u8, funct3: u8, funct7: u8) -> Instr {
    // funct7 low bit selects single (0) vs double (1) for shared ops.
    match funct7 {
        0b0000000 => Instr::FaddS { rd, rs1, rs2, rm: funct3 },
        0b0000001 => Instr::FaddD { rd, rs1, rs2, rm: funct3 },
        0b0000100 => Instr::FsubS { rd, rs1, rs2, rm: funct3 },
        0b0000101 => Instr::FsubD { rd, rs1, rs2, rm: funct3 },
        0b0001000 => Instr::FmulS { rd, rs1, rs2, rm: funct3 },
        0b0001001 => Instr::FmulD { rd, rs1, rs2, rm: funct3 },
        0b0001100 => Instr::FdivS { rd, rs1, rs2, rm: funct3 },
        0b0001101 => Instr::FdivD { rd, rs1, rs2, rm: funct3 },
        0b0101100 if rs2 == 0 => Instr::FsqrtS { rd, rs1, rm: funct3 },
        0b0101101 if rs2 == 0 => Instr::FsqrtD { rd, rs1, rm: funct3 },

        0b0010000 => match funct3 {
            0 => Instr::FsgnjS  { rd, rs1, rs2 },
            1 => Instr::FsgnjnS { rd, rs1, rs2 },
            2 => Instr::FsgnjxS { rd, rs1, rs2 },
            _ => Instr::Illegal,
        },
        0b0010001 => match funct3 {
            0 => Instr::FsgnjD  { rd, rs1, rs2 },
            1 => Instr::FsgnjnD { rd, rs1, rs2 },
            2 => Instr::FsgnjxD { rd, rs1, rs2 },
            _ => Instr::Illegal,
        },

        0b0010100 => match funct3 {
            0 => Instr::FminS { rd, rs1, rs2 },
            1 => Instr::FmaxS { rd, rs1, rs2 },
            _ => Instr::Illegal,
        },
        0b0010101 => match funct3 {
            0 => Instr::FminD { rd, rs1, rs2 },
            1 => Instr::FmaxD { rd, rs1, rs2 },
            _ => Instr::Illegal,
        },

        // Convert between widths
        0b0100000 if rs2 == 1 => Instr::FcvtSD { rd, rs1, rm: funct3 },
        0b0100001 if rs2 == 0 => Instr::FcvtDS { rd, rs1, rm: funct3 },

        // f -> int
        0b1100000 => match rs2 {
            0 => Instr::FcvtWS { rd, rs1, rm: funct3 },
            1 => Instr::FcvtWuS { rd, rs1, rm: funct3 },
            2 => Instr::FcvtLS { rd, rs1, rm: funct3 },
            3 => Instr::FcvtLuS { rd, rs1, rm: funct3 },
            _ => Instr::Illegal,
        },
        0b1100001 => match rs2 {
            0 => Instr::FcvtWD { rd, rs1, rm: funct3 },
            1 => Instr::FcvtWuD { rd, rs1, rm: funct3 },
            2 => Instr::FcvtLD { rd, rs1, rm: funct3 },
            3 => Instr::FcvtLuD { rd, rs1, rm: funct3 },
            _ => Instr::Illegal,
        },

        // int -> f
        0b1101000 => match rs2 {
            0 => Instr::FcvtSW { rd, rs1, rm: funct3 },
            1 => Instr::FcvtSWu { rd, rs1, rm: funct3 },
            2 => Instr::FcvtSL { rd, rs1, rm: funct3 },
            3 => Instr::FcvtSLu { rd, rs1, rm: funct3 },
            _ => Instr::Illegal,
        },
        0b1101001 => match rs2 {
            0 => Instr::FcvtDW { rd, rs1, rm: funct3 },
            1 => Instr::FcvtDWu { rd, rs1, rm: funct3 },
            2 => Instr::FcvtDL { rd, rs1, rm: funct3 },
            3 => Instr::FcvtDLu { rd, rs1, rm: funct3 },
            _ => Instr::Illegal,
        },

        // FMV.X.W / FCLASS.S
        0b1110000 if rs2 == 0 => match funct3 {
            0 => Instr::FmvXW  { rd, rs1 },
            1 => Instr::FclassS { rd, rs1 },
            _ => Instr::Illegal,
        },
        0b1110001 if rs2 == 0 => match funct3 {
            0 => Instr::FmvXD  { rd, rs1 },
            1 => Instr::FclassD { rd, rs1 },
            _ => Instr::Illegal,
        },

        // Compare
        0b1010000 => match funct3 {
            0 => Instr::FleS { rd, rs1, rs2 },
            1 => Instr::FltS { rd, rs1, rs2 },
            2 => Instr::FeqS { rd, rs1, rs2 },
            _ => Instr::Illegal,
        },
        0b1010001 => match funct3 {
            0 => Instr::FleD { rd, rs1, rs2 },
            1 => Instr::FltD { rd, rs1, rs2 },
            2 => Instr::FeqD { rd, rs1, rs2 },
            _ => Instr::Illegal,
        },

        // FMV.W.X / FMV.D.X
        0b1111000 if rs2 == 0 && funct3 == 0 => Instr::FmvWX { rd, rs1 },
        0b1111001 if rs2 == 0 && funct3 == 0 => Instr::FmvDX { rd, rs1 },

        _ => Instr::Illegal,
    }
}

fn decode_amo(raw: u32, rd: u8, rs1: u8, rs2: u8, funct3: u8) -> Instr {
    // funct7 is split: bits [31:27] = funct5, [26:25] = aq/rl (ignored in the single-hart model).
    let funct5 = ((raw >> 27) & 0x1f) as u8;
    match (funct3, funct5) {
        (0b010, 0b00010) if rs2 == 0 => Instr::LrW { rd, rs1 },
        (0b010, 0b00011) => Instr::ScW { rd, rs1, rs2 },
        (0b010, 0b00001) => Instr::AmoSwapW { rd, rs1, rs2 },
        (0b010, 0b00000) => Instr::AmoAddW { rd, rs1, rs2 },
        (0b010, 0b00100) => Instr::AmoXorW { rd, rs1, rs2 },
        (0b010, 0b01100) => Instr::AmoAndW { rd, rs1, rs2 },
        (0b010, 0b01000) => Instr::AmoOrW { rd, rs1, rs2 },
        (0b010, 0b10000) => Instr::AmoMinW { rd, rs1, rs2 },
        (0b010, 0b10100) => Instr::AmoMaxW { rd, rs1, rs2 },
        (0b010, 0b11000) => Instr::AmoMinuW { rd, rs1, rs2 },
        (0b010, 0b11100) => Instr::AmoMaxuW { rd, rs1, rs2 },

        (0b011, 0b00010) if rs2 == 0 => Instr::LrD { rd, rs1 },
        (0b011, 0b00011) => Instr::ScD { rd, rs1, rs2 },
        (0b011, 0b00001) => Instr::AmoSwapD { rd, rs1, rs2 },
        (0b011, 0b00000) => Instr::AmoAddD { rd, rs1, rs2 },
        (0b011, 0b00100) => Instr::AmoXorD { rd, rs1, rs2 },
        (0b011, 0b01100) => Instr::AmoAndD { rd, rs1, rs2 },
        (0b011, 0b01000) => Instr::AmoOrD { rd, rs1, rs2 },
        (0b011, 0b10000) => Instr::AmoMinD { rd, rs1, rs2 },
        (0b011, 0b10100) => Instr::AmoMaxD { rd, rs1, rs2 },
        (0b011, 0b11000) => Instr::AmoMinuD { rd, rs1, rs2 },
        (0b011, 0b11100) => Instr::AmoMaxuD { rd, rs1, rs2 },

        _ => Instr::Illegal,
    }
}

fn decode_op_32(rd: u8, rs1: u8, rs2: u8, funct3: u8, funct7: u8) -> Instr {
    match (funct3, funct7) {
        // RV64I OP-32
        (0b000, 0b0000000) => Instr::Addw { rd, rs1, rs2 },
        (0b000, 0b0100000) => Instr::Subw { rd, rs1, rs2 },
        (0b001, 0b0000000) => Instr::Sllw { rd, rs1, rs2 },
        (0b101, 0b0000000) => Instr::Srlw { rd, rs1, rs2 },
        (0b101, 0b0100000) => Instr::Sraw { rd, rs1, rs2 },
        // M extension RV64 word ops
        (0b000, 0b0000001) => Instr::Mulw { rd, rs1, rs2 },
        (0b100, 0b0000001) => Instr::Divw { rd, rs1, rs2 },
        (0b101, 0b0000001) => Instr::Divuw { rd, rs1, rs2 },
        (0b110, 0b0000001) => Instr::Remw { rd, rs1, rs2 },
        (0b111, 0b0000001) => Instr::Remuw { rd, rs1, rs2 },
        _ => Instr::Illegal,
    }
}

// ---- immediate extractors

#[inline]
fn i_imm(raw: u32) -> i64 {
    ((raw as i32) >> 20) as i64
}

#[inline]
fn s_imm(raw: u32) -> i64 {
    let hi = ((raw as i32) >> 25) as i64; // sign-extend bits 31:25
    let lo = ((raw >> 7) & 0x1f) as i64;
    (hi << 5) | lo
}

#[inline]
fn b_imm(raw: u32) -> i64 {
    let bit12 = ((raw >> 31) & 0x1) as i64;
    let bit11 = ((raw >> 7) & 0x1) as i64;
    let bits10_5 = ((raw >> 25) & 0x3f) as i64;
    let bits4_1 = ((raw >> 8) & 0xf) as i64;
    let mut v = (bit12 << 12) | (bit11 << 11) | (bits10_5 << 5) | (bits4_1 << 1);
    // sign-extend from bit 12
    if (v >> 12) & 1 == 1 {
        v |= !0i64 << 13;
    }
    v
}

#[inline]
fn u_imm(raw: u32) -> i64 {
    ((raw & 0xfffff000) as i32) as i64
}

#[inline]
fn j_imm(raw: u32) -> i64 {
    let bit20 = ((raw >> 31) & 0x1) as i64;
    let bits10_1 = ((raw >> 21) & 0x3ff) as i64;
    let bit11 = ((raw >> 20) & 0x1) as i64;
    let bits19_12 = ((raw >> 12) & 0xff) as i64;
    let mut v = (bit20 << 20) | (bits19_12 << 12) | (bit11 << 11) | (bits10_1 << 1);
    if (v >> 20) & 1 == 1 {
        v |= !0i64 << 21;
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addi_x1_x0_1() {
        // addi x1, x0, 1  ==  0x00100093
        assert_eq!(decode(0x00100093), Instr::Addi { rd: 1, rs1: 0, imm: 1 });
    }

    #[test]
    fn ecall_decodes() {
        assert_eq!(decode(0x00000073), Instr::Ecall);
    }

    #[test]
    fn ebreak_decodes() {
        assert_eq!(decode(0x00100073), Instr::Ebreak);
    }

    #[test]
    fn lui_x5_0x12345() {
        // lui x5, 0x12345 -> imm field carries upper 20 bits in upper part
        let raw = (0x12345u32 << 12) | (5 << 7) | 0b0110111;
        assert_eq!(decode(raw), Instr::Lui { rd: 5, imm: 0x12345000 });
    }

    #[test]
    fn jal_backward() {
        // jal x0, -4 -> infinite loop pattern
        // imm = -4 in J-form
        let raw = j_encode(0, -4);
        match decode(raw) {
            Instr::Jal { rd: 0, imm: -4 } => {}
            other => panic!("got {other:?}"),
        }
    }

    fn j_encode(rd: u8, imm: i64) -> u32 {
        let imm = imm as i32;
        let bit20 = ((imm >> 20) & 1) as u32;
        let bits10_1 = ((imm >> 1) & 0x3ff) as u32;
        let bit11 = ((imm >> 11) & 1) as u32;
        let bits19_12 = ((imm >> 12) & 0xff) as u32;
        let imm_field =
            (bit20 << 31) | (bits19_12 << 12) | (bit11 << 20) | (bits10_1 << 21);
        imm_field | ((rd as u32) << 7) | 0b1101111
    }

    #[test]
    fn branch_imm_signed() {
        // beq x0, x0, -4
        let imm: i32 = -4;
        let bit12 = ((imm >> 12) & 1) as u32;
        let bits10_5 = ((imm >> 5) & 0x3f) as u32;
        let bits4_1 = ((imm >> 1) & 0xf) as u32;
        let bit11 = ((imm >> 11) & 1) as u32;
        let raw = (bit12 << 31) | (bits10_5 << 25) | (bits4_1 << 8) | (bit11 << 7) | 0b1100011;
        assert_eq!(decode(raw), Instr::Beq { rs1: 0, rs2: 0, imm: -4 });
    }
}
