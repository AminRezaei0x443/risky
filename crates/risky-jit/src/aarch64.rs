//! AArch64 instruction encoder used by [`codegen`](crate::codegen)
//! (AArch64 hosts only).
//!
//! [`Emit`] appends little-endian 32-bit instruction words to a byte buffer.
//! It covers the integer, load/store, branch, and scalar floating-point
//! encodings the backend uses, plus raw words and in-place patching for
//! forward branches and literal loads. Methods do not validate operands
//! beyond `debug_assert!`s; an out-of-range immediate or register number
//! produces a different instruction.
//!
//! Register numbers: `Reg(0)`..`Reg(30)` are `x0`..`x30` (or `w`/`s`/`d`
//! registers, depending on the method). `Reg(31)` means `sp` or `xzr`
//! depending on the encoding; [`XZR`] and [`SP`] name the two uses.

/// AArch64 register number, `0..=31`. Whether it names a general-purpose
/// or a floating-point register depends on the method it is passed to.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Reg(pub u8);

impl Reg {
    /// Register number as a `u32`, for OR-ing into an encoding.
    pub const fn idx(self) -> u32 { self.0 as u32 }
}

/// Zero register (`xzr`/`wzr`), register number 31 in data-processing
/// encodings.
pub const XZR: Reg = Reg(31);
/// Stack pointer, register number 31 in address and immediate-add
/// encodings.
pub const SP: Reg = Reg(31);
/// Link register `x30`.
pub const LR: Reg = Reg(30);

pub use crate::ir::Cond;

/// Append-only AArch64 instruction encoder.
#[derive(Default, Debug)]
pub struct Emit {
    /// Encoded bytes, little-endian, starting at block offset 0.
    pub buf: Vec<u8>,
}

impl Emit {
    /// Start an empty buffer.
    pub fn new() -> Self { Self { buf: Vec::with_capacity(64) } }

    /// Current byte offset, which is where the next instruction goes.
    pub fn pc(&self) -> usize { self.buf.len() }

    /// Append the instruction word `w`.
    pub fn raw(&mut self, w: u32) {
        self.buf.extend_from_slice(&w.to_le_bytes());
    }

    /// Patch the 4-byte word at `offset` with `w`.
    pub fn patch(&mut self, offset: usize, w: u32) {
        self.buf[offset..offset + 4].copy_from_slice(&w.to_le_bytes());
    }

    // ---- Move

    /// `MOVZ Rd, #imm16, LSL hw*16` — write a 16-bit chunk and zero the rest.
    /// `hw` ∈ {0, 1, 2, 3} selects the chunk (0=bits 0..15, 1=16..31, etc.).
    pub fn movz(&mut self, rd: Reg, imm16: u16, hw: u8) {
        debug_assert!(hw < 4);
        self.raw(0xd2800000 | ((hw as u32) << 21) | ((imm16 as u32) << 5) | rd.idx());
    }

    /// `MOVK Rd, #imm16, LSL hw*16` — keep existing bits, overwrite chunk.
    pub fn movk(&mut self, rd: Reg, imm16: u16, hw: u8) {
        debug_assert!(hw < 4);
        self.raw(0xf2800000 | ((hw as u32) << 21) | ((imm16 as u32) << 5) | rd.idx());
    }

    /// `MOV Rd, #imm` for arbitrary 64-bit `imm`. Uses 1–4 instructions.
    /// Always emits movz of the low 16 bits then movk for any non-zero
    /// higher chunks. Special-case for 0.
    pub fn mov_u64(&mut self, rd: Reg, imm: u64) {
        // Always emit at least movz so rd is fully defined.
        self.movz(rd, imm as u16, 0);
        for hw in 1..4 {
            let chunk = (imm >> (hw * 16)) as u16;
            if chunk != 0 {
                self.movk(rd, chunk, hw as u8);
            }
        }
    }

    /// `MOV Rd, Rm` — encoded as `ORR Rd, XZR, Rm`.
    pub fn mov_reg(&mut self, rd: Reg, rm: Reg) {
        // ORR (shifted register) Rd, XZR, Rm
        // sf=1 opc=01 0101010 shift=00 N=0 Rm imm6=0 Rn=11111 Rd
        self.raw(0xaa000000 | (rm.idx() << 16) | (XZR.idx() << 5) | rd.idx());
    }

    // ---- Arithmetic immediate (12-bit unsigned, optionally shifted)

    /// `ADD Rd, Rn, #imm12`. `imm12` must fit in 12 bits.
    pub fn add_imm(&mut self, rd: Reg, rn: Reg, imm12: u16) {
        debug_assert!(imm12 < (1 << 12));
        self.raw(0x91000000 | ((imm12 as u32) << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `SUB Rd, Rn, #imm12`.
    pub fn sub_imm(&mut self, rd: Reg, rn: Reg, imm12: u16) {
        debug_assert!(imm12 < (1 << 12));
        self.raw(0xd1000000 | ((imm12 as u32) << 10) | (rn.idx() << 5) | rd.idx());
    }

    // ---- Arithmetic register (shift = LSL 0)

    /// `ADD Rd, Rn, Rm`.
    pub fn add_reg(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x8b000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }

    /// `SUB Rd, Rn, Rm`.
    pub fn sub_reg(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0xcb000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }

    // ---- Load / store (64-bit, scaled unsigned-immediate)

    /// `LDR Xt, [Xn, #off]`. `off` must be ≥ 0 and a multiple of 8, ≤ 32760.
    pub fn ldr64(&mut self, rt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes & 0x7 == 0 && off_bytes <= 32760);
        let imm12 = off_bytes / 8;
        self.raw(0xf9400000 | (imm12 << 10) | (rn.idx() << 5) | rt.idx());
    }

    /// `STR Xt, [Xn, #off]`. Same offset constraints as `ldr64`.
    pub fn str64(&mut self, rt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes & 0x7 == 0 && off_bytes <= 32760);
        let imm12 = off_bytes / 8;
        self.raw(0xf9000000 | (imm12 << 10) | (rn.idx() << 5) | rt.idx());
    }

    /// `LDRB Wt, [Xn, #off]` — load a zero-extended byte into the
    /// low 32 bits of `rt` (upper 32 bits zeroed). `off` in 0..=4095.
    pub fn ldrb(&mut self, rt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes <= 4095);
        self.raw(0x39400000 | (off_bytes << 10) | (rn.idx() << 5) | rt.idx());
    }

    /// `CBNZ Xt, offset_bytes` — compare-and-branch on non-zero,
    /// 64-bit form. `offset_bytes` is added to this instruction's PC,
    /// must be a multiple of 4, and fit in ±1 MiB (19-bit imm × 4).
    pub fn cbnz_x(&mut self, rt: Reg, offset_bytes: i32) {
        debug_assert_eq!(offset_bytes & 0x3, 0);
        let imm19 = ((offset_bytes >> 2) as u32) & 0x0007_ffff;
        self.raw(0xb5000000 | (imm19 << 5) | rt.idx());
    }

    /// `LDR Xt, [PC, #off]` — PC-relative load (LDR-literal, 64-bit).
    /// Used by block linking: the LDR reads a per-link 8-byte pool
    /// entry holding the target's entry pointer (initially the
    /// "exit-to-runtime" trampoline; patched in-place once the target
    /// block compiles). `off` is in bytes, must be a multiple of 4,
    /// and fit in ±1 MiB (19-bit signed × 4).
    pub fn ldr_lit(&mut self, rt: Reg, offset_bytes: i32) {
        debug_assert_eq!(offset_bytes & 0x3, 0);
        let imm19 = ((offset_bytes >> 2) as u32) & 0x0007_ffff;
        self.raw(0x58000000 | (imm19 << 5) | rt.idx());
    }

    /// Append a raw 64-bit data word (little-endian) to the buffer.
    /// Used for in-block constant pools (block-linking pool entries).
    pub fn raw_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Pad with NOPs (0xd503201f) until `self.pc()` is a multiple of `align`.
    pub fn align_to(&mut self, align: usize) {
        debug_assert!(align.is_power_of_two());
        while self.pc() & (align - 1) != 0 {
            self.raw(0xd503201f); // NOP
        }
    }

    // ---- Register-offset loads/stores (used by the JIT inline fast
    // path for guest memory accesses inside the cached RW region).
    //
    // Addressing form: `LDR/STR Rt, [Xn, Xm{, UXTX}]` — no LSL.
    // Encoding pattern: <size> 1 1 1 0 0 0 <opc1> 1 Rm 011 0 10 Rn Rt.

    /// `LDR Xt, [Xn, Xm]` — 64-bit load, register offset, no shift.
    pub fn ldr64_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0xf8606800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `STR Xt, [Xn, Xm]` — 64-bit store, register offset.
    pub fn str64_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0xf8206800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `LDR Wt, [Xn, Xm]` — 32-bit zero-extended into Xt.
    pub fn ldr32_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0xb8606800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `LDRSW Xt, [Xn, Xm]` — 32-bit sign-extended into Xt.
    pub fn ldrsw_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0xb8a06800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `STR Wt, [Xn, Xm]` — 32-bit store.
    pub fn str32_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0xb8206800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `LDRH Wt, [Xn, Xm]` — 16-bit zero-extended into Wt.
    pub fn ldrh_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0x78606800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `LDRSH Xt, [Xn, Xm]` — 16-bit sign-extended into Xt.
    pub fn ldrsh_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0x78a06800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `STRH Wt, [Xn, Xm]` — 16-bit store.
    pub fn strh_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0x78206800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `LDRB Wt, [Xn, Xm]` — byte zero-extended into Wt.
    pub fn ldrb_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0x38606800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `LDRSB Xt, [Xn, Xm]` — byte sign-extended into Xt.
    pub fn ldrsb_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0x38a06800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }
    /// `STRB Wt, [Xn, Xm]` — byte store.
    pub fn strb_rr(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.raw(0x38206800 | (rm.idx() << 16) | (rn.idx() << 5) | rt.idx());
    }

    // ---- Branching

    /// `B offset_bytes` — PC-relative. `offset_bytes` is added to the
    /// branch instruction's PC. Must be a multiple of 4 and fit in ±128 MiB.
    pub fn b(&mut self, offset_bytes: i32) {
        debug_assert_eq!(offset_bytes & 0x3, 0);
        let imm26 = ((offset_bytes >> 2) as u32) & 0x03ff_ffff;
        self.raw(0x14000000 | imm26);
    }

    /// `B.cond offset_bytes` — PC-relative, ±1 MiB.
    pub fn b_cond(&mut self, cond: Cond, offset_bytes: i32) {
        debug_assert_eq!(offset_bytes & 0x3, 0);
        let imm19 = ((offset_bytes >> 2) as u32) & 0x0007_ffff;
        self.raw(0x54000000 | (imm19 << 5) | (cond as u32));
    }

    /// `BR Rn` — unconditional branch to register.
    pub fn br(&mut self, rn: Reg) {
        self.raw(0xd61f0000 | (rn.idx() << 5));
    }

    /// `BLR Rn` — branch with link to register.
    pub fn blr(&mut self, rn: Reg) {
        self.raw(0xd63f0000 | (rn.idx() << 5));
    }

    /// `RET Rn` — return via register (default LR/x30).
    pub fn ret_to(&mut self, rn: Reg) {
        self.raw(0xd65f0000 | (rn.idx() << 5));
    }

    /// `RET` (return via `x30`).
    pub fn ret(&mut self) {
        self.ret_to(LR);
    }

    // ---- Compare (sets flags; result in NZCV)

    /// `CMP Rn, Rm` — encoded as `SUBS XZR, Rn, Rm`.
    pub fn cmp_reg(&mut self, rn: Reg, rm: Reg) {
        self.raw(0xeb000000 | (rm.idx() << 16) | (rn.idx() << 5) | XZR.idx());
    }

    /// `CMP Wn, Wm` — encoded as `SUBS WZR, Wn, Wm`. Compares the low
    /// 32 bits only.
    pub fn cmp_reg32(&mut self, rn: Reg, rm: Reg) {
        self.raw(0x6b000000 | (rm.idx() << 16) | (rn.idx() << 5) | XZR.idx());
    }

    /// `CMP Rn, #imm12`.
    pub fn cmp_imm(&mut self, rn: Reg, imm12: u16) {
        debug_assert!(imm12 < (1 << 12));
        self.raw(0xf1000000 | ((imm12 as u32) << 10) | (rn.idx() << 5) | XZR.idx());
    }

    /// `SUBS Rd, Rn, #imm12` — subtract immediate and set NZCV flags.
    pub fn subs_imm(&mut self, rd: Reg, rn: Reg, imm12: u16) {
        debug_assert!(imm12 < (1 << 12));
        self.raw(0xf1000000 | ((imm12 as u32) << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `TBNZ Xt, #bit, offset` — test bit and branch on non-zero
    /// (14-bit signed imm × 4 = ±32 KiB). `bit` 0..=63.
    pub fn tbnz(&mut self, rt: Reg, bit: u8, offset_bytes: i32) {
        debug_assert_eq!(offset_bytes & 0x3, 0);
        debug_assert!(bit < 64);
        let b5: u32 = (bit as u32 >> 5) & 1;
        let b40: u32 = (bit as u32) & 0x1f;
        let imm14 = ((offset_bytes >> 2) as u32) & 0x3fff;
        // sf:b5 0110111 b40 imm14 Rt
        self.raw(0x37000000 | (b5 << 31) | (b40 << 19) | (imm14 << 5) | rt.idx());
    }

    /// `TBZ Xt, #bit, offset` — test bit and branch on zero. Same
    /// encoding as `TBNZ` with bit 24 cleared.
    pub fn tbz(&mut self, rt: Reg, bit: u8, offset_bytes: i32) {
        debug_assert_eq!(offset_bytes & 0x3, 0);
        debug_assert!(bit < 64);
        let b5: u32 = (bit as u32 >> 5) & 1;
        let b40: u32 = (bit as u32) & 0x1f;
        let imm14 = ((offset_bytes >> 2) as u32) & 0x3fff;
        self.raw(0x36000000 | (b5 << 31) | (b40 << 19) | (imm14 << 5) | rt.idx());
    }

    /// `ADD Xd, Xn, Xm, LSL #shift` — add shifted register, 64-bit.
    /// `shift` in 0..=63. Used by JALR codegen to compute
    /// `&ibc[bucket]` = `ibc_base + bucket * 16`.
    pub fn add_reg_shifted(&mut self, rd: Reg, rn: Reg, rm: Reg, shift: u8) {
        debug_assert!(shift < 64);
        // sf=1 op=0 S=0 01011 shift=00 (LSL) 0 Rm imm6 Rn Rd
        self.raw(
            0x8b000000
                | ((shift as u32 & 0x3f) << 10)
                | (rm.idx() << 16)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }

    /// `AND Xd, Xn, #imm` — bitwise AND with a logical immediate
    /// (the encoded `(immr, imms, N)` form). For our purposes we
    /// only need `& (POW2 - 1)` masks, so we hard-wire the encoder
    /// to "low N bits set" patterns: `mask = (1 << bits) - 1` where
    /// `bits` is 1..=63.
    pub fn and_imm_lowbits(&mut self, rd: Reg, rn: Reg, bits: u8) {
        debug_assert!((1..64).contains(&bits));
        // For 64-bit AND-imm "low N bits set": N=1, immr=0, imms=bits-1
        // Encoding: sf=1 opc=00 100100 N immr imms Rn Rd
        //         = 0x92400000 base | (N<<22) | (immr<<16) | (imms<<10) | Rn<<5 | Rd
        // For "all bits 0..bits-1 set", N=1, imms=bits-1, immr=0.
        let n: u32 = 1;
        let imms: u32 = (bits - 1) as u32;
        let immr: u32 = 0;
        self.raw(
            0x92000000
                | (n << 22)
                | (immr << 16)
                | (imms << 10)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }

    // ---- Shifts
    //
    // RISC-V's RV64I shift family lowers directly to AArch64's UBFM/
    // SBFM aliases (for immediate forms) and LSLV/LSRV/ASRV (register
    // forms). The 32-bit W variants use the same encodings with sf=0
    // and a follow-up SXTW (RV64 sign-extends W-op results to 64 bits;
    // AArch64 zero-extends).

    /// `LSL Xd, Xn, #shamt` — left shift by immediate (1..=63).
    /// Encoded as `UBFM Xd, Xn, #(-shamt & 0x3f), #(63 - shamt)`.
    pub fn lsl_imm64(&mut self, rd: Reg, rn: Reg, shamt: u8) {
        debug_assert!(shamt < 64);
        let immr: u32 = (64u32 - u32::from(shamt)) & 0x3f;
        let imms: u32 = 63u32 - u32::from(shamt);
        // UBFM 64-bit (sf=1, N=1): 0xd340_0000 base.
        self.raw(0xd340_0000 | (immr << 16) | (imms << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `LSR Xd, Xn, #shamt` — logical right shift (1..=63).
    /// Encoded as `UBFM Xd, Xn, #shamt, #63`.
    pub fn lsr_imm64(&mut self, rd: Reg, rn: Reg, shamt: u8) {
        debug_assert!(shamt < 64);
        let immr: u32 = u32::from(shamt);
        let imms: u32 = 63;
        self.raw(0xd340_0000 | (immr << 16) | (imms << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `ASR Xd, Xn, #shamt` — arithmetic right shift (1..=63).
    /// Encoded as `SBFM Xd, Xn, #shamt, #63`.
    pub fn asr_imm64(&mut self, rd: Reg, rn: Reg, shamt: u8) {
        debug_assert!(shamt < 64);
        let immr: u32 = u32::from(shamt);
        let imms: u32 = 63;
        // SBFM 64-bit (sf=1, N=1): 0x9340_0000 base.
        self.raw(0x9340_0000 | (immr << 16) | (imms << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `LSL Wd, Wn, #shamt` (1..=31) — W form. Encoded as
    /// `UBFM Wd, Wn, #(-shamt & 0x1f), #(31 - shamt)`.
    pub fn lsl_imm32(&mut self, rd: Reg, rn: Reg, shamt: u8) {
        debug_assert!(shamt < 32);
        let immr: u32 = (32u32 - u32::from(shamt)) & 0x1f;
        let imms: u32 = 31u32 - u32::from(shamt);
        // UBFM 32-bit (sf=0, N=0): 0x5300_0000 base.
        self.raw(0x5300_0000 | (immr << 16) | (imms << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `LSR Wd, Wn, #shamt` (1..=31).
    pub fn lsr_imm32(&mut self, rd: Reg, rn: Reg, shamt: u8) {
        debug_assert!(shamt < 32);
        let immr: u32 = u32::from(shamt);
        let imms: u32 = 31;
        self.raw(0x5300_0000 | (immr << 16) | (imms << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `ASR Wd, Wn, #shamt` (1..=31). Encoded as `SBFM Wd, Wn, #shamt, #31`.
    pub fn asr_imm32(&mut self, rd: Reg, rn: Reg, shamt: u8) {
        debug_assert!(shamt < 32);
        let immr: u32 = u32::from(shamt);
        let imms: u32 = 31;
        // SBFM 32-bit (sf=0, N=0): 0x1300_0000 base.
        self.raw(0x1300_0000 | (immr << 16) | (imms << 10) | (rn.idx() << 5) | rd.idx());
    }

    /// `LSLV Xd, Xn, Xm` — variable left shift (Xm's low 6 bits).
    pub fn lslv64(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x9ac0_2000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `LSRV Xd, Xn, Xm` — variable logical right shift.
    pub fn lsrv64(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x9ac0_2400 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `ASRV Xd, Xn, Xm` — variable arithmetic right shift.
    pub fn asrv64(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x9ac0_2800 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `LSLV Wd, Wn, Wm` — W form (shift amount = `Wm` bits 4..=0).
    pub fn lslv32(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x1ac0_2000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `LSRV Wd, Wn, Wm` — W form (shift amount = `Wm` bits 4..=0).
    pub fn lsrv32(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x1ac0_2400 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `ASRV Wd, Wn, Wm` — W form (shift amount = `Wm` bits 4..=0).
    pub fn asrv32(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x1ac0_2800 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }

    /// `SXTW Xd, Wn` — sign-extend 32→64. Used after every W-op to
    /// match RV64 sign-extending W-op semantics (AArch64 W-ops zero
    /// the upper 32 bits by default).
    pub fn sxtw(&mut self, rd: Reg, rn: Reg) {
        // SBFM Xd, Xn, #0, #31  →  N=1, immr=0, imms=31.
        self.raw(0x9340_0000 | (31u32 << 10) | (rn.idx() << 5) | rd.idx());
    }

    // ---- Mul / Div / Rem (M-extension)

    /// `MADD Xd, Xn, Xm, Xa` — Xd = Xa + Xn*Xm (low 64 bits).
    /// Aliased as `MUL` when Xa = XZR.
    pub fn madd64(&mut self, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        self.raw(
            0x9b00_0000
                | (rm.idx() << 16)
                | (ra.idx() << 10)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }
    /// `MUL Xd, Xn, Xm` — convenience over `madd64` with ra = XZR.
    pub fn mul64(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.madd64(rd, rn, rm, XZR);
    }
    /// `MSUB Xd, Xn, Xm, Xa` — Xd = Xa - Xn*Xm.
    pub fn msub64(&mut self, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        self.raw(
            0x9b00_8000
                | (rm.idx() << 16)
                | (ra.idx() << 10)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }
    /// `SMULH Xd, Xn, Xm` — high 64 bits of signed 64×64 product.
    pub fn smulh(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x9b40_7c00 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `UMULH Xd, Xn, Xm` — high 64 bits of unsigned product.
    pub fn umulh(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x9bc0_7c00 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `SDIV Xd, Xn, Xm` — signed divide (AArch64 returns 0 on
    /// divide-by-zero; caller must CSEL to the RV64-spec `-1`).
    pub fn sdiv64(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x9ac0_0c00 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `UDIV Xd, Xn, Xm` — unsigned divide (same divide-by-zero
    /// fixup needed as `sdiv64`).
    pub fn udiv64(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x9ac0_0800 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }

    /// `MADD Wd, Wn, Wm, Wa` — 32-bit form.
    pub fn madd32(&mut self, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        self.raw(
            0x1b00_0000
                | (rm.idx() << 16)
                | (ra.idx() << 10)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }
    /// `MUL Wd, Wn, Wm` (`MADD` with `wzr`).
    pub fn mul32(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.madd32(rd, rn, rm, XZR);
    }
    /// `MSUB Wd, Wn, Wm, Wa`: `Wa - Wn * Wm`.
    pub fn msub32(&mut self, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        self.raw(
            0x1b00_8000
                | (rm.idx() << 16)
                | (ra.idx() << 10)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }
    /// `SDIV Wd, Wn, Wm`. AArch64 returns 0 for a zero divisor; callers
    /// handle RISC-V's divide-by-zero result separately.
    pub fn sdiv32(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x1ac0_0c00 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }
    /// `UDIV Wd, Wn, Wm`. AArch64 returns 0 for a zero divisor; callers
    /// handle RISC-V's divide-by-zero result separately.
    pub fn udiv32(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.raw(0x1ac0_0800 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
    }

    /// `CSEL Xd, Xn, Xm, cond` — `Xd = if cond then Xn else Xm`.
    pub fn csel64(&mut self, rd: Reg, rn: Reg, rm: Reg, cond: Cond) {
        self.raw(
            0x9a80_0000
                | (rm.idx() << 16)
                | ((cond as u32) << 12)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }

    /// `CSINV Xd, Xn, Xm, cond` — `Xd = if cond then Xn else ~Xm`.
    /// Used to materialize the RV64 divide-by-zero return value
    /// (`-1`) without a separate `mov_u64`: `csinv dst, quot, XZR,
    /// NE` reads `~XZR = -1` on the zero path.
    pub fn csinv64(&mut self, rd: Reg, rn: Reg, rm: Reg, cond: Cond) {
        self.raw(
            0xda80_0000
                | (rm.idx() << 16)
                | ((cond as u32) << 12)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }

    // ---- FP scalar emit primitives.
    //
    // AArch64 ASIMD scalar floating-point. We use V registers 0..7
    // as scratch — none are used elsewhere in the JIT, and they're
    // caller-saves so callee-save preservation doesn't matter for
    // intra-block use. S0/D0 alias the low 32/64 bits of V0.
    //
    // Each primitive takes "vector register indices" (`Reg` for
    // consistency, but interpreted as `Vn` rather than `Xn`). The
    // emitter ignores the `Reg(31)` SP/XZR aliasing concern since
    // V31 is a regular FP register.
    //
    // Encoding family for scalar FP data-processing 2-source:
    //   0001 1110 0 ptype 1 Rm op2 10 Rn Rd
    // ptype: 00 = single (S), 01 = double (D).
    // op2:   FADD=0010, FSUB=0011, FMUL=0000, FDIV=0001,
    //        FMAX=0100, FMIN=0101, FMAXNM=0110, FMINNM=0111.

    fn fp_2src(&mut self, ptype: u32, op2: u32, rd: Reg, rn: Reg, rm: Reg) {
        debug_assert!(ptype < 4);
        debug_assert!(op2 < 16);
        self.raw(
            0x1e20_0800
                | (ptype << 22)
                | (rm.idx() << 16)
                | (op2 << 12)
                | (rn.idx() << 5)
                | rd.idx(),
        );
    }

    /// `FADD Sd, Sn, Sm` — single-precision add.
    pub fn fadd_s(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b00, 0b0010, rd, rn, rm); }
    /// `FSUB Sd, Sn, Sm`.
    pub fn fsub_s(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b00, 0b0011, rd, rn, rm); }
    /// `FMUL Sd, Sn, Sm`.
    pub fn fmul_s(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b00, 0b0000, rd, rn, rm); }
    /// `FDIV Sd, Sn, Sm`.
    pub fn fdiv_s(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b00, 0b0001, rd, rn, rm); }
    /// `FMINNM Sd, Sn, Sm` — IEEE 754-2008 minNum: if exactly one operand is
    /// a quiet NaN, returns the other. Differs from RISC-V `fmin.s` when an
    /// operand is a signaling NaN and in the NaN returned when both are NaN.
    pub fn fminnm_s(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b00, 0b0111, rd, rn, rm); }
    /// `FMAXNM Sd, Sn, Sm` — IEEE 754-2008 maxNum, with the same NaN
    /// differences from RISC-V as [`fminnm_s`](Self::fminnm_s).
    pub fn fmaxnm_s(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b00, 0b0110, rd, rn, rm); }

    /// `FADD Dd, Dn, Dm` — double-precision add.
    pub fn fadd_d(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b01, 0b0010, rd, rn, rm); }
    /// `FSUB Dd, Dn, Dm`.
    pub fn fsub_d(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b01, 0b0011, rd, rn, rm); }
    /// `FMUL Dd, Dn, Dm`.
    pub fn fmul_d(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b01, 0b0000, rd, rn, rm); }
    /// `FDIV Dd, Dn, Dm`.
    pub fn fdiv_d(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b01, 0b0001, rd, rn, rm); }
    /// `FMINNM Dd, Dn, Dm`; see [`fminnm_s`](Self::fminnm_s).
    pub fn fminnm_d(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b01, 0b0111, rd, rn, rm); }
    /// `FMAXNM Dd, Dn, Dm`; see [`fmaxnm_s`](Self::fmaxnm_s).
    pub fn fmaxnm_d(&mut self, rd: Reg, rn: Reg, rm: Reg) { self.fp_2src(0b01, 0b0110, rd, rn, rm); }

    /// `FSQRT Sd, Sn` — single-precision square root. Encoding
    /// family for FP 1-source: 0001 1110 0 ptype 1 00001 10000 Rn Rd.
    pub fn fsqrt_s(&mut self, rd: Reg, rn: Reg) {
        self.raw(0x1e21_c000 | (rn.idx() << 5) | rd.idx());
    }
    /// `FSQRT Dd, Dn`.
    pub fn fsqrt_d(&mut self, rd: Reg, rn: Reg) {
        self.raw(0x1e61_c000 | (rn.idx() << 5) | rd.idx());
    }

    /// `LDR St, [Xn, #off]` — single-precision FP load, scaled
    /// 32-bit offset (off must be multiple of 4, ≤ 16380).
    pub fn ldr_s(&mut self, vt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes & 0x3 == 0 && off_bytes <= 16380);
        let imm12 = off_bytes / 4;
        self.raw(0xbd40_0000 | (imm12 << 10) | (rn.idx() << 5) | vt.idx());
    }
    /// `STR St, [Xn, #off]`.
    pub fn str_s(&mut self, vt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes & 0x3 == 0 && off_bytes <= 16380);
        let imm12 = off_bytes / 4;
        self.raw(0xbd00_0000 | (imm12 << 10) | (rn.idx() << 5) | vt.idx());
    }
    /// `LDR Dt, [Xn, #off]` — double-precision FP load, scaled
    /// 64-bit offset (off must be multiple of 8, ≤ 32760).
    pub fn ldr_d(&mut self, vt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes & 0x7 == 0 && off_bytes <= 32760);
        let imm12 = off_bytes / 8;
        self.raw(0xfd40_0000 | (imm12 << 10) | (rn.idx() << 5) | vt.idx());
    }
    /// `STR Dt, [Xn, #off]`.
    pub fn str_d(&mut self, vt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes & 0x7 == 0 && off_bytes <= 32760);
        let imm12 = off_bytes / 8;
        self.raw(0xfd00_0000 | (imm12 << 10) | (rn.idx() << 5) | vt.idx());
    }

    /// `MRS Xt, FPSR` — read the floating-point status register
    /// (cumulative IOC/DZC/OFC/UFC/IXC flags in bits 0..4).
    pub fn mrs_fpsr(&mut self, rt: Reg) {
        self.raw(0xd53b_4420 | rt.idx());
    }
    /// `MSR FPSR, Xt` — write FPSR. Used with `Xt = XZR` to clear
    /// the sticky flags so the next op's flags are observable in
    /// isolation.
    pub fn msr_fpsr(&mut self, rt: Reg) {
        self.raw(0xd51b_4420 | rt.idx());
    }
    /// `RBIT Xd, Xn` — reverse all 64 bits of `Xn` into `Xd`.
    /// Used to remap AArch64's FPSR bit order to RV64's fflags
    /// order in one instruction.
    pub fn rbit64(&mut self, rd: Reg, rn: Reg) {
        self.raw(0xdac0_0000 | (rn.idx() << 5) | rd.idx());
    }

    /// `STRB Wt, [Xn, #off]` — store byte, unsigned-imm offset
    /// (0..=4095).
    pub fn strb_imm(&mut self, rt: Reg, rn: Reg, off_bytes: u32) {
        debug_assert!(off_bytes <= 4095);
        self.raw(0x3900_0000 | (off_bytes << 10) | (rn.idx() << 5) | rt.idx());
    }

    // ---- GPR ↔ FP moves (FMOV) and FP compare / select.

    /// `FMOV Sd, Wn` — copy GPR low 32 into S register.
    pub fn fmov_w_to_s(&mut self, sd: Reg, wn: Reg) {
        self.raw(0x1e27_0000 | (wn.idx() << 5) | sd.idx());
    }
    /// `FMOV Dd, Xn` — copy 64-bit GPR into D register.
    pub fn fmov_x_to_d(&mut self, dd: Reg, xn: Reg) {
        self.raw(0x9e67_0000 | (xn.idx() << 5) | dd.idx());
    }

    /// `FCMP Sn, Sm` — single-precision compare, sets NZCV. NaN
    /// inputs set V (unordered).
    pub fn fcmp_s(&mut self, sn: Reg, sm: Reg) {
        self.raw(0x1e20_2000 | (sm.idx() << 16) | (sn.idx() << 5));
    }
    /// `FCMP Dn, Dm` — double-precision compare.
    pub fn fcmp_d(&mut self, dn: Reg, dm: Reg) {
        self.raw(0x1e60_2000 | (dm.idx() << 16) | (dn.idx() << 5));
    }

    /// `FCSEL Sd, Sn, Sm, cond` — `Sd = if cond then Sn else Sm`.
    pub fn fcsel_s(&mut self, sd: Reg, sn: Reg, sm: Reg, cond: Cond) {
        self.raw(
            0x1e20_0c00
                | (sm.idx() << 16)
                | ((cond as u32) << 12)
                | (sn.idx() << 5)
                | sd.idx(),
        );
    }
    /// `FCSEL Dd, Dn, Dm, cond`.
    pub fn fcsel_d(&mut self, dd: Reg, dn: Reg, dm: Reg, cond: Cond) {
        self.raw(
            0x1e60_0c00
                | (dm.idx() << 16)
                | ((cond as u32) << 12)
                | (dn.idx() << 5)
                | dd.idx(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(e: &Emit) -> &[u8] { &e.buf }

    #[test]
    fn ret_encodes_to_d65f03c0() {
        let mut e = Emit::new();
        e.ret();
        assert_eq!(buf(&e), 0xd65f03c0u32.to_le_bytes());
    }

    #[test]
    fn movz_x0_imm() {
        let mut e = Emit::new();
        e.movz(Reg(0), 0x1234, 0);
        assert_eq!(buf(&e), 0xd2824680u32.to_le_bytes());
    }

    #[test]
    fn mov_u64_small_fits_one_inst() {
        let mut e = Emit::new();
        e.mov_u64(Reg(0), 0x42);
        assert_eq!(e.pc(), 4); // single movz
    }

    #[test]
    fn mov_u64_full_uses_four_insts() {
        let mut e = Emit::new();
        e.mov_u64(Reg(0), 0xdead_beef_cafe_f00d);
        assert_eq!(e.pc(), 16); // movz + 3 movk
    }

    #[test]
    fn add_imm_x1_x2_5() {
        let mut e = Emit::new();
        e.add_imm(Reg(1), Reg(2), 5);
        // 0x91000000 | (5 << 10) | (2 << 5) | 1
        // = 0x91001441
        assert_eq!(buf(&e), 0x91001441u32.to_le_bytes());
    }

    /// Run a JIT-emitted function via ExecMem.
    fn run<F: Copy>(emit: &Emit) -> F {
        let mut mem = crate::ExecMem::alloc(emit.buf.len().max(64)).unwrap();
        mem.write(&emit.buf);
        mem.finalize();
        // Caller responsible for keeping mem alive; here the test does so.
        // SAFETY: emit produced valid AArch64 ending in `ret`.
        let f = unsafe { mem.as_fn::<F>() };
        // Leak mem so the function pointer remains valid for the call.
        // (Test-only; real JIT keeps mem alive in the cache.)
        std::mem::forget(mem);
        f
    }

    #[test]
    fn jit_add_two_args() {
        let mut e = Emit::new();
        e.add_reg(Reg(0), Reg(0), Reg(1)); // x0 = x0 + x1
        e.ret();
        let f: extern "C" fn(u64, u64) -> u64 = run(&e);
        assert_eq!(f(7, 35), 42);
        assert_eq!(f(0, 0), 0);
        assert_eq!(f(1, u64::MAX), 0); // wraps
    }

    #[test]
    fn jit_load_constant_and_return() {
        let mut e = Emit::new();
        e.mov_u64(Reg(0), 0xdeadbeefcafef00d);
        e.ret();
        let f: extern "C" fn() -> u64 = run(&e);
        assert_eq!(f(), 0xdeadbeefcafef00d);
    }

    #[test]
    fn jit_loop_via_b_cond() {
        // Compute sum 1..=n where n in x0. Return sum in x0.
        // x0 = n (input)
        // x1 = sum = 0
        // loop:
        //   add x1, x1, x0
        //   sub x0, x0, #1
        //   cmp x0, xzr  (equivalently: subs xzr, x0, xzr)
        //   b.ne loop
        // mov x0, x1
        // ret
        let mut e = Emit::new();
        // x1 = 0
        e.movz(Reg(1), 0, 0);
        let loop_start = e.pc();
        e.add_reg(Reg(1), Reg(1), Reg(0));      // x1 += x0
        e.sub_imm(Reg(0), Reg(0), 1);           // x0 -= 1
        e.cmp_imm(Reg(0), 0);                   // flags = x0 - 0
        let cond_pc = e.pc();
        e.b_cond(Cond::NE, 0);                  // placeholder offset
        // Backpatch the branch to point to loop_start.
        let off = loop_start as i32 - cond_pc as i32;
        let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
        let word = 0x54000000 | (imm19 << 5) | (Cond::NE as u32);
        e.patch(cond_pc, word);
        e.mov_reg(Reg(0), Reg(1));              // return sum in x0
        e.ret();
        let f: extern "C" fn(u64) -> u64 = run(&e);
        assert_eq!(f(10), 55);
        assert_eq!(f(1), 1);
        assert_eq!(f(100), 5050);
    }
}
