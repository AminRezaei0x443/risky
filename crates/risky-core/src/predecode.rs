//! Eager instruction predecoder.
//!
//! Walks executable bytes at module-load time and produces an array of
//! already-decoded `Instr` slots, indexed by `(pc - base_pc) / 2`. The
//! fast interpreter looks up the slot directly instead of fetching +
//! decoding each iteration.
//!
//! M2.1: slot-per-2-bytes (since IALIGN = 16 with C). Future M2.2 layers
//! a basic-block table on top to enable block-level budget charging and
//! direct branch-target indexing.

use crate::decode::{Instr, decode};
use crate::rvc::decompress;
use alloc::vec::Vec;

/// A predecoded entry. `length` is 2 for compressed, 4 for normal.
/// Slots that fall in the middle of a 4-byte instruction carry
/// `length = 0` and `instr = Illegal` as a sentinel — they should never
/// be entered directly via PC alignment with IALIGN = 16.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct Slot {
    pub instr: Instr,
    pub length: u8,
}

impl Slot {
    pub const MID: Slot = Slot { instr: Instr::Illegal, length: 0 };
}

/// A contiguous region of predecoded executable bytes.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PredecodedRegion {
    /// Lowest guest PC covered by this region.
    pub base_pc: u64,
    /// One slot per 2-byte half-word in the region. Length is total bytes / 2.
    pub slots: Vec<Slot>,
}

impl PredecodedRegion {
    /// Predecode a contiguous byte range whose first byte sits at `base_pc`.
    /// `bytes.len()` must be even. Runs a fusion pass after the initial
    /// per-instruction decode.
    pub fn from_bytes(base_pc: u64, bytes: &[u8]) -> Self {
        let nhalves = bytes.len() / 2;
        let mut slots = Vec::with_capacity(nhalves);
        slots.resize(nhalves, Slot::MID);

        let mut i = 0;
        while i + 2 <= bytes.len() {
            let lo = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
            if (lo & 0b11) != 0b11 {
                slots[i / 2] = Slot {
                    instr: decode(decompress(lo)),
                    length: 2,
                };
                i += 2;
            } else if i + 4 <= bytes.len() {
                let hi = u16::from_le_bytes([bytes[i + 2], bytes[i + 3]]);
                let raw = u32::from(lo) | (u32::from(hi) << 16);
                slots[i / 2] = Slot { instr: decode(raw), length: 4 };
                slots[i / 2 + 1] = Slot::MID;
                i += 4;
            } else {
                i += 2;
            }
        }

        let mut region = Self { base_pc, slots };
        region.fuse();
        region
    }

    /// Apply macro-op fusion within this region. Each fused pair leaves
    /// the second-instruction slot intact (so any inbound branch target
    /// still works) and replaces the first slot with a fused-op whose
    /// `length` covers both originals.
    fn fuse(&mut self) {
        use crate::decode::Instr;
        let n = self.slots.len();
        let mut i = 0;
        while i < n {
            let s1 = self.slots[i];
            if s1.length != 4 {
                // Only fuse 4-byte + 4-byte pairs for now.
                i += if s1.length == 0 { 1 } else { (s1.length / 2) as usize };
                continue;
            }
            let j = i + 2; // 4 bytes = 2 half-words ahead
            if j >= n {
                i += 2;
                continue;
            }
            let s2 = self.slots[j];
            if s2.length != 4 {
                i += 2;
                continue;
            }
            let fused = match (s1.instr, s2.instr) {
                // AUIPC rd, immA ; ADDI rd, rd, immB  =>  rd = pc + (immA + immB)
                (
                    Instr::Auipc { rd: rd1, imm: imm1 },
                    Instr::Addi { rd: rd2, rs1, imm: imm2 },
                ) if rd1 != 0 && rd1 == rd2 && rd1 == rs1 => {
                    Some(Instr::FusedAuipcAddi { rd: rd1, imm: imm1.wrapping_add(imm2) })
                }
                // LUI rd, immA ; ADDI rd, rd, immB  =>  rd = immA + immB
                (
                    Instr::Lui { rd: rd1, imm: imm1 },
                    Instr::Addi { rd: rd2, rs1, imm: imm2 },
                ) if rd1 != 0 && rd1 == rd2 && rd1 == rs1 => {
                    Some(Instr::FusedLuiAddi { rd: rd1, imm: imm1.wrapping_add(imm2) })
                }
                // AUIPC rd, immA ; JALR rd_link, rd, immB  =>  jump (pc + immA + immB),
                // link rd_link. Required: JALR's rs1 matches AUIPC's rd.
                (
                    Instr::Auipc { rd: rd_auipc, imm: imm1 },
                    Instr::Jalr { rd: rd_link, rs1, imm: imm2 },
                ) if rd_auipc != 0 && rd_auipc == rs1 => {
                    Some(Instr::FusedAuipcJalr { rd: rd_link, imm: imm1.wrapping_add(imm2) })
                }
                // SLLI rd, rs, 32 ; SRLI rd, rd, 32  =>  zero-extend lower 32
                (
                    Instr::Slli { rd: rd1, rs1: rs_a, shamt: 32 },
                    Instr::Srli { rd: rd2, rs1: rs_b, shamt: 32 },
                ) if rd1 != 0 && rd1 == rd2 && rd1 == rs_b => {
                    Some(Instr::FusedZext32 { rd: rd1, rs1: rs_a })
                }
                // SLLI rd, rs, 32 ; SRAI rd, rd, 32  =>  sign-extend lower 32
                (
                    Instr::Slli { rd: rd1, rs1: rs_a, shamt: 32 },
                    Instr::Srai { rd: rd2, rs1: rs_b, shamt: 32 },
                ) if rd1 != 0 && rd1 == rd2 && rd1 == rs_b => {
                    Some(Instr::FusedSext32 { rd: rd1, rs1: rs_a })
                }
                _ => None,
            };
            if let Some(f) = fused {
                self.slots[i] = Slot { instr: f, length: 8 };
                // Leave self.slots[j] alone so inbound branches still work.
                i += 4; // advance past the pair (4 half-words)
            } else {
                i += 2;
            }
        }
    }

    #[inline]
    pub fn end_pc(&self) -> u64 {
        self.base_pc + (self.slots.len() as u64) * 2
    }

    #[inline]
    pub fn contains(&self, pc: u64) -> bool {
        pc >= self.base_pc && pc < self.end_pc()
    }

    #[inline]
    pub fn slot(&self, pc: u64) -> Option<&Slot> {
        if !self.contains(pc) || (pc & 1) != 0 {
            return None;
        }
        let off = ((pc - self.base_pc) / 2) as usize;
        let s = &self.slots[off];
        if s.length == 0 { None } else { Some(s) }
    }
}

/// Collection of predecoded regions for a module. Lookup is linear in the
/// number of regions (typically 1–3 for a small binary) and O(1) within
/// a region.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Predecoded {
    pub regions: Vec<PredecodedRegion>,
}

impl Predecoded {
    pub fn new() -> Self {
        Self { regions: Vec::new() }
    }

    pub fn push_region(&mut self, region: PredecodedRegion) {
        self.regions.push(region);
    }

    #[inline]
    pub fn slot(&self, pc: u64) -> Option<&Slot> {
        for r in &self.regions {
            if r.contains(pc) {
                return r.slot(pc);
            }
        }
        None
    }
}
