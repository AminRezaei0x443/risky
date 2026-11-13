//! Decode 32-bit RISC-V instruction encodings.
//!
//! The decoder recognizes the supported RV64 integer, multiply/divide, atomic,
//! floating-point, and CSR instructions. Compressed instructions are expanded by
//! [`crate::rvc::decompress`] before decoding. Unsupported encodings become
//! [`Instr::Illegal`].

/// Decoded RISC-V instruction. Field naming matches the ISA manual.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instr {
    // ---- U-type
    Lui { rd: u8, imm: i64 },
    Auipc { rd: u8, imm: i64 },

    // ---- J-type
    Jal { rd: u8, imm: i64 },

    // ---- I-type jumps and loads
    Jalr { rd: u8, rs1: u8, imm: i64 },
    Lb { rd: u8, rs1: u8, imm: i64 },
    Lh { rd: u8, rs1: u8, imm: i64 },
    Lw { rd: u8, rs1: u8, imm: i64 },
    Ld { rd: u8, rs1: u8, imm: i64 },
    Lbu { rd: u8, rs1: u8, imm: i64 },
    Lhu { rd: u8, rs1: u8, imm: i64 },
    Lwu { rd: u8, rs1: u8, imm: i64 },

    // ---- B-type
    Beq { rs1: u8, rs2: u8, imm: i64 },
    Bne { rs1: u8, rs2: u8, imm: i64 },
    Blt { rs1: u8, rs2: u8, imm: i64 },
    Bge { rs1: u8, rs2: u8, imm: i64 },
    Bltu { rs1: u8, rs2: u8, imm: i64 },
    Bgeu { rs1: u8, rs2: u8, imm: i64 },

    // ---- S-type stores
    Sb { rs1: u8, rs2: u8, imm: i64 },
    Sh { rs1: u8, rs2: u8, imm: i64 },
    Sw { rs1: u8, rs2: u8, imm: i64 },
    Sd { rs1: u8, rs2: u8, imm: i64 },

    // ---- I-type ALU (imm)
    Addi { rd: u8, rs1: u8, imm: i64 },
    Slti { rd: u8, rs1: u8, imm: i64 },
    Sltiu { rd: u8, rs1: u8, imm: i64 },
    Xori { rd: u8, rs1: u8, imm: i64 },
    Ori { rd: u8, rs1: u8, imm: i64 },
    Andi { rd: u8, rs1: u8, imm: i64 },
    Slli { rd: u8, rs1: u8, shamt: u8 }, // shamt 6 bits for RV64I
    Srli { rd: u8, rs1: u8, shamt: u8 },
    Srai { rd: u8, rs1: u8, shamt: u8 },

    // ---- I-type ALU (imm) RV64-only word
    Addiw { rd: u8, rs1: u8, imm: i64 },
    Slliw { rd: u8, rs1: u8, shamt: u8 }, // shamt 5 bits
    Srliw { rd: u8, rs1: u8, shamt: u8 },
    Sraiw { rd: u8, rs1: u8, shamt: u8 },

    // ---- R-type ALU
    Add { rd: u8, rs1: u8, rs2: u8 },
    Sub { rd: u8, rs1: u8, rs2: u8 },
    Sll { rd: u8, rs1: u8, rs2: u8 },
    Slt { rd: u8, rs1: u8, rs2: u8 },
    Sltu { rd: u8, rs1: u8, rs2: u8 },
    Xor { rd: u8, rs1: u8, rs2: u8 },
    Srl { rd: u8, rs1: u8, rs2: u8 },
    Sra { rd: u8, rs1: u8, rs2: u8 },
    Or { rd: u8, rs1: u8, rs2: u8 },
    And { rd: u8, rs1: u8, rs2: u8 },

    // ---- R-type ALU RV64-only word
    Addw { rd: u8, rs1: u8, rs2: u8 },
    Subw { rd: u8, rs1: u8, rs2: u8 },
    Sllw { rd: u8, rs1: u8, rs2: u8 },
    Srlw { rd: u8, rs1: u8, rs2: u8 },
    Sraw { rd: u8, rs1: u8, rs2: u8 },

    // ---- M extension
    Mul { rd: u8, rs1: u8, rs2: u8 },
    Mulh { rd: u8, rs1: u8, rs2: u8 },
    Mulhsu { rd: u8, rs1: u8, rs2: u8 },
    Mulhu { rd: u8, rs1: u8, rs2: u8 },
    Div { rd: u8, rs1: u8, rs2: u8 },
    Divu { rd: u8, rs1: u8, rs2: u8 },
    Rem { rd: u8, rs1: u8, rs2: u8 },
    Remu { rd: u8, rs1: u8, rs2: u8 },

    // ---- M extension RV64-only word
    Mulw { rd: u8, rs1: u8, rs2: u8 },
    Divw { rd: u8, rs1: u8, rs2: u8 },
    Divuw { rd: u8, rs1: u8, rs2: u8 },
    Remw { rd: u8, rs1: u8, rs2: u8 },
    Remuw { rd: u8, rs1: u8, rs2: u8 },

    // ---- A extension (aq/rl are accepted but currently behave as barriers
    // in single-hart mode; they are not retained in `Instr`).
    LrW { rd: u8, rs1: u8 },
    LrD { rd: u8, rs1: u8 },
    ScW { rd: u8, rs1: u8, rs2: u8 },
    ScD { rd: u8, rs1: u8, rs2: u8 },
    AmoSwapW { rd: u8, rs1: u8, rs2: u8 },
    AmoSwapD { rd: u8, rs1: u8, rs2: u8 },
    AmoAddW { rd: u8, rs1: u8, rs2: u8 },
    AmoAddD { rd: u8, rs1: u8, rs2: u8 },
    AmoXorW { rd: u8, rs1: u8, rs2: u8 },
    AmoXorD { rd: u8, rs1: u8, rs2: u8 },
    AmoAndW { rd: u8, rs1: u8, rs2: u8 },
    AmoAndD { rd: u8, rs1: u8, rs2: u8 },
    AmoOrW { rd: u8, rs1: u8, rs2: u8 },
    AmoOrD { rd: u8, rs1: u8, rs2: u8 },
    AmoMinW { rd: u8, rs1: u8, rs2: u8 },
    AmoMinD { rd: u8, rs1: u8, rs2: u8 },
    AmoMaxW { rd: u8, rs1: u8, rs2: u8 },
    AmoMaxD { rd: u8, rs1: u8, rs2: u8 },
    AmoMinuW { rd: u8, rs1: u8, rs2: u8 },
    AmoMinuD { rd: u8, rs1: u8, rs2: u8 },
    AmoMaxuW { rd: u8, rs1: u8, rs2: u8 },
    AmoMaxuD { rd: u8, rs1: u8, rs2: u8 },

    // ---- Fence / system
    Fence,
    FenceI,
    Ecall,
    Ebreak,
    Mret,
    Sret,
    Wfi,

    // ---- Zicsr
    Csrrw  { rd: u8, rs1: u8, csr: u16 },
    Csrrs  { rd: u8, rs1: u8, csr: u16 },
    Csrrc  { rd: u8, rs1: u8, csr: u16 },
    Csrrwi { rd: u8, uimm: u8, csr: u16 },
    Csrrsi { rd: u8, uimm: u8, csr: u16 },
    Csrrci { rd: u8, uimm: u8, csr: u16 },

    // ---- F/D load/store
    Flw { rd: u8, rs1: u8, imm: i64 },
    Fld { rd: u8, rs1: u8, imm: i64 },
    Fsw { rs1: u8, rs2: u8, imm: i64 },
    Fsd { rs1: u8, rs2: u8, imm: i64 },

    // ---- F: arithmetic (rounding-mode handling is delegated to the interpreter).
    FaddS { rd: u8, rs1: u8, rs2: u8 },
    FsubS { rd: u8, rs1: u8, rs2: u8 },
    FmulS { rd: u8, rs1: u8, rs2: u8 },
    FdivS { rd: u8, rs1: u8, rs2: u8 },
    FsqrtS { rd: u8, rs1: u8 },
    FminS { rd: u8, rs1: u8, rs2: u8 },
    FmaxS { rd: u8, rs1: u8, rs2: u8 },

    // ---- F: FMA
    FmaddS { rd: u8, rs1: u8, rs2: u8, rs3: u8 },
    FmsubS { rd: u8, rs1: u8, rs2: u8, rs3: u8 },
    FnmsubS { rd: u8, rs1: u8, rs2: u8, rs3: u8 },
    FnmaddS { rd: u8, rs1: u8, rs2: u8, rs3: u8 },

    // ---- F: conversions
    FcvtWS { rd: u8, rs1: u8 },
    FcvtWuS { rd: u8, rs1: u8 },
    FcvtLS { rd: u8, rs1: u8 },
    FcvtLuS { rd: u8, rs1: u8 },
    FcvtSW { rd: u8, rs1: u8 },
    FcvtSWu { rd: u8, rs1: u8 },
    FcvtSL { rd: u8, rs1: u8 },
    FcvtSLu { rd: u8, rs1: u8 },

    // ---- F: sign-injection / move / compare / classify
    FsgnjS { rd: u8, rs1: u8, rs2: u8 },
    FsgnjnS { rd: u8, rs1: u8, rs2: u8 },
    FsgnjxS { rd: u8, rs1: u8, rs2: u8 },
    FmvXW { rd: u8, rs1: u8 },
    FmvWX { rd: u8, rs1: u8 },
    FeqS { rd: u8, rs1: u8, rs2: u8 },
    FltS { rd: u8, rs1: u8, rs2: u8 },
    FleS { rd: u8, rs1: u8, rs2: u8 },
    FclassS { rd: u8, rs1: u8 },

    // ---- D: arithmetic
    FaddD { rd: u8, rs1: u8, rs2: u8 },
    FsubD { rd: u8, rs1: u8, rs2: u8 },
    FmulD { rd: u8, rs1: u8, rs2: u8 },
    FdivD { rd: u8, rs1: u8, rs2: u8 },
    FsqrtD { rd: u8, rs1: u8 },
    FminD { rd: u8, rs1: u8, rs2: u8 },
    FmaxD { rd: u8, rs1: u8, rs2: u8 },
    FmaddD { rd: u8, rs1: u8, rs2: u8, rs3: u8 },
    FmsubD { rd: u8, rs1: u8, rs2: u8, rs3: u8 },
    FnmsubD { rd: u8, rs1: u8, rs2: u8, rs3: u8 },
    FnmaddD { rd: u8, rs1: u8, rs2: u8, rs3: u8 },

    // ---- D: conversions
    FcvtWD { rd: u8, rs1: u8 },
    FcvtWuD { rd: u8, rs1: u8 },
    FcvtLD { rd: u8, rs1: u8 },
    FcvtLuD { rd: u8, rs1: u8 },
    FcvtDW { rd: u8, rs1: u8 },
    FcvtDWu { rd: u8, rs1: u8 },
    FcvtDL { rd: u8, rs1: u8 },
    FcvtDLu { rd: u8, rs1: u8 },
    FcvtSD { rd: u8, rs1: u8 },
    FcvtDS { rd: u8, rs1: u8 },

    // ---- D: sign-injection / move / compare / classify
    FsgnjD { rd: u8, rs1: u8, rs2: u8 },
    FsgnjnD { rd: u8, rs1: u8, rs2: u8 },
    FsgnjxD { rd: u8, rs1: u8, rs2: u8 },
    FmvXD { rd: u8, rs1: u8 },
    FmvDX { rd: u8, rs1: u8 },
    FeqD { rd: u8, rs1: u8, rs2: u8 },
    FltD { rd: u8, rs1: u8, rs2: u8 },
    FleD { rd: u8, rs1: u8, rs2: u8 },
    FclassD { rd: u8, rs1: u8 },

    // ---- macro-op fusion. Each variant covers a fixed-length pair of
    // original instructions; the predecoder marks the slot with `length`
    // equal to the sum of the original lengths (typically 8). If a branch
    // targets the second of the pair directly, that slot still holds the
    // original Instr so semantics stay correct.
    //
    // FusedAuipcAddi: rd = pc + imm  (`auipc rd, immA; addi rd, rd, immB`)
    FusedAuipcAddi { rd: u8, imm: i64 },
    // FusedLuiAddi:   rd = imm       (`lui rd, immA; addi rd, rd, immB`)
    FusedLuiAddi { rd: u8, imm: i64 },
    // FusedAuipcJalr: jump to (pc + imm), link next-after-pair into rd
    FusedAuipcJalr { rd: u8, imm: i64 },
    // FusedZext32:    rd = rs1 & 0xffffffff (`slli rd, rs1, 32; srli rd, rd, 32`)
    FusedZext32 { rd: u8, rs1: u8 },
    // FusedSext32:    rd = sext32(rs1 as u32)  (`slli rd, rs1, 32; srai rd, rd, 32`)
    FusedSext32 { rd: u8, rs1: u8 },

    Illegal,
}

/// Decode one 32-bit RV64I word. Returns [`Instr::Illegal`] for anything
/// outside the supported instruction set.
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
        0b1000011 => decode_fma(raw, rd, rs1, rs2, FmaKind::Madd),
        0b1000111 => decode_fma(raw, rd, rs1, rs2, FmaKind::Msub),
        0b1001011 => decode_fma(raw, rd, rs1, rs2, FmaKind::Nmsub),
        0b1001111 => decode_fma(raw, rd, rs1, rs2, FmaKind::Nmadd),

        // ---- OP-FP (single/double precision arithmetic, compare, etc.)
        0b1010011 => decode_op_fp(raw, rd, rs1, rs2, funct3, funct7),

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

fn decode_fma(raw: u32, rd: u8, rs1: u8, rs2: u8, kind: FmaKind) -> Instr {
    let rs3 = ((raw >> 27) & 0x1f) as u8;
    let fmt = (raw >> 25) & 0x3;
    match (kind, fmt) {
        (FmaKind::Madd, 0)  => Instr::FmaddS  { rd, rs1, rs2, rs3 },
        (FmaKind::Msub, 0)  => Instr::FmsubS  { rd, rs1, rs2, rs3 },
        (FmaKind::Nmsub, 0) => Instr::FnmsubS { rd, rs1, rs2, rs3 },
        (FmaKind::Nmadd, 0) => Instr::FnmaddS { rd, rs1, rs2, rs3 },
        (FmaKind::Madd, 1)  => Instr::FmaddD  { rd, rs1, rs2, rs3 },
        (FmaKind::Msub, 1)  => Instr::FmsubD  { rd, rs1, rs2, rs3 },
        (FmaKind::Nmsub, 1) => Instr::FnmsubD { rd, rs1, rs2, rs3 },
        (FmaKind::Nmadd, 1) => Instr::FnmaddD { rd, rs1, rs2, rs3 },
        _ => Instr::Illegal,
    }
}

fn decode_op_fp(_raw: u32, rd: u8, rs1: u8, rs2: u8, funct3: u8, funct7: u8) -> Instr {
    // funct7 low bit selects single (0) vs double (1) for shared ops.
    match funct7 {
        0b0000000 => Instr::FaddS { rd, rs1, rs2 },
        0b0000001 => Instr::FaddD { rd, rs1, rs2 },
        0b0000100 => Instr::FsubS { rd, rs1, rs2 },
        0b0000101 => Instr::FsubD { rd, rs1, rs2 },
        0b0001000 => Instr::FmulS { rd, rs1, rs2 },
        0b0001001 => Instr::FmulD { rd, rs1, rs2 },
        0b0001100 => Instr::FdivS { rd, rs1, rs2 },
        0b0001101 => Instr::FdivD { rd, rs1, rs2 },
        0b0101100 if rs2 == 0 => Instr::FsqrtS { rd, rs1 },
        0b0101101 if rs2 == 0 => Instr::FsqrtD { rd, rs1 },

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
        0b0100000 if rs2 == 1 => Instr::FcvtSD { rd, rs1 },
        0b0100001 if rs2 == 0 => Instr::FcvtDS { rd, rs1 },

        // f -> int
        0b1100000 => match rs2 {
            0 => Instr::FcvtWS  { rd, rs1 },
            1 => Instr::FcvtWuS { rd, rs1 },
            2 => Instr::FcvtLS  { rd, rs1 },
            3 => Instr::FcvtLuS { rd, rs1 },
            _ => Instr::Illegal,
        },
        0b1100001 => match rs2 {
            0 => Instr::FcvtWD  { rd, rs1 },
            1 => Instr::FcvtWuD { rd, rs1 },
            2 => Instr::FcvtLD  { rd, rs1 },
            3 => Instr::FcvtLuD { rd, rs1 },
            _ => Instr::Illegal,
        },

        // int -> f
        0b1101000 => match rs2 {
            0 => Instr::FcvtSW  { rd, rs1 },
            1 => Instr::FcvtSWu { rd, rs1 },
            2 => Instr::FcvtSL  { rd, rs1 },
            3 => Instr::FcvtSLu { rd, rs1 },
            _ => Instr::Illegal,
        },
        0b1101001 => match rs2 {
            0 => Instr::FcvtDW  { rd, rs1 },
            1 => Instr::FcvtDWu { rd, rs1 },
            2 => Instr::FcvtDL  { rd, rs1 },
            3 => Instr::FcvtDLu { rd, rs1 },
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
