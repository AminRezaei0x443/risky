//! RV64I decoder. Pure function: `u32 -> Instr` (or `Illegal`).
//!
//! v0 covers the unprivileged RV64I base. M/A/F/D/C land in M1.

/// Decoded RV64I instruction. Field naming matches the ISA manual.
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

    // ---- Fence / system
    Fence,
    FenceI,
    Ecall,
    Ebreak,

    Illegal,
}

/// Decode one 32-bit RV64I word. Returns [`Instr::Illegal`] for anything
/// outside RV64I (M/A/F/D/C land in M1).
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

        0b0001111 => match funct3 {
            0b000 => Instr::Fence,
            0b001 => Instr::FenceI,
            _ => Instr::Illegal,
        },

        0b1110011 => {
            // SYSTEM. v0: ECALL/EBREAK only. CSR ops are illegal until Zicsr lands.
            if funct3 == 0 && rd == 0 && rs1 == 0 {
                let imm = (raw >> 20) & 0xfff;
                match imm {
                    0x000 => Instr::Ecall,
                    0x001 => Instr::Ebreak,
                    _ => Instr::Illegal,
                }
            } else {
                Instr::Illegal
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
        _ => Instr::Illegal,
    }
}

fn decode_op_32(rd: u8, rs1: u8, rs2: u8, funct3: u8, funct7: u8) -> Instr {
    match (funct3, funct7) {
        (0b000, 0b0000000) => Instr::Addw { rd, rs1, rs2 },
        (0b000, 0b0100000) => Instr::Subw { rd, rs1, rs2 },
        (0b001, 0b0000000) => Instr::Sllw { rd, rs1, rs2 },
        (0b101, 0b0000000) => Instr::Srlw { rd, rs1, rs2 },
        (0b101, 0b0100000) => Instr::Sraw { rd, rs1, rs2 },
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
