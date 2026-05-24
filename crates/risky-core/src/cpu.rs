//! RV64 CPU state.

/// 64-bit RISC-V architectural state, userspace-only for v0.
#[derive(Clone, Debug, Default)]
pub struct Cpu64 {
    pub xregs: [u64; 32],
    pub pc: u64,
    /// Retired instruction count. Engines bump this; useful for limits and obs.
    pub instret: u64,
}

impl Cpu64 {
    pub const fn new() -> Self {
        Self { xregs: [0; 32], pc: 0, instret: 0 }
    }

    /// Read `xN`. `x0` always reads as 0.
    #[inline(always)]
    #[allow(clippy::inline_always)] // hot path: called once per register reference
    pub fn x(&self, idx: u8) -> u64 {
        // SAFETY: `idx` is masked to 5 bits before indexing a 32-entry array,
        // and `x0` is forced to 0. Hot path — bounds check elided.
        let i = (idx & 0x1f) as usize;
        if i == 0 {
            0
        } else {
            self.xregs[i]
        }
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
}
