//! Pseudo-random guest blocks in the subset the JIT's IR path accepts.
//!
//! Registers come from a small pool so that values alias and get reused,
//! which is what CSE and store-to-load forwarding look for, and memory
//! offsets come from a small set so that stores and loads overlap.

use risky_core::Instr;

/// A xorshift generator.
pub struct Rng(u64);

impl Rng {
    /// A generator seeded with `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A number below `n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }

    /// A value biased toward boundaries.
    pub fn value(&mut self) -> u64 {
        match self.below(8) {
            0 => 0,
            1 => u64::MAX,
            2 => self.below(16),
            3 => 1 << self.below(64),
            4 => i64::MIN as u64,
            5 => 0x8000_0000,
            _ => self.next_u64(),
        }
    }
}

/// A guest block: body instructions and a terminator, each with its PC and
/// length in bytes.
#[derive(Clone, Debug)]
pub struct GuestBlock {
    pub body: Vec<(u64, Instr, u64)>,
    pub term: (u64, Instr, u64),
}

const REGS: [u8; 6] = [0, 5, 6, 7, 10, 11];
const BASE_PC: u64 = 0x1_0000;

fn reg(rng: &mut Rng) -> u8 {
    REGS[rng.below(REGS.len() as u64) as usize]
}

fn imm12(rng: &mut Rng) -> i64 {
    match rng.below(4) {
        0 => 0,
        1 => -1,
        2 => rng.below(16) as i64 - 8,
        _ => (rng.next_u64() as i64) >> 52,
    }
}

/// A memory offset from a small overlapping set.
fn offset(rng: &mut Rng) -> i64 {
    [0, 1, 2, 4, 8, -8][rng.below(6) as usize]
}

/// One random body instruction, and its length.
pub fn random_instr(rng: &mut Rng) -> (Instr, u64) {
    use Instr::*;
    let (rd, rs1, rs2) = (reg(rng), reg(rng), reg(rng));
    let imm = imm12(rng);
    let sh = rng.below(64) as u8;
    let shw = rng.below(32) as u8;
    let ofs = offset(rng);
    let upper = ((rng.next_u64() as i64) >> 44) << 12;
    let i = match rng.below(60) {
        0 => Lui { rd, imm: upper },
        1 => Auipc { rd, imm: upper },
        2 => return (FusedLuiAddi { rd, imm: upper.wrapping_add(imm) }, 8),
        3 => return (FusedAuipcAddi { rd, imm: upper.wrapping_add(imm) }, 8),
        4 => Addi { rd, rs1, imm },
        5 => Slti { rd, rs1, imm },
        6 => Sltiu { rd, rs1, imm },
        7 => Xori { rd, rs1, imm },
        8 => Ori { rd, rs1, imm },
        9 => Andi { rd, rs1, imm },
        10 => Slli { rd, rs1, shamt: sh },
        11 => Srli { rd, rs1, shamt: sh },
        12 => Srai { rd, rs1, shamt: sh },
        13 => Add { rd, rs1, rs2 },
        14 => Sub { rd, rs1, rs2 },
        15 => Sll { rd, rs1, rs2 },
        16 => Slt { rd, rs1, rs2 },
        17 => Sltu { rd, rs1, rs2 },
        18 => Xor { rd, rs1, rs2 },
        19 => Srl { rd, rs1, rs2 },
        20 => Sra { rd, rs1, rs2 },
        21 => Or { rd, rs1, rs2 },
        22 => And { rd, rs1, rs2 },
        23 => Addiw { rd, rs1, imm },
        24 => Slliw { rd, rs1, shamt: shw },
        25 => Srliw { rd, rs1, shamt: shw },
        26 => Sraiw { rd, rs1, shamt: shw },
        27 => Addw { rd, rs1, rs2 },
        28 => Subw { rd, rs1, rs2 },
        29 => Sllw { rd, rs1, rs2 },
        30 => Srlw { rd, rs1, rs2 },
        31 => Sraw { rd, rs1, rs2 },
        32 => Mul { rd, rs1, rs2 },
        33 => Mulh { rd, rs1, rs2 },
        34 => Mulhsu { rd, rs1, rs2 },
        35 => Mulhu { rd, rs1, rs2 },
        36 => Div { rd, rs1, rs2 },
        37 => Divu { rd, rs1, rs2 },
        38 => Rem { rd, rs1, rs2 },
        39 => Remu { rd, rs1, rs2 },
        40 => Mulw { rd, rs1, rs2 },
        41 => Divw { rd, rs1, rs2 },
        42 => Divuw { rd, rs1, rs2 },
        43 => Remw { rd, rs1, rs2 },
        44 => Remuw { rd, rs1, rs2 },
        45 => Lb { rd, rs1, imm: ofs },
        46 => Lh { rd, rs1, imm: ofs },
        47 => Lw { rd, rs1, imm: ofs },
        48 => Ld { rd, rs1, imm: ofs },
        49 => Lbu { rd, rs1, imm: ofs },
        50 => Lhu { rd, rs1, imm: ofs },
        51 => Lwu { rd, rs1, imm: ofs },
        52 | 53 => Sb { rs1, rs2, imm: ofs },
        54 => Sh { rs1, rs2, imm: ofs },
        55 | 56 => Sw { rs1, rs2, imm: ofs },
        _ => Sd { rs1, rs2, imm: ofs },
    };
    (i, 4)
}

/// A random terminator.
pub fn random_terminator(rng: &mut Rng) -> (Instr, u64) {
    use Instr::*;
    let (rd, rs1, rs2) = (reg(rng), reg(rng), reg(rng));
    let imm = (rng.below(64) as i64 - 32) * 2;
    let i = match rng.below(10) {
        0 => Beq { rs1, rs2, imm },
        1 => Bne { rs1, rs2, imm },
        2 => Blt { rs1, rs2, imm },
        3 => Bge { rs1, rs2, imm },
        4 => Bltu { rs1, rs2, imm },
        5 => Bgeu { rs1, rs2, imm },
        6 => Jal { rd, imm: imm * 64 },
        7 => return (FusedAuipcJalr { rd, imm: imm * 1000 + 1 }, 8),
        _ => Jalr { rd, rs1, imm: imm12(rng) },
    };
    (i, 4)
}

/// A load reading back what a store wrote: the same base and offset, at
/// the store's width (usually) or another.
fn load_after(rng: &mut Rng, rs1: u8, imm: i64, bytes: u32) -> Instr {
    use Instr::*;
    let rd = reg(rng);
    let bytes = if rng.below(4) == 0 { [1, 2, 4, 8][rng.below(4) as usize] } else { bytes };
    let signed = rng.below(2) == 0;
    match (bytes, signed) {
        (1, true) => Lb { rd, rs1, imm },
        (1, false) => Lbu { rd, rs1, imm },
        (2, true) => Lh { rd, rs1, imm },
        (2, false) => Lhu { rd, rs1, imm },
        (4, true) => Lw { rd, rs1, imm },
        (4, false) => Lwu { rd, rs1, imm },
        _ => Ld { rd, rs1, imm },
    }
}

/// A random block without memory accesses, multiplications into the high
/// half, or divisions: the subset the x86-64 IR backend compiles.
pub fn random_alu_block(rng: &mut Rng) -> GuestBlock {
    use Instr::*;
    let n = 1 + rng.below(12);
    let mut pc = BASE_PC;
    let mut body = Vec::new();
    while body.len() < n as usize {
        let (i, len) = random_instr(rng);
        if matches!(
            i,
            Lb { .. } | Lh { .. } | Lw { .. } | Ld { .. } | Lbu { .. } | Lhu { .. } | Lwu { .. }
                | Sb { .. } | Sh { .. } | Sw { .. } | Sd { .. } | Mulh { .. } | Mulhsu { .. } | Mulhu { .. }
                | Div { .. } | Divu { .. } | Rem { .. } | Remu { .. } | Divw { .. } | Divuw { .. }
                | Remw { .. } | Remuw { .. }
        ) {
            continue;
        }
        body.push((pc, i, len));
        pc += len;
    }
    let (t, len) = loop {
        let t = random_terminator(rng);
        if !matches!(t.0, Jalr { .. }) {
            break t;
        }
    };
    GuestBlock { body, term: (pc, t, len) }
}

/// A random block of 1 to 12 body instructions and a terminator. A third
/// of the instructions after a store are loads reading it back, which is
/// what store-to-load forwarding looks for.
pub fn random_block(rng: &mut Rng) -> GuestBlock {
    let n = 1 + rng.below(12);
    let mut pc = BASE_PC;
    let mut body = Vec::new();
    let mut stores: Vec<(u8, i64, u32)> = Vec::new();
    for _ in 0..n {
        let (i, len) = if !stores.is_empty() && rng.below(3) == 0 {
            let (rs1, imm, bytes) = stores[rng.below(stores.len() as u64) as usize];
            (load_after(rng, rs1, imm, bytes), 4)
        } else {
            random_instr(rng)
        };
        match i {
            Instr::Sb { rs1, imm, .. } => stores.push((rs1, imm, 1)),
            Instr::Sh { rs1, imm, .. } => stores.push((rs1, imm, 2)),
            Instr::Sw { rs1, imm, .. } => stores.push((rs1, imm, 4)),
            Instr::Sd { rs1, imm, .. } => stores.push((rs1, imm, 8)),
            _ => {}
        }
        body.push((pc, i, len));
        pc += len;
    }
    let (t, len) = random_terminator(rng);
    GuestBlock { body, term: (pc, t, len) }
}
