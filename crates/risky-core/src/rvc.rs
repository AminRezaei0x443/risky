//! Expansion of 16-bit compressed (RVC) instructions.
//!
//! [`decompress`] maps each RV64C instruction to its equivalent 32-bit
//! encoding, which [`decode`](crate::decode()) then decodes. A compressed
//! instruction behaves exactly like its expansion, except that it is 2 bytes
//! long.

/// Expand the 16-bit compressed instruction `c` to its equivalent 32-bit
/// encoding.
///
/// Covers RV64C, including the double-precision loads and stores (`C.FLD`,
/// `C.FSD`, `C.FLDSP`, `C.FSDSP`). Returns 0, which
/// [`decode`](crate::decode()) treats as illegal, for:
///
/// - reserved encodings: the all-zero halfword, `C.ADDI4SPN`, `C.ADDI16SP`,
///   or `C.LUI` (any `rd`) with a zero immediate, `C.ADDIW`, `C.LWSP`,
///   `C.LDSP`, or `C.JR` with register `x0`, and the reserved opcode slots;
/// - any `c` whose low two bits are `0b11`, which is not a compressed
///   instruction.
///
/// HINT encodings expand to instructions with no architectural effect:
/// `C.NOP` with a non-zero immediate, `C.LI`, `C.LUI`, `C.MV`, and `C.SLLI`
/// with `rd` = `x0` become `addi x0, x0, 0`; `C.ADD` with `rd` = `x0` becomes
/// `add x0, x0, rs2`; `C.ADDI` with a zero immediate and `C.SLLI`, `C.SRLI`,
/// or `C.SRAI` with a zero shift amount become the same operation with a zero
/// operand.
///
/// # Examples
///
/// ```
/// use risky_core::{Instr, decode, rvc::decompress};
///
/// // c.li a0, -1  =>  addi a0, x0, -1
/// assert_eq!(decompress(0x557d), 0xfff0_0513);
/// assert_eq!(decode(decompress(0x557d)), Instr::Addi { rd: 10, rs1: 0, imm: -1 });
/// // The all-zero halfword is reserved.
/// assert_eq!(decompress(0x0000), 0);
/// ```
pub fn decompress(c: u16) -> u32 {
    let c = c as u32;
    let op = c & 0x3;
    let funct3 = (c >> 13) & 0x7;
    match (op, funct3) {
        // ---- Quadrant 0
        (0b00, 0b000) => {
            // c.addi4spn rd', sp, nzuimm  (nzuimm[5:4|9:6|2|3] from c[12:5])
            if c == 0 {
                return 0; // reserved (illegal)
            }
            let rdp = bits(c, 4, 2) as u8;
            let nzuimm = (bits(c, 12, 11) << 4)
                | (bits(c, 10, 7) << 6)
                | (bits(c, 6, 6) << 2)
                | (bits(c, 5, 5) << 3);
            if nzuimm == 0 {
                return 0;
            }
            encode_i(0b0010011, rd_p(rdp), 0b000, REG_SP, nzuimm as i32)
        }
        (0b00, 0b010) => {
            // c.lw rd', uimm(rs1')  (uimm[5:3|2|6] from c[12:10|6|5])
            let rdp = bits(c, 4, 2) as u8;
            let rs1p = bits(c, 9, 7) as u8;
            let uimm = (bits(c, 12, 10) << 3) | (bits(c, 6, 6) << 2) | (bits(c, 5, 5) << 6);
            encode_i(0b0000011, rd_p(rdp), 0b010, rd_p(rs1p), uimm as i32)
        }
        (0b00, 0b011) => {
            // c.ld rd', uimm(rs1')  (uimm[5:3|7:6] from c[12:10|6:5])
            let rdp = bits(c, 4, 2) as u8;
            let rs1p = bits(c, 9, 7) as u8;
            let uimm = (bits(c, 12, 10) << 3) | (bits(c, 6, 5) << 6);
            encode_i(0b0000011, rd_p(rdp), 0b011, rd_p(rs1p), uimm as i32)
        }
        (0b00, 0b110) => {
            // c.sw rs2', uimm(rs1')
            let rs2p = bits(c, 4, 2) as u8;
            let rs1p = bits(c, 9, 7) as u8;
            let uimm = (bits(c, 12, 10) << 3) | (bits(c, 6, 6) << 2) | (bits(c, 5, 5) << 6);
            encode_s(0b0100011, 0b010, rd_p(rs1p), rd_p(rs2p), uimm as i32)
        }
        (0b00, 0b111) => {
            // c.sd rs2', uimm(rs1')
            let rs2p = bits(c, 4, 2) as u8;
            let rs1p = bits(c, 9, 7) as u8;
            let uimm = (bits(c, 12, 10) << 3) | (bits(c, 6, 5) << 6);
            encode_s(0b0100011, 0b011, rd_p(rs1p), rd_p(rs2p), uimm as i32)
        }
        (0b00, 0b001) => {
            // c.fld rd', uimm(rs1')  (FP dest; same offset layout as c.ld)
            let rdp = bits(c, 4, 2) as u8;
            let rs1p = bits(c, 9, 7) as u8;
            let uimm = (bits(c, 12, 10) << 3) | (bits(c, 6, 5) << 6);
            encode_i(0b0000111, rd_p(rdp), 0b011, rd_p(rs1p), uimm as i32)
        }
        (0b00, 0b101) => {
            // c.fsd rs2', uimm(rs1')  (FP src; same offset layout as c.sd)
            let rs2p = bits(c, 4, 2) as u8;
            let rs1p = bits(c, 9, 7) as u8;
            let uimm = (bits(c, 12, 10) << 3) | (bits(c, 6, 5) << 6);
            encode_s(0b0100111, 0b011, rd_p(rs1p), rd_p(rs2p), uimm as i32)
        }
        // 0b00, 0b100 is reserved
        (0b00, 0b100) => 0,

        // ---- Quadrant 1
        (0b01, 0b000) => {
            // c.addi rd, nzimm  (rd = rs1; nzimm sign-ext)
            // also c.nop when rd=0 and imm=0
            let rd = bits(c, 11, 7) as u8;
            let imm = sext6((bits(c, 12, 12) << 5) | bits(c, 6, 2));
            if rd == 0 {
                // c.nop (always legal even if imm != 0; spec says imm==0 canonical)
                return encode_i(0b0010011, 0, 0b000, 0, 0);
            }
            encode_i(0b0010011, rd, 0b000, rd, imm)
        }
        (0b01, 0b001) => {
            // c.addiw rd, nzimm  (RV64-only). rd != 0 required.
            let rd = bits(c, 11, 7) as u8;
            if rd == 0 {
                return 0;
            }
            let imm = sext6((bits(c, 12, 12) << 5) | bits(c, 6, 2));
            encode_i(0b0011011, rd, 0b000, rd, imm)
        }
        (0b01, 0b010) => {
            // c.li rd, imm  (rd != 0 required by spec for canonical; rd=0 is HINT)
            let rd = bits(c, 11, 7) as u8;
            let imm = sext6((bits(c, 12, 12) << 5) | bits(c, 6, 2));
            if rd == 0 {
                return encode_i(0b0010011, 0, 0b000, 0, 0); // HINT -> nop
            }
            encode_i(0b0010011, rd, 0b000, 0, imm)
        }
        (0b01, 0b011) => {
            let rd = bits(c, 11, 7) as u8;
            if rd == 2 {
                // c.addi16sp: sp += nzimm. Per spec:
                //   imm[9]   = c[12]
                //   imm[8:7] = c[4:3]
                //   imm[6]   = c[5]
                //   imm[5]   = c[2]
                //   imm[4]   = c[6]
                //   imm[3:0] = 0
                let imm6 = (bits(c, 12, 12) << 5)
                    | (bits(c, 4, 3) << 3)
                    | (bits(c, 5, 5) << 2)
                    | (bits(c, 2, 2) << 1)
                    | (bits(c, 6, 6) << 0);
                let imm = sext10(imm6 << 4);
                if imm == 0 {
                    return 0;
                }
                encode_i(0b0010011, REG_SP, 0b000, REG_SP, imm)
            } else {
                // c.lui rd, nzimm  (rd != 0,2). nzimm == 0 is reserved for
                // every rd; rd == 0 with nzimm != 0 is a HINT.
                let imm6 = (bits(c, 12, 12) << 5) | bits(c, 6, 2);
                let imm = sext18(imm6 << 12);
                if imm == 0 {
                    return 0;
                }
                if rd == 0 {
                    return encode_i(0b0010011, 0, 0b000, 0, 0); // HINT -> nop
                }
                encode_u(0b0110111, rd, imm)
            }
        }
        (0b01, 0b100) => {
            // Sub-bunch: SRLI / SRAI / ANDI / sub group
            let funct2 = bits(c, 11, 10);
            let rdp = bits(c, 9, 7) as u8;
            let rd = rd_p(rdp);
            match funct2 {
                0b00 => {
                    // c.srli rd', rd', shamt6
                    let shamt = ((bits(c, 12, 12) << 5) | bits(c, 6, 2)) as u8;
                    encode_i_shift(rd, rd, 0b101, shamt, 0b000000)
                }
                0b01 => {
                    // c.srai rd', rd', shamt6
                    let shamt = ((bits(c, 12, 12) << 5) | bits(c, 6, 2)) as u8;
                    encode_i_shift(rd, rd, 0b101, shamt, 0b010000)
                }
                0b10 => {
                    // c.andi rd', rd', imm
                    let imm = sext6((bits(c, 12, 12) << 5) | bits(c, 6, 2));
                    encode_i(0b0010011, rd, 0b111, rd, imm)
                }
                _ => {
                    // funct2 = 11: register-register subgroup
                    let rs2p = bits(c, 4, 2) as u8;
                    let rs2 = rd_p(rs2p);
                    let f6 = bits(c, 15, 10);
                    match (bits(c, 6, 5), bits(c, 12, 12)) {
                        (0b00, 0) => encode_r(0b0110011, rd, 0b000, rd, rs2, 0b0100000), // c.sub
                        (0b01, 0) => encode_r(0b0110011, rd, 0b100, rd, rs2, 0b0000000), // c.xor
                        (0b10, 0) => encode_r(0b0110011, rd, 0b110, rd, rs2, 0b0000000), // c.or
                        (0b11, 0) => encode_r(0b0110011, rd, 0b111, rd, rs2, 0b0000000), // c.and
                        (0b00, 1) => encode_r(0b0111011, rd, 0b000, rd, rs2, 0b0100000), // c.subw
                        (0b01, 1) => encode_r(0b0111011, rd, 0b000, rd, rs2, 0b0000000), // c.addw
                        _ => {
                            let _ = f6;
                            0
                        }
                    }
                }
            }
        }
        (0b01, 0b101) => {
            // c.j offset
            let imm = sext12(j_imm_c(c));
            encode_j(0b1101111, 0, imm)
        }
        (0b01, 0b110) => {
            // c.beqz rs1', offset
            let rs1p = bits(c, 9, 7) as u8;
            let imm = sext9(b_imm_c(c));
            encode_b(0b1100011, 0b000, rd_p(rs1p), 0, imm)
        }
        (0b01, 0b111) => {
            // c.bnez rs1', offset
            let rs1p = bits(c, 9, 7) as u8;
            let imm = sext9(b_imm_c(c));
            encode_b(0b1100011, 0b001, rd_p(rs1p), 0, imm)
        }

        // ---- Quadrant 2
        (0b10, 0b000) => {
            // c.slli rd, shamt6
            let rd = bits(c, 11, 7) as u8;
            let shamt = ((bits(c, 12, 12) << 5) | bits(c, 6, 2)) as u8;
            if rd == 0 {
                return encode_i(0b0010011, 0, 0b000, 0, 0); // HINT
            }
            encode_i_shift(rd, rd, 0b001, shamt, 0b000000)
        }
        (0b10, 0b010) => {
            // c.lwsp rd, uimm(sp)  (rd != 0)
            let rd = bits(c, 11, 7) as u8;
            if rd == 0 {
                return 0;
            }
            let uimm = (bits(c, 3, 2) << 6) | (bits(c, 12, 12) << 5) | (bits(c, 6, 4) << 2);
            encode_i(0b0000011, rd, 0b010, REG_SP, uimm as i32)
        }
        (0b10, 0b011) => {
            // c.ldsp rd, uimm(sp)  (rd != 0)
            let rd = bits(c, 11, 7) as u8;
            if rd == 0 {
                return 0;
            }
            let uimm = (bits(c, 4, 2) << 6) | (bits(c, 12, 12) << 5) | (bits(c, 6, 5) << 3);
            encode_i(0b0000011, rd, 0b011, REG_SP, uimm as i32)
        }
        (0b10, 0b100) => {
            // bit 12 + rs2 + rd switches between MV/ADD/JR/JALR/EBREAK
            let bit12 = bits(c, 12, 12);
            let rd_rs1 = bits(c, 11, 7) as u8;
            let rs2 = bits(c, 6, 2) as u8;
            match (bit12, rd_rs1, rs2) {
                // c.jr x0 is reserved.
                (0, 0, 0) => 0,
                // c.mv x0, rs2 (rs2 != 0) is a HINT -> nop.
                (0, 0, _) => encode_i(0b0010011, 0, 0b000, 0, 0),
                (0, r, 0) => {
                    // c.jr rs1   (rs1 != 0): jalr x0, rs1, 0
                    encode_i(0b1100111, 0, 0b000, r, 0)
                }
                (0, rd, rs2) => {
                    // c.mv rd, rs2: add rd, x0, rs2
                    encode_r(0b0110011, rd, 0b000, 0, rs2, 0b0000000)
                }
                (1, 0, 0) => {
                    // c.ebreak
                    0x00100073
                }
                (1, r, 0) => {
                    // c.jalr rs1: jalr x1, rs1, 0
                    encode_i(0b1100111, 1, 0b000, r, 0)
                }
                (1, rd, rs2) => {
                    // c.add rd, rd, rs2
                    encode_r(0b0110011, rd, 0b000, rd, rs2, 0b0000000)
                }
                _ => 0,
            }
        }
        (0b10, 0b110) => {
            // c.swsp rs2, uimm(sp)
            let rs2 = bits(c, 6, 2) as u8;
            let uimm = (bits(c, 8, 7) << 6) | (bits(c, 12, 9) << 2);
            encode_s(0b0100011, 0b010, REG_SP, rs2, uimm as i32)
        }
        (0b10, 0b111) => {
            // c.sdsp rs2, uimm(sp)
            let rs2 = bits(c, 6, 2) as u8;
            let uimm = (bits(c, 9, 7) << 6) | (bits(c, 12, 10) << 3);
            encode_s(0b0100011, 0b011, REG_SP, rs2, uimm as i32)
        }
        (0b10, 0b001) => {
            // c.fldsp rd, uimm(sp)  (FP dest; f0 is valid, no rd!=0 check)
            let rd = bits(c, 11, 7) as u8;
            let uimm = (bits(c, 4, 2) << 6) | (bits(c, 12, 12) << 5) | (bits(c, 6, 5) << 3);
            encode_i(0b0000111, rd, 0b011, REG_SP, uimm as i32)
        }
        (0b10, 0b101) => {
            // c.fsdsp rs2, uimm(sp)  (FP src)
            let rs2 = bits(c, 6, 2) as u8;
            let uimm = (bits(c, 9, 7) << 6) | (bits(c, 12, 10) << 3);
            encode_s(0b0100111, 0b011, REG_SP, rs2, uimm as i32)
        }

        // Quadrant 3 is full 32-bit form; not handled here.
        _ => 0,
    }
}

// ---- helpers

const REG_SP: u8 = 2;

#[inline]
fn bits(v: u32, hi: u32, lo: u32) -> u32 {
    (v >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

#[inline]
fn rd_p(rdp3: u8) -> u8 {
    rdp3 + 8 // x8..x15
}

fn sext6(v: u32) -> i32 {
    // 6-bit sign-extend
    let v = v & 0x3f;
    if v & 0x20 != 0 { (v as i32) | !0x3f } else { v as i32 }
}

fn sext9(v: u32) -> i32 {
    let v = v & 0x1ff;
    if v & 0x100 != 0 { (v as i32) | !0x1ff } else { v as i32 }
}

fn sext10(v: u32) -> i32 {
    let v = v & 0x3ff;
    if v & 0x200 != 0 { (v as i32) | !0x3ff } else { v as i32 }
}

fn sext12(v: u32) -> i32 {
    let v = v & 0xfff;
    if v & 0x800 != 0 { (v as i32) | !0xfff } else { v as i32 }
}

fn sext18(v: u32) -> i32 {
    let v = v & 0x3ffff;
    if v & 0x20000 != 0 { (v as i32) | !0x3ffff } else { v as i32 }
}

fn j_imm_c(c: u32) -> u32 {
    // c.j offset[11|4|9:8|10|6|7|3:1|5] from c[12|11|10:9|8|7|6|5:3|2]
    (bits(c, 12, 12) << 11)
        | (bits(c, 11, 11) << 4)
        | (bits(c, 10, 9) << 8)
        | (bits(c, 8, 8) << 10)
        | (bits(c, 7, 7) << 6)
        | (bits(c, 6, 6) << 7)
        | (bits(c, 5, 3) << 1)
        | (bits(c, 2, 2) << 5)
}

fn b_imm_c(c: u32) -> u32 {
    // c.beqz offset[8|4:3|7:6|2:1|5] from c[12|11:10|6:5|4:3|2]
    (bits(c, 12, 12) << 8)
        | (bits(c, 11, 10) << 3)
        | (bits(c, 6, 5) << 6)
        | (bits(c, 4, 3) << 1)
        | (bits(c, 2, 2) << 5)
}

// ---- 32-bit RV instruction encoders

fn encode_r(opcode: u32, rd: u8, funct3: u32, rs1: u8, rs2: u8, funct7: u32) -> u32 {
    opcode
        | ((rd as u32 & 0x1f) << 7)
        | (funct3 << 12)
        | ((rs1 as u32 & 0x1f) << 15)
        | ((rs2 as u32 & 0x1f) << 20)
        | (funct7 << 25)
}

fn encode_i(opcode: u32, rd: u8, funct3: u32, rs1: u8, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xfff;
    opcode
        | ((rd as u32 & 0x1f) << 7)
        | (funct3 << 12)
        | ((rs1 as u32 & 0x1f) << 15)
        | (imm << 20)
}

fn encode_i_shift(rd: u8, rs1: u8, funct3: u32, shamt: u8, funct6: u32) -> u32 {
    0b0010011
        | ((rd as u32 & 0x1f) << 7)
        | (funct3 << 12)
        | ((rs1 as u32 & 0x1f) << 15)
        | ((shamt as u32 & 0x3f) << 20)
        | (funct6 << 26)
}

fn encode_s(opcode: u32, funct3: u32, rs1: u8, rs2: u8, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xfff;
    let imm_lo = imm & 0x1f;
    let imm_hi = (imm >> 5) & 0x7f;
    opcode
        | (imm_lo << 7)
        | (funct3 << 12)
        | ((rs1 as u32 & 0x1f) << 15)
        | ((rs2 as u32 & 0x1f) << 20)
        | (imm_hi << 25)
}

fn encode_b(opcode: u32, funct3: u32, rs1: u8, rs2: u8, imm: i32) -> u32 {
    let imm = imm as u32;
    let bit12 = (imm >> 12) & 1;
    let bit11 = (imm >> 11) & 1;
    let bits10_5 = (imm >> 5) & 0x3f;
    let bits4_1 = (imm >> 1) & 0xf;
    opcode
        | (bit11 << 7)
        | (bits4_1 << 8)
        | (funct3 << 12)
        | ((rs1 as u32 & 0x1f) << 15)
        | ((rs2 as u32 & 0x1f) << 20)
        | (bits10_5 << 25)
        | (bit12 << 31)
}

fn encode_u(opcode: u32, rd: u8, imm: i32) -> u32 {
    opcode | ((rd as u32 & 0x1f) << 7) | (imm as u32 & 0xfffff000)
}

fn encode_j(opcode: u32, rd: u8, imm: i32) -> u32 {
    let imm = imm as u32;
    let bit20 = (imm >> 20) & 1;
    let bits19_12 = (imm >> 12) & 0xff;
    let bit11 = (imm >> 11) & 1;
    let bits10_1 = (imm >> 1) & 0x3ff;
    opcode
        | ((rd as u32 & 0x1f) << 7)
        | (bits19_12 << 12)
        | (bit11 << 20)
        | (bits10_1 << 21)
        | (bit20 << 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{Instr, decode};

    fn d(c: u16) -> Instr {
        decode(decompress(c))
    }

    #[test]
    fn c_addi_x8_1() {
        // c.addi x8, 1 -> addi x8, x8, 1 = 0x00140413
        // c.addi encoding: 000 [1] 01000 [0_0001] 01
        //                    funct3=000  bit12=1  rd=01000(x8)  imm[4:0]=00001  op=01
        let c: u16 = 0b000_0_01000_00001_01;
        assert_eq!(d(c), Instr::Addi { rd: 8, rs1: 8, imm: 1 });
    }

    #[test]
    fn c_li_x10_neg1() {
        // c.li x10, -1
        // funct3=010 bit12=1 rd=01010 imm[4:0]=11111 op=01
        let c: u16 = 0b010_1_01010_11111_01;
        assert_eq!(d(c), Instr::Addi { rd: 10, rs1: 0, imm: -1 });
    }

    #[test]
    fn c_mv_x10_x11() {
        // c.mv rd, rs2 -> add rd, x0, rs2
        // op=10 funct3=100 bit12=0 rd=01010 rs2=01011 op=10
        let c: u16 = 0b100_0_01010_01011_10;
        assert_eq!(d(c), Instr::Add { rd: 10, rs1: 0, rs2: 11 });
    }

    #[test]
    fn c_jr_x1() {
        // c.jr x1 -> jalr x0, x1, 0
        // op=10 funct3=100 bit12=0 rs1=00001 rs2=00000 op=10
        let c: u16 = 0b100_0_00001_00000_10;
        assert_eq!(d(c), Instr::Jalr { rd: 0, rs1: 1, imm: 0 });
    }

    #[test]
    fn c_ebreak() {
        let c: u16 = 0b100_1_00000_00000_10;
        assert_eq!(d(c), Instr::Ebreak);
    }

    #[test]
    fn c_addi16sp_pos() {
        // c.addi16sp sp, 0x1f0  (encoded 0x617d)
        assert_eq!(d(0x617d), Instr::Addi { rd: 2, rs1: 2, imm: 0x1f0 });
    }

    #[test]
    fn c_addi16sp_neg() {
        // c.addi16sp sp, -0x200  (encoded 0x7101)
        assert_eq!(d(0x7101), Instr::Addi { rd: 2, rs1: 2, imm: -0x200 });
    }

    #[test]
    fn c_addi4spn_imm4() {
        // c.addi4spn x8, sp, 4
        // nzuimm[2] is c[6]; imm=4 means bit 2 set -> c[6]=1.
        // c = funct3(000) | c[12:5]=00000010 | rd'=000(x8) | op=00
        let c: u16 = 0b000_00000010_000_00;
        assert_eq!(d(c), Instr::Addi { rd: 8, rs1: 2, imm: 4 });
    }

    #[test]
    fn c_addi4spn_imm8() {
        // c.addi4spn x8, sp, 8
        // nzuimm[3] is c[5]; imm=8 means bit 3 set -> c[5]=1.
        // c = funct3(000) | c[12:5]=00000001 | rd'=000(x8) | op=00
        let c: u16 = 0b000_00000001_000_00;
        assert_eq!(d(c), Instr::Addi { rd: 8, rs1: 2, imm: 8 });
    }
}
