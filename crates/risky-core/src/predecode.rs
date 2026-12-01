//! Ahead-of-time decoding of executable code for [`step_fast`](crate::step_fast).
//!
//! [`PredecodedRegion::from_bytes`] decodes a byte range once into one
//! [`Slot`] per 2-byte parcel, indexed by `(pc - base_pc) / 2`. Compressed
//! instructions are expanded, and some pairs of adjacent instructions are fused
//! into a single [`Instr`]. [`step_fast`](crate::step_fast) executes from these
//! slots instead of fetching and decoding guest memory on every step.
//!
//! Slots are a snapshot of the bytes passed in. Later writes to guest memory,
//! permission changes, and `FENCE.I` do not update them.

use crate::decode::{Instr, decode};
use crate::rvc::decompress;
use alloc::vec::Vec;

/// The decoded instruction starting at one 2-byte-aligned address.
#[derive(Clone, Copy, Debug)]
pub struct Slot {
    /// The decoded instruction, which is [`Instr::Illegal`] for an encoding
    /// the decoder rejects.
    pub instr: Instr,
    /// Bytes covered by `instr`: 2 for a compressed instruction, 4 for a
    /// 32-bit one, 8 for a fused pair, or 0 for [`Slot::MID`].
    pub length: u8,
}

impl Slot {
    /// Placeholder for a parcel where no instruction starts in the linear
    /// decode: the second half of a 32-bit instruction, or a trailing
    /// first half whose second half lies past the end of the region.
    /// [`PredecodedRegion::slot`] returns `None` for it.
    pub const MID: Slot = Slot { instr: Instr::Illegal, length: 0 };
}

/// A contiguous region of predecoded executable bytes.
#[derive(Clone, Debug)]
pub struct PredecodedRegion {
    /// Lowest guest PC covered by this region.
    pub base_pc: u64,
    /// One slot per 2-byte parcel: `slots[i]` describes the instruction at
    /// `base_pc + 2 * i`.
    pub slots: Vec<Slot>,
}

impl PredecodedRegion {
    /// Decode `bytes`, whose first byte is at guest address `base_pc`.
    ///
    /// Decoding is linear from `base_pc`: each instruction's length is taken
    /// from its low two bits, and the parcel after a 32-bit instruction becomes
    /// [`Slot::MID`]. A trailing odd byte is ignored. A 32-bit instruction cut
    /// off by the end of `bytes` is left as [`Slot::MID`], so `step_fast`
    /// falls back to fetching it from memory.
    ///
    /// A fusion pass then rewrites the first slot of these adjacent 32-bit
    /// pairs into a fused [`Instr`] with `length` 8, leaving the second slot
    /// unchanged so that a jump to it still executes the original instruction
    /// (`r` is any register other than `x0`):
    ///
    /// | Pair | Fused variant |
    /// |---|---|
    /// | `AUIPC r, a` + `ADDI r, r, b` | [`Instr::FusedAuipcAddi`] |
    /// | `LUI r, a` + `ADDI r, r, b` | [`Instr::FusedLuiAddi`] |
    /// | `AUIPC r, a` + `JALR r, r, b` | [`Instr::FusedAuipcJalr`] |
    /// | `SLLI r, rs, 32` + `SRLI r, r, 32` | [`Instr::FusedZext32`] |
    /// | `SLLI r, rs, 32` + `SRAI r, r, 32` | [`Instr::FusedSext32`] |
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
                // AUIPC rd, immA ; JALR rd, rd, immB  =>  jump (pc + immA + immB),
                // link rd. JALR's rs1 and rd must both be AUIPC's rd (the `call`
                // form): the fused op writes only the link register, so a pair
                // whose AUIPC target differs from the link register (the `tail`
                // form, `jalr x0, t`) must stay unfused to keep the AUIPC write.
                (
                    Instr::Auipc { rd: rd_auipc, imm: imm1 },
                    Instr::Jalr { rd: rd_link, rs1, imm: imm2 },
                ) if rd_auipc != 0 && rd_auipc == rs1 && rd_auipc == rd_link => {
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

    /// Address one past the last byte covered by the region:
    /// `base_pc + 2 * slots.len()`.
    #[inline]
    pub fn end_pc(&self) -> u64 {
        self.base_pc + (self.slots.len() as u64) * 2
    }

    /// Return `true` if `pc` is in `base_pc..end_pc()`.
    #[inline]
    pub fn contains(&self, pc: u64) -> bool {
        pc >= self.base_pc && pc < self.end_pc()
    }

    /// Return the slot for the instruction starting at `pc`, or `None` if
    /// `pc` is outside the region, odd, or a [`Slot::MID`] parcel.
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

/// The predecoded regions of one program, such as its executable segments.
///
/// Lookup scans the regions in order, so its cost is linear in the number of
/// regions and constant within a region.
///
/// # Examples
///
/// ```
/// use risky_core::{Instr, Predecoded, PredecodedRegion};
///
/// let code: Vec<u8> = [
///     0x0000_1517u32, // auipc a0, 0x1
///     0x0105_0513,    // addi  a0, a0, 16
/// ]
/// .iter()
/// .flat_map(|w| w.to_le_bytes())
/// .collect();
///
/// let mut pre = Predecoded::new();
/// pre.push_region(PredecodedRegion::from_bytes(0x1000, &code));
///
/// // The pair is fused into one 8-byte slot at the first address...
/// let first = pre.slot(0x1000).unwrap();
/// assert_eq!(first.instr, Instr::FusedAuipcAddi { rd: 10, imm: 0x1010 });
/// assert_eq!(first.length, 8);
/// // ...and the second instruction is still available on its own.
/// assert_eq!(pre.slot(0x1004).unwrap().instr, Instr::Addi { rd: 10, rs1: 10, imm: 16 });
/// // The second half of a 32-bit instruction has no slot.
/// assert!(pre.slot(0x1002).is_none());
/// ```
#[derive(Clone, Debug, Default)]
pub struct Predecoded {
    /// The regions, searched in order by [`slot`](Self::slot).
    pub regions: Vec<PredecodedRegion>,
}

impl Predecoded {
    /// Create an empty collection.
    pub fn new() -> Self {
        Self { regions: Vec::new() }
    }

    /// Append `region`. Regions are not checked for overlap.
    pub fn push_region(&mut self, region: PredecodedRegion) {
        self.regions.push(region);
    }

    /// Whether every region is executable in `mem`. When it is not, a
    /// pre-decoded slot may describe an instruction whose fetch faults, so
    /// engines must fetch through memory instead.
    pub fn executable_in<M: crate::GuestMemory + ?Sized>(&self, mem: &M) -> bool {
        self.regions.iter().all(|r| mem.is_executable(r.base_pc, r.end_pc() - r.base_pc))
    }

    /// Return the slot for the instruction starting at `pc`.
    ///
    /// Only the first region that contains `pc` is consulted: if that region
    /// has no slot for `pc` (odd address or [`Slot::MID`]), the result is
    /// `None` even if a later region covers `pc`.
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
