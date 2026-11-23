//! RV64 CPU state.

use alloc::collections::BTreeMap;

#[cfg(feature = "jit")]
use crate::Trap;

/// 64-bit RISC-V architectural state, userspace-only for v0.
#[derive(Clone, Debug)]
pub struct Cpu64 {
    pub xregs: [u64; 32],
    /// F-register file — 32 × 64-bit. Single-precision values are
    /// NaN-boxed (upper 32 bits all 1).
    pub fregs: [u64; 32],
    pub pc: u64,
    /// Retired instruction count. Engines bump this; useful for limits and obs.
    pub instret: u64,
    /// A-extension reservation. `None` = no outstanding LR.
    pub reservation: Option<Reservation>,
    /// Sparse CSR file — read returns stored value or default; write stores.
    /// Special CSRs (mhartid, cycle/time/instret, fcsr) are computed on the
    /// fly by `read_csr`. This userspace model does not enforce privilege levels.
    pub csrs: BTreeMap<u16, u64>,
    /// Floating-point control/status register. F/D mirror via CSRs 1/2/3.
    pub fcsr: u32,
    /// JIT memory-fault flag — non-zero when a load/store helper raised
    /// a fault during the current block. JIT-emitted code polls this
    /// after every helper call (`ldrb + cbnz`) and branches to the
    /// block's fault-exit when set. Cleared by the runtime after
    /// consuming [`Self::pending_trap`].
    #[cfg(feature = "jit")]
    pub jit_fault: u64,
    /// Full trap data accompanying [`Self::jit_fault`]. The flag is a
    /// cheap host-readable bool; this carries the variant + pc + addr.
    /// The pair is set together by the helper and consumed atomically
    /// by the runtime.
    #[cfg(feature = "jit")]
    pub pending_trap: Option<Trap>,
    /// JIT block-linking budget. Decremented once per linked-block
    /// invocation (in the prologue). When it goes negative the block's
    /// linking exits skip the tail-call and return to the runtime
    /// instead, so the run loop can re-check limits / tohost / the
    /// cancellation token. The runtime resets this to
    /// [`crate::JIT_LINK_BUDGET`] on entry to each fresh dispatch.
    #[cfg(feature = "jit")]
    pub jit_link_budget: i64,
    /// Most recently sampled native JIT edge source (guest terminator PC).
    /// The JIT writes this only when an existing linked-chain safepoint is
    /// reached or an indirect-cache miss already returns to the runtime.
    #[cfg(feature = "jit")]
    pub jit_edge_from: u64,
    /// Most recently sampled native JIT edge target (guest block PC).
    #[cfg(feature = "jit")]
    pub jit_edge_to: u64,
    /// Monotonic sequence for the sampled edge pair. A runtime with an
    /// attached edge profiler compares this around native dispatch, avoiding
    /// any per-edge Rust callback or atomic operation.
    #[cfg(feature = "jit")]
    pub jit_edge_seq: u64,
    /// JIT indirect-branch cache. A small direct-mapped
    /// table the JALR codegen probes inline: given a runtime-computed
    /// `target_pc`, hash it with [`ibc_bucket`],
    /// compare against `target_pc`, and on hit tail-call `entry`. On
    /// miss the block exits to the runtime, which dispatches the new
    /// PC and updates the bucket. Each entry is 16 bytes; the table
    /// is small enough (1 KiB) to fit in L1 alongside the xreg file.
    #[cfg(feature = "jit")]
    pub ibc: [crate::cpu::IbcEntry; crate::cpu::IBC_SIZE],
    /// Register-resident JIT indirect-branch cache. This mirrors [`Self::ibc`]
    /// but stores the target block's linked-entry ABI rather than its
    /// canonical SysV entry. Keeping the tables separate lets canonical and
    /// resident callers cache the same guest PC without ABI aliasing.
    #[cfg(feature = "jit")]
    pub resident_ibc: [crate::cpu::IbcEntry; crate::cpu::IBC_SIZE],
    /// Opt-in diagnostic counter: inline JALR-cache hits. Generated code
    /// updates this only when `RISKY_JIT_IBC_STATS` was set at compile time,
    /// so production blocks pay no instrumentation cost.
    #[cfg(feature = "jit")]
    pub jit_ibc_hits: u64,
    /// Opt-in diagnostic counter: inline JALR-cache tag misses.
    #[cfg(feature = "jit")]
    pub jit_ibc_misses: u64,
    /// Opt-in diagnostic counter: otherwise-cacheable indirect jumps that
    /// returned to the runtime because their linked-block budget expired.
    #[cfg(feature = "jit")]
    pub jit_ibc_budget_exits: u64,
}

/// One row of [`Cpu64::ibc`]. The pair is set together by the runtime
/// after a successful dispatch; the JIT code reads it inline.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
#[cfg(feature = "jit")]
pub struct IbcEntry {
    /// Guest PC of the cached target. The JIT compares against this.
    pub target_pc: u64,
    /// Raw function pointer (cast to `u64`) for the cached target's
    /// JIT entry. Tail-called via `br` on hit. Zero / stale values
    /// for unused buckets are harmless — the `target_pc` comparison
    /// gates whether the entry is read.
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

/// Number of buckets in the JIT indirect-branch cache. Power of two
/// so the hash is a single AND. 64 entries × 16 bytes = 1 KiB.
#[cfg(feature = "jit")]
pub const IBC_SIZE: usize = 64;

/// Map an aligned RISC-V instruction address to its indirect-branch-cache
/// row. RV64GC instructions are at least two-byte aligned, so bit zero is
/// always zero and must be discarded before masking; hashing the raw PC
/// used only half of the nominal 64-row table.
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

/// Active LR reservation. Single-hart: invalidated by any subsequent store
/// or AMO that overlaps the range, by another LR, by a trap, or by a syscall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub addr: u64,
    pub size: u8, // 4 or 8
}

impl Cpu64 {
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

    /// JIT-only: consume a pending memory-fault trap, if any. Called
    /// by the runtime when a block exits with `STOP_FAULT`.
    #[inline]
    #[cfg(feature = "jit")]
    pub fn take_pending_trap(&mut self) -> Option<Trap> {
        self.jit_fault = 0;
        self.pending_trap.take()
    }

    // ---- F/D register access with NaN-boxing for single precision.

    /// Read a single-precision value. Returns the canonical NaN if the
    /// register holds a non-NaN-boxed value (upper 32 bits not all 1).
    #[inline]
    pub fn read_f32_bits(&self, idx: u8) -> u32 {
        let raw = self.fregs[(idx & 0x1f) as usize];
        if (raw >> 32) == 0xffff_ffff {
            raw as u32
        } else {
            0x7fc0_0000 // canonical qNaN
        }
    }

    /// Write a single-precision value, NaN-boxing into the upper bits.
    #[inline]
    pub fn write_f32_bits(&mut self, idx: u8, bits: u32) {
        self.fregs[(idx & 0x1f) as usize] = (0xffff_ffffu64 << 32) | u64::from(bits);
    }

    #[inline]
    pub fn read_f64_bits(&self, idx: u8) -> u64 {
        self.fregs[(idx & 0x1f) as usize]
    }

    #[inline]
    pub fn write_f64_bits(&mut self, idx: u8, bits: u64) {
        self.fregs[(idx & 0x1f) as usize] = bits;
    }

    /// Accumulate FCSR exception flags (lower 5 bits).
    #[inline]
    pub fn raise_fflags(&mut self, flags: u32) {
        self.fcsr |= flags & 0x1f;
    }

    /// Read a CSR. Returns a defined value for CSRs we model specially
    /// (mhartid=0, cycle/time/instret=instret, fcsr/frm/fflags), else the
    /// last value written, else 0.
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

    /// Write a CSR. Most CSRs are accept-and-store. Special CSRs route to
    /// the dedicated field.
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

    /// Read `xN`. `x0` always reads as 0.
    #[inline(always)]
    #[allow(clippy::inline_always)] // hot path: called once per register reference
    pub fn x(&self, idx: u8) -> u64 {
        let i = (idx & 0x1f) as usize;
        if i == 0 { 0 } else { self.xregs[i] }
    }

    /// Write `xN`. Writes to `x0` are silently dropped.
    #[inline(always)]
    #[allow(clippy::inline_always)] // hot path: called once per register reference
    pub fn set_x(&mut self, idx: u8, val: u64) {
        let i = (idx & 0x1f) as usize;
        if i != 0 {
            self.xregs[i] = val;
        }
    }

    /// Clears the reservation if the given range overlaps it. Called from
    /// the interpreter's store/AMO paths.
    #[inline]
    pub fn invalidate_reservation_if_overlaps(&mut self, addr: u64, size: u8) {
        if let Some(r) = self.reservation
            && ranges_overlap(addr, size as u64, r.addr, r.size as u64)
        {
            self.reservation = None;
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
