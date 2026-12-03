//! Architectural state of one RV64 hart.

use alloc::collections::BTreeMap;

#[cfg(feature = "jit")]
use crate::Trap;

/// Architectural state of one RV64 hart running in user mode.
///
/// There are no privilege levels, interrupts, or virtual memory; guest memory
/// is supplied separately to the interpreter functions as a
/// [`GuestMemory`](crate::GuestMemory). With the `jit` feature the struct also
/// carries state that generated native code reads and writes directly.
#[derive(Clone, Debug)]
pub struct Cpu64 {
    /// Integer registers `x0`-`x31`, indexed by register number. Prefer
    /// [`x`](Self::x) and [`set_x`](Self::set_x): `x(0)` returns 0 regardless
    /// of `xregs[0]`, and `set_x(0, _)` leaves it unchanged.
    pub xregs: [u64; 32],
    /// Floating-point registers `f0`-`f31` as raw bits. A single-precision
    /// value is stored NaN-boxed: its bits occupy the low 32 bits and the
    /// upper 32 bits are all ones.
    pub fregs: [u64; 32],
    /// Address of the next instruction to execute. The interpreter advances it
    /// only when an instruction completes; a trapping instruction leaves it
    /// pointing at that instruction.
    pub pc: u64,
    /// Number of retired instructions, wrapping on overflow. The interpreter
    /// adds 1 per completed instruction (2 for a fused pair) and nothing for a
    /// trapping one. The `cycle` and `instret` CSRs read this value.
    pub instret: u64,
    /// Reservation set by the last `LR.W`/`LR.D`, or `None` if there is none.
    /// See [`Reservation`] for when it is cleared. With the `jit` feature,
    /// set it through [`set_reservation`](Self::set_reservation) so that
    /// [`jit_reservation_granule`](Self::jit_reservation_granule) stays
    /// conservative; assigning `None` directly is always safe.
    pub reservation: Option<Reservation>,
    /// Values of CSRs without dedicated handling, keyed by CSR address. Use
    /// [`read_csr`](Self::read_csr) and [`write_csr`](Self::write_csr): entries
    /// for the CSRs those methods handle specially are never written by
    /// `write_csr` and are ignored by `read_csr`.
    pub csrs: BTreeMap<u16, u64>,
    /// Floating-point control and status register. Bits 4:0 are the accrued
    /// exception flags (NX, UF, OF, DZ, NV from bit 0 up) and bits 7:5 are
    /// `frm`. CSRs `fflags` (`0x001`), `frm` (`0x002`), and `fcsr` (`0x003`)
    /// read and write this field. The interpreter does not consult `frm`.
    pub fcsr: u32,
    /// Non-zero when a JIT memory helper recorded a fault during the current
    /// native block. Generated code tests it after each helper call and
    /// branches to the block's fault exit when it is set. Set together with
    /// [`pending_trap`](Self::pending_trap) and cleared by
    /// [`take_pending_trap`](Self::take_pending_trap).
    #[cfg(feature = "jit")]
    pub jit_fault: u64,
    /// Trap recorded by the JIT memory helper that set
    /// [`jit_fault`](Self::jit_fault).
    #[cfg(feature = "jit")]
    pub pending_trap: Option<Trap>,
    /// Copy of the reservation that generated code can read: the 8-byte
    /// granule `addr & !7` of [`reservation`](Self::reservation), or
    /// [`NO_JIT_RESERVATION`] when there is none. An inline store whose
    /// granule equals this value calls the store helper, which clears an
    /// overlapping reservation exactly as the interpreter does.
    ///
    /// Invariant: whenever `reservation` is `Some(r)`, this field equals
    /// `r.addr & !7`. [`set_reservation`](Self::set_reservation) maintains
    /// it. It may be stale in the other direction (a granule with no
    /// reservation), which only sends stores to that granule through the
    /// helper.
    #[cfg(feature = "jit")]
    pub jit_reservation_granule: u64,
    /// Remaining linked-block transfers for the current native dispatch.
    /// Each linking exit in generated code decrements it; once it is
    /// exhausted, the exit returns to the runtime instead of tail-calling the
    /// next block. The runtime sets it to [`crate::JIT_LINK_BUDGET`] before
    /// each dispatch. [`Cpu64::new`] initializes it to 0.
    #[cfg(feature = "jit")]
    pub jit_link_budget: i64,
    /// Guest PC of the block terminator for the most recently sampled
    /// native control-flow edge. Generated code writes it only at points where
    /// it already returns to the runtime: a linked-chain safepoint or an
    /// indirect-branch cache miss.
    #[cfg(feature = "jit")]
    pub jit_edge_from: u64,
    /// Guest PC of the target block for the most recently sampled edge.
    #[cfg(feature = "jit")]
    pub jit_edge_to: u64,
    /// Sequence number incremented by generated code each time it records an
    /// edge in [`jit_edge_from`](Self::jit_edge_from) and
    /// [`jit_edge_to`](Self::jit_edge_to). A runtime detects a new sample by
    /// comparing it before and after a native dispatch.
    #[cfg(feature = "jit")]
    pub jit_edge_seq: u64,
    /// Direct-mapped indirect-branch cache probed inline by generated `JALR`
    /// code. The row for a target is [`ibc_bucket`]`(target_pc)`; on a tag
    /// match the code tail-calls the row's `entry`, otherwise it exits to the
    /// runtime, which dispatches the target and refills the row. Entries hold
    /// canonical block entry points.
    ///
    /// The entries are native addresses owned by the runtime that filled
    /// them. Copying a `Cpu64` (snapshots, `reset`, `cpu_mut`) copies them
    /// too, so a runtime clears both tables with
    /// [`clear_ibc`](Self::clear_ibc) before running native code.
    #[cfg(feature = "jit")]
    pub ibc: [crate::cpu::IbcEntry; crate::cpu::IBC_SIZE],
    /// Second indirect-branch cache with the same layout as
    /// [`ibc`](Self::ibc), holding entry points for the register-resident
    /// linked-block calling convention instead of canonical entries. Keeping
    /// the tables separate prevents one calling convention from jumping to an
    /// entry built for the other.
    #[cfg(feature = "jit")]
    pub resident_ibc: [crate::cpu::IbcEntry; crate::cpu::IBC_SIZE],
    /// Diagnostic count of inline indirect-branch cache hits. Generated code
    /// updates it only when the `RISKY_JIT_IBC_STATS` environment variable is
    /// set in the process that generates the code; otherwise it stays 0.
    #[cfg(feature = "jit")]
    pub jit_ibc_hits: u64,
    /// Diagnostic count of inline indirect-branch cache tag misses. Updated
    /// under the same condition as [`jit_ibc_hits`](Self::jit_ibc_hits).
    #[cfg(feature = "jit")]
    pub jit_ibc_misses: u64,
    /// Diagnostic count of indirect jumps that would have used the cache but
    /// returned to the runtime because the link budget was exhausted. Updated
    /// under the same condition as [`jit_ibc_hits`](Self::jit_ibc_hits).
    #[cfg(feature = "jit")]
    pub jit_ibc_budget_exits: u64,
}

/// One row of [`Cpu64::ibc`] or [`Cpu64::resident_ibc`]. The runtime writes
/// both fields together; generated code reads them inline, so the layout is
/// `#[repr(C)]`. [`Default`] gives an empty row whose tag matches no
/// instruction address.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
#[cfg(feature = "jit")]
pub struct IbcEntry {
    /// Guest PC of the cached target, compared against the computed jump
    /// target. `u64::MAX` marks an empty row.
    pub target_pc: u64,
    /// Address of the native code for `target_pc`, as an integer. Generated
    /// code jumps to it only after `target_pc` matches.
    pub entry: u64,
}

#[cfg(feature = "jit")]
impl Default for IbcEntry {
    fn default() -> Self {
        // Guest address zero is legal. A zero tag would therefore turn a
        // never-filled row into a false hit and tail-call a null `entry`.
        Self {
            target_pc: u64::MAX,
            entry: 0,
        }
    }
}

/// Number of rows in each JIT indirect-branch cache. A power of two, so
/// [`ibc_bucket`] can reduce a PC with a mask. Each table occupies
/// `IBC_SIZE * 16` bytes (1 KiB).
#[cfg(feature = "jit")]
pub const IBC_SIZE: usize = 64;

/// Index of the indirect-branch-cache row for `target_pc`, in
/// `0..IBC_SIZE`.
///
/// Instruction addresses are 2-byte aligned, so bit 0 is dropped before
/// masking; consecutive 2-byte-aligned addresses map to consecutive rows.
#[inline]
#[must_use]
#[cfg(feature = "jit")]
pub const fn ibc_bucket(target_pc: u64) -> usize {
    ((target_pc >> 1) as usize) & (IBC_SIZE - 1)
}

impl Default for Cpu64 {
    fn default() -> Self {
        Self::new()
    }
}

/// Value of [`Cpu64::jit_reservation_granule`] when there is no reservation.
/// It is never `addr & !7` for any address.
#[cfg(feature = "jit")]
pub const NO_JIT_RESERVATION: u64 = u64::MAX;

/// Address range reserved by `LR.W` or `LR.D`.
///
/// The interpreter replaces it on every LR, clears it on every SC (unless the
/// SC's store faults), and clears it when a completed store or AMO overlaps
/// it. It is not cleared when an instruction traps: callers that resume after
/// a trap must clear [`Cpu64::reservation`] themselves where required
/// (`risky-runtime` does so before servicing `ECALL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation {
    /// Address accessed by the LR. It is aligned to `size`.
    pub addr: u64,
    /// Width of the reserved range in bytes: 4 for `LR.W`, 8 for `LR.D`.
    pub size: u8, // 4 or 8
}

impl Cpu64 {
    /// Empty both indirect-branch caches ([`ibc`](Self::ibc) and
    /// [`resident_ibc`](Self::resident_ibc)), so generated code finds no
    /// entry until the runtime refills one.
    #[cfg(feature = "jit")]
    pub fn clear_ibc(&mut self) {
        self.ibc = [IbcEntry::default(); IBC_SIZE];
        self.resident_ibc = [IbcEntry::default(); IBC_SIZE];
    }

    /// Create a hart with every register, `pc`, `instret`, and `fcsr` zero, no
    /// reservation, and no stored CSRs. With the `jit` feature, both
    /// indirect-branch caches start empty and the other JIT fields start at
    /// zero or `None`.
    pub fn new() -> Self {
        Self {
            xregs: [0; 32],
            fregs: [0; 32],
            pc: 0,
            instret: 0,
            reservation: None,
            csrs: BTreeMap::new(),
            fcsr: 0,
            #[cfg(feature = "jit")]
            jit_fault: 0,
            #[cfg(feature = "jit")]
            pending_trap: None,
            #[cfg(feature = "jit")]
            jit_reservation_granule: NO_JIT_RESERVATION,
            #[cfg(feature = "jit")]
            jit_link_budget: 0,
            #[cfg(feature = "jit")]
            jit_edge_from: 0,
            #[cfg(feature = "jit")]
            jit_edge_to: 0,
            #[cfg(feature = "jit")]
            jit_edge_seq: 0,
            #[cfg(feature = "jit")]
            ibc: [IbcEntry::default(); IBC_SIZE],
            #[cfg(feature = "jit")]
            resident_ibc: [IbcEntry::default(); IBC_SIZE],
            #[cfg(feature = "jit")]
            jit_ibc_hits: 0,
            #[cfg(feature = "jit")]
            jit_ibc_misses: 0,
            #[cfg(feature = "jit")]
            jit_ibc_budget_exits: 0,
        }
    }

    /// Return and clear [`pending_trap`](Self::pending_trap), and reset
    /// [`jit_fault`](Self::jit_fault) to 0. The runtime calls this when a
    /// native block exits because of a memory fault.
    #[inline]
    #[cfg(feature = "jit")]
    pub fn take_pending_trap(&mut self) -> Option<Trap> {
        self.jit_fault = 0;
        self.pending_trap.take()
    }

    // ---- F/D register access with NaN-boxing for single precision.

    /// Read floating-point register `f[idx]` as single-precision bits.
    ///
    /// Returns the low 32 bits if the register is NaN-boxed (upper 32 bits all
    /// ones), otherwise the canonical NaN `0x7fc0_0000`. Only the low 5 bits
    /// of `idx` are used.
    #[inline]
    pub fn read_f32_bits(&self, idx: u8) -> u32 {
        let raw = self.fregs[(idx & 0x1f) as usize];
        if (raw >> 32) == 0xffff_ffff {
            raw as u32
        } else {
            0x7fc0_0000 // canonical qNaN
        }
    }

    /// Write single-precision `bits` to `f[idx]`, setting the upper 32 bits to
    /// all ones (NaN-boxing). Only the low 5 bits of `idx` are used.
    #[inline]
    pub fn write_f32_bits(&mut self, idx: u8, bits: u32) {
        self.fregs[(idx & 0x1f) as usize] = (0xffff_ffffu64 << 32) | u64::from(bits);
    }

    /// Read all 64 bits of `f[idx]`. Only the low 5 bits of `idx` are used.
    #[inline]
    pub fn read_f64_bits(&self, idx: u8) -> u64 {
        self.fregs[(idx & 0x1f) as usize]
    }

    /// Write all 64 bits of `f[idx]`. Only the low 5 bits of `idx` are used.
    #[inline]
    pub fn write_f64_bits(&mut self, idx: u8, bits: u64) {
        self.fregs[(idx & 0x1f) as usize] = bits;
    }

    /// OR the low 5 bits of `flags` into the accrued exception flags of
    /// [`fcsr`](Self::fcsr). Other bits of `flags` are ignored.
    #[inline]
    pub fn raise_fflags(&mut self, flags: u32) {
        self.fcsr |= flags & 0x1f;
    }

    /// Read the CSR at address `csr`. Never fails.
    ///
    /// | Address | CSR | Value |
    /// |---|---|---|
    /// | `0x001` | `fflags` | `fcsr` bits 4:0 |
    /// | `0x002` | `frm` | `fcsr` bits 7:5 |
    /// | `0x003` | `fcsr` | the whole [`fcsr`](Self::fcsr) field |
    /// | `0xc00` | `cycle` | [`instret`](Self::instret) |
    /// | `0xc01` | `time` | 0 |
    /// | `0xc02` | `instret` | [`instret`](Self::instret) |
    /// | `0xf14` | `mhartid` | 0 |
    ///
    /// Any other address returns the value last stored by
    /// [`write_csr`](Self::write_csr), or 0 if none was.
    pub fn read_csr(&self, csr: u16) -> u64 {
        match csr {
            0x001 => u64::from(self.fcsr & 0x1f),       // fflags
            0x002 => u64::from((self.fcsr >> 5) & 0x7), // frm
            0x003 => u64::from(self.fcsr),              // fcsr
            0xc00 | 0xc02 => self.instret,              // cycle, instret
            0xc01 => 0,                                 // time
            0xf14 => 0,                                 // mhartid
            _ => self.csrs.get(&csr).copied().unwrap_or(0),
        }
    }

    /// Write `val` to the CSR at address `csr`. Never fails.
    ///
    /// - `0x001` (`fflags`): set `fcsr` bits 4:0 to the low 5 bits of `val`.
    /// - `0x002` (`frm`): set `fcsr` bits 7:5 to the low 3 bits of `val`.
    /// - `0x003` (`fcsr`): set `fcsr` to the low 8 bits of `val`.
    /// - `0xc00`, `0xc01`, `0xc02`, `0xf14` (`cycle`, `time`, `instret`,
    ///   `mhartid`): ignored.
    /// - Any other address, including ones the spec defines as read-only:
    ///   store `val` in [`csrs`](Self::csrs).
    pub fn write_csr(&mut self, csr: u16, val: u64) {
        match csr {
            0x001 => self.fcsr = (self.fcsr & !0x1f) | (val as u32 & 0x1f),
            0x002 => self.fcsr = (self.fcsr & !0xe0) | ((val as u32 & 0x7) << 5),
            0x003 => self.fcsr = val as u32 & 0xff,
            0xc00 | 0xc01 | 0xc02 | 0xf14 => {} // read-only counters / id
            _ => {
                self.csrs.insert(csr, val);
            }
        }
    }

    /// Read integer register `x[idx]`. `x0` reads as 0. Only the low 5 bits
    /// of `idx` are used.
    #[inline(always)]
    #[allow(clippy::inline_always)] // hot path: called once per register reference
    pub fn x(&self, idx: u8) -> u64 {
        let i = (idx & 0x1f) as usize;
        if i == 0 { 0 } else { self.xregs[i] }
    }

    /// Write `val` to integer register `x[idx]`. Writes to `x0` are
    /// discarded. Only the low 5 bits of `idx` are used.
    #[inline(always)]
    #[allow(clippy::inline_always)] // hot path: called once per register reference
    pub fn set_x(&mut self, idx: u8, val: u64) {
        let i = (idx & 0x1f) as usize;
        if i != 0 {
            self.xregs[i] = val;
        }
    }

    /// Clear [`reservation`](Self::reservation) if the `size`-byte range
    /// starting at `addr` overlaps the reserved range. Range ends saturate at
    /// `u64::MAX`. The interpreter calls this after each completed store and
    /// AMO.
    #[inline]
    pub fn invalidate_reservation_if_overlaps(&mut self, addr: u64, size: u8) {
        if let Some(r) = self.reservation
            && ranges_overlap(addr, size as u64, r.addr, r.size as u64)
        {
            self.clear_reservation();
        }
    }

    /// Set [`reservation`](Self::reservation) to `r`, and with the `jit`
    /// feature update [`jit_reservation_granule`](Self::jit_reservation_granule)
    /// to match. `LR.W`/`LR.D` in the interpreter and the JIT helpers use
    /// this.
    #[inline]
    pub fn set_reservation(&mut self, r: Reservation) {
        self.reservation = Some(r);
        #[cfg(feature = "jit")]
        {
            self.jit_reservation_granule = r.addr & !7;
        }
    }

    /// Set [`reservation`](Self::reservation) to `None`, and with the `jit`
    /// feature set [`jit_reservation_granule`](Self::jit_reservation_granule)
    /// to [`NO_JIT_RESERVATION`].
    #[inline]
    pub fn clear_reservation(&mut self) {
        self.reservation = None;
        #[cfg(feature = "jit")]
        {
            self.jit_reservation_granule = NO_JIT_RESERVATION;
        }
    }
}

#[inline]
fn ranges_overlap(a_lo: u64, a_len: u64, b_lo: u64, b_len: u64) -> bool {
    let a_hi = a_lo.saturating_add(a_len);
    let b_hi = b_lo.saturating_add(b_len);
    a_lo < b_hi && b_lo < a_hi
}

#[cfg(all(test, feature = "jit"))]
mod tests {
    use super::{IBC_SIZE, IbcEntry, ibc_bucket};

    #[test]
    fn ibc_hash_uses_every_row_for_compressed_instruction_alignment() {
        let mut seen = [false; IBC_SIZE];
        for pc in (0..(IBC_SIZE as u64 * 2)).step_by(2) {
            seen[ibc_bucket(pc)] = true;
        }
        assert!(seen.into_iter().all(|row| row));
    }

    #[test]
    fn empty_ibc_row_cannot_false_hit_guest_address_zero() {
        assert_ne!(IbcEntry::default().target_pc, 0);
    }
}
