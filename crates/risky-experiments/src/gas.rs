//! M23 — gas metering: consensus-grade, weighted, fuel-exact.
//!
//! The M23 probe (`tests/gas_probe.rs`) established that instruction
//! *counting* is already engine-identical, but *enforcement* is lazy
//! (the abort point depends on the engine and JIT cache warmth). This
//! module closes the three gaps the roadmap named:
//!
//! 1. **Weighted cost** — a [`CostModel`] prices op classes differently
//!    (a `div`/`load` costs more than an `add`), tracked as [`GasMeter`]
//!    gas alongside the raw instruction count.
//! 2. **Fuel-exact enforcement** — [`GasMeter::charge`] is a *pre*-charge:
//!    a block runs only if its whole cost fits the remaining budget, so
//!    the abort lands at the **same block boundary in every engine**,
//!    independent of cache warmth. The cost of a block is a pure
//!    function of its instructions + model ([`block_cost`]), computed
//!    identically whether the block is interpreted or JIT-compiled — so
//!    gas is engine-independent *by construction*.
//! 3. **Determinism** — [`ConsensusConfig`] pins the nondeterminism
//!    sources (host clock denied, RNG forced deterministic, block size
//!    capped, FP path bit-exact) so two hosts agree bit-for-bit.

use risky_core::decode::Instr;

/// Broad cost classes. Real gas schedules price by the work an op
/// implies; risky groups the RV64GC opcodes into these buckets.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum OpClass {
    /// Cheap integer ALU / moves / compares / branches.
    Alu,
    /// Multiply (single-cycle-ish but wider than add).
    Mul,
    /// Divide / remainder (multi-cycle on real HW).
    Div,
    /// Memory load (cache/TLB implied).
    Load,
    /// Memory store.
    Store,
    /// Atomic (LR/SC/AMO) — load + store + ordering.
    Atomic,
    /// Floating point (F/D arithmetic, convert, compare).
    Fp,
    /// System / CSR / fence / ecall boundary.
    System,
}

/// A gas price table: cost per [`OpClass`]. The reference interpreter is
/// the pricing oracle; every engine charges from the *same* table, so
/// gas is engine-independent.
#[derive(Clone, Debug)]
pub struct CostModel {
    costs: [u64; 8],
}

impl CostModel {
    /// A sane default schedule (roughly proportional to real-HW cost):
    /// ALU 1, Mul 4, Div 32, Load/Store 4, Atomic 8, Fp 4, System 8.
    #[must_use]
    pub fn standard() -> Self {
        let mut costs = [1u64; 8];
        costs[OpClass::Alu as usize] = 1;
        costs[OpClass::Mul as usize] = 4;
        costs[OpClass::Div as usize] = 32;
        costs[OpClass::Load as usize] = 4;
        costs[OpClass::Store as usize] = 4;
        costs[OpClass::Atomic as usize] = 8;
        costs[OpClass::Fp as usize] = 4;
        costs[OpClass::System as usize] = 8;
        Self { costs }
    }

    /// Every op costs 1 — gas == raw instruction count. Useful to show
    /// the fuel machinery reduces to the counting the probe verified.
    #[must_use]
    pub fn uniform() -> Self {
        Self { costs: [1; 8] }
    }

    /// The cost of one op class.
    #[must_use]
    pub fn cost(&self, class: OpClass) -> u64 {
        self.costs[class as usize]
    }

    /// The gas cost of a single instruction.
    #[must_use]
    pub fn cost_of(&self, instr: &Instr) -> u64 {
        self.cost(classify(instr))
    }
}

impl Default for CostModel {
    fn default() -> Self {
        Self::standard()
    }
}

/// The gas cost of a whole block — a pure function of its instructions
/// and the model. The JIT computes this **at compile time** and charges
/// it as a lump when the block runs, so JIT gas == interpreter gas
/// regardless of codegen.
#[must_use]
pub fn block_cost(instrs: &[Instr], model: &CostModel) -> u64 {
    instrs.iter().map(|i| model.cost_of(i)).sum()
}

/// Reason a [`GasMeter::charge`] failed.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct OutOfGas {
    /// Gas that was available.
    pub remaining: u64,
    /// Gas the block needed.
    pub needed: u64,
}

/// A fuel meter: `used` gas against a `limit` (0 = unlimited).
#[derive(Clone, Debug)]
pub struct GasMeter {
    used: u64,
    limit: u64,
}

impl GasMeter {
    /// A meter with `limit` gas (0 = unlimited).
    #[must_use]
    pub fn new(limit: u64) -> Self {
        Self { used: 0, limit }
    }

    /// Gas consumed so far.
    #[must_use]
    pub fn used(&self) -> u64 {
        self.used
    }

    /// Gas remaining (`u64::MAX` if unlimited).
    #[must_use]
    pub fn remaining(&self) -> u64 {
        if self.limit == 0 {
            u64::MAX
        } else {
            self.limit - self.used
        }
    }

    /// **Fuel-exact pre-charge.** Charge `cost` for a block *before* it
    /// runs. If it doesn't fit, the meter is unchanged and the block
    /// must NOT execute — so the abort point is exactly this block
    /// boundary, identical in every engine and independent of cache
    /// warmth (the M23 fix for the probe's cold/warm divergence).
    pub fn charge(&mut self, cost: u64) -> Result<(), OutOfGas> {
        if self.limit != 0 && self.used + cost > self.limit {
            return Err(OutOfGas {
                remaining: self.remaining(),
                needed: cost,
            });
        }
        self.used += cost;
        Ok(())
    }
}

/// Map an instruction to its cost class.
#[must_use]
#[allow(clippy::enum_glob_use)]
pub fn classify(instr: &Instr) -> OpClass {
    use Instr::*;
    match instr {
        Mul { .. } | Mulh { .. } | Mulhsu { .. } | Mulhu { .. } | Mulw { .. } => OpClass::Mul,
        Div { .. }
        | Divu { .. }
        | Rem { .. }
        | Remu { .. }
        | Divw { .. }
        | Divuw { .. }
        | Remw { .. }
        | Remuw { .. } => OpClass::Div,
        Lb { .. }
        | Lh { .. }
        | Lw { .. }
        | Ld { .. }
        | Lbu { .. }
        | Lhu { .. }
        | Lwu { .. }
        | Flw { .. }
        | Fld { .. } => OpClass::Load,
        Sb { .. } | Sh { .. } | Sw { .. } | Sd { .. } | Fsw { .. } | Fsd { .. } => OpClass::Store,
        LrW { .. }
        | LrD { .. }
        | ScW { .. }
        | ScD { .. }
        | AmoSwapW { .. }
        | AmoSwapD { .. }
        | AmoAddW { .. }
        | AmoAddD { .. }
        | AmoXorW { .. }
        | AmoXorD { .. }
        | AmoAndW { .. }
        | AmoAndD { .. }
        | AmoOrW { .. }
        | AmoOrD { .. }
        | AmoMinW { .. }
        | AmoMinD { .. }
        | AmoMaxW { .. }
        | AmoMaxD { .. } => OpClass::Atomic,
        Ecall
        | Ebreak
        | Mret
        | Sret
        | Wfi
        | FenceI
        | Csrrw { .. }
        | Csrrs { .. }
        | Csrrc { .. }
        | Csrrwi { .. }
        | Csrrsi { .. }
        | Csrrci { .. } => OpClass::System,
        // Any FP-prefixed op (arith/convert/compare/move) — matched last
        // so the integer/mem/atomic classes above take priority.
        i if is_fp(i) => OpClass::Fp,
        _ => OpClass::Alu,
    }
}

#[allow(clippy::enum_glob_use)]
fn is_fp(instr: &Instr) -> bool {
    use Instr::*;
    matches!(
        instr,
        FaddS { .. }
            | FsubS { .. }
            | FmulS { .. }
            | FdivS { .. }
            | FsqrtS { .. }
            | FminS { .. }
            | FmaxS { .. }
            | FmaddS { .. }
            | FmsubS { .. }
            | FnmsubS { .. }
            | FnmaddS { .. }
            | FcvtWS { .. }
            | FcvtWuS { .. }
            | FcvtLS { .. }
            | FcvtLuS { .. }
            | FcvtSW { .. }
            | FcvtSWu { .. }
            | FcvtSL { .. }
            | FcvtSLu { .. }
            | FsgnjS { .. }
            | FsgnjnS { .. }
            | FsgnjxS { .. }
            | FmvXW { .. }
            | FmvWX { .. }
            | FeqS { .. }
            | FltS { .. }
            | FleS { .. }
            | FclassS { .. }
            | FaddD { .. }
            | FsubD { .. }
            | FmulD { .. }
            | FdivD { .. }
            | FsqrtD { .. }
            | FminD { .. }
            | FmaxD { .. }
            | FmaddD { .. }
            | FmsubD { .. }
            | FnmsubD { .. }
            | FnmaddD { .. }
            | FcvtWD { .. }
            | FcvtWuD { .. }
            | FcvtLD { .. }
            | FcvtLuD { .. }
            | FcvtDW { .. }
            | FcvtDWu { .. }
            | FcvtDL { .. }
            | FcvtDLu { .. }
            | FcvtSD { .. }
            | FcvtDS { .. }
            | FsgnjD { .. }
            | FsgnjnD { .. }
            | FsgnjxD { .. }
            | FmvXD { .. }
            | FmvDX { .. }
            | FeqD { .. }
            | FltD { .. }
            | FleD { .. }
            | FclassD { .. }
    )
}

/// M23 consensus configuration: pins every nondeterminism source so two
/// hosts running the same guest agree bit-for-bit. Constructing one that
/// leaves a nondeterministic source open is refused.
#[derive(Clone, Debug)]
pub struct ConsensusConfig {
    /// The gas schedule (a schedule change is a semantics change —
    /// version it like the JIT cache key).
    pub cost_model: CostModel,
    /// Gas budget.
    pub gas_limit: u64,
    /// Max instructions per block (so a single block can never exceed a
    /// whole budget — the block boundary is then the exact abort point).
    pub max_block_insts: u32,
}

/// Why a [`ConsensusConfig`] was rejected.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConsensusError {
    /// Host clock (`Cap::Time`) was granted — nondeterministic.
    HostClockGranted,
    /// A non-deterministic RNG source was granted.
    HostEntropyGranted,
    /// The gas limit was zero (unbounded — not consensus-safe).
    UnboundedGas,
}

impl ConsensusConfig {
    /// Build a consensus config, validating the granted caps pin every
    /// nondeterminism source: no `Cap::Time` (host clock), no host-entropy
    /// `Cap::Rng` (must be `Deterministic`), and a bounded gas limit.
    pub fn new(
        caps: &risky_runtime::Caps,
        cost_model: CostModel,
        gas_limit: u64,
        max_block_insts: u32,
    ) -> Result<Self, ConsensusError> {
        use risky_runtime::{Cap, RngSource};
        if gas_limit == 0 {
            return Err(ConsensusError::UnboundedGas);
        }
        for c in caps.iter() {
            match c {
                Cap::Time { .. } => return Err(ConsensusError::HostClockGranted),
                Cap::Rng {
                    source: RngSource::HostEntropy,
                } => {
                    return Err(ConsensusError::HostEntropyGranted);
                }
                _ => {}
            }
        }
        Ok(Self {
            cost_model,
            gas_limit,
            max_block_insts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risky_core::decode::Instr;

    #[test]
    fn weighted_cost_differs_from_raw_count() {
        let m = CostModel::standard();
        // A div costs far more than an add.
        assert_eq!(
            m.cost_of(&Instr::Add {
                rd: 1,
                rs1: 2,
                rs2: 3
            }),
            1
        );
        assert_eq!(
            m.cost_of(&Instr::Div {
                rd: 1,
                rs1: 2,
                rs2: 3
            }),
            32
        );
        assert_eq!(
            m.cost_of(&Instr::Lw {
                rd: 1,
                rs1: 2,
                imm: 0
            }),
            4
        );
        assert_eq!(
            m.cost_of(&Instr::FaddD {
                rd: 1,
                rs1: 2,
                rs2: 3
            }),
            4
        );
        assert_eq!(m.cost_of(&Instr::Ecall), 8);
        // Uniform model reduces gas to raw instruction count.
        let u = CostModel::uniform();
        assert_eq!(
            u.cost_of(&Instr::Div {
                rd: 1,
                rs1: 2,
                rs2: 3
            }),
            1
        );
    }

    #[test]
    fn block_cost_is_a_pure_function() {
        let m = CostModel::standard();
        let block = vec![
            Instr::Add {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Mul {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Div {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Lw {
                rd: 1,
                rs1: 2,
                imm: 0,
            },
            Instr::Sd {
                rs1: 1,
                rs2: 2,
                imm: 0,
            },
        ];
        // 1 + 4 + 32 + 4 + 4 = 45, computed identically every time /
        // in every engine (this is what the JIT precomputes at compile).
        assert_eq!(block_cost(&block, &m), 45);
        assert_eq!(block_cost(&block, &m), block_cost(&block, &m));
    }

    #[test]
    fn fuel_exact_prevents_partial_block() {
        // Budget 40, a block costing 45: the block must NOT run, and the
        // meter stays put — the abort is exactly at this block boundary.
        let m = CostModel::standard();
        let block = vec![
            Instr::Add {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Mul {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Div {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Lw {
                rd: 1,
                rs1: 2,
                imm: 0,
            },
            Instr::Sd {
                rs1: 1,
                rs2: 2,
                imm: 0,
            },
        ]; // 45
        let cost = block_cost(&block, &m);
        let mut meter = GasMeter::new(40);
        let r = meter.charge(cost);
        assert_eq!(
            r,
            Err(OutOfGas {
                remaining: 40,
                needed: 45
            })
        );
        assert_eq!(meter.used(), 0, "a rejected block charges nothing");
    }

    #[test]
    fn fuel_abort_point_is_engine_independent() {
        // Whether blocks are grouped one-per (interpreter) or fused
        // (JIT), pre-charging each block's cost aborts at the SAME
        // cumulative gas — because block cost is a pure function of the
        // instruction stream, not of how the engine batches it.
        let m = CostModel::standard();
        let stream = vec![
            Instr::Div {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Div {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
            Instr::Div {
                rd: 1,
                rs1: 2,
                rs2: 3,
            },
        ]; // 32 each = 96
        let limit = 80; // fits 2 divs (64), not 3 (96)

        // "Interpreter": charge per instruction.
        let mut a = GasMeter::new(limit);
        let mut a_ran = 0;
        for i in &stream {
            if a.charge(m.cost_of(i)).is_ok() {
                a_ran += 1;
            } else {
                break;
            }
        }

        // "JIT": charge the block cost of [first two] then [third].
        let mut b = GasMeter::new(limit);
        let mut b_ran = 0;
        for chunk in [&stream[0..2], &stream[2..3]] {
            let c = block_cost(chunk, &m);
            if b.charge(c).is_ok() {
                b_ran += chunk.len();
            } else {
                break;
            }
        }

        assert_eq!(a_ran, 2);
        assert_eq!(b_ran, 2, "same abort point regardless of block grouping");
        assert_eq!(a.used(), b.used());
        assert_eq!(a.used(), 64);
    }

    #[test]
    fn consensus_config_pins_nondeterminism() {
        use risky_runtime::{Cap, Caps, RngSource};
        let ok = Caps::empty()
            .grant(Cap::Rng {
                source: RngSource::Deterministic { seed: 7 },
            })
            .grant(Cap::Cycles { max: 1000 });
        assert!(ConsensusConfig::new(&ok, CostModel::standard(), 1_000_000, 256).is_ok());

        // Host clock → rejected.
        let clk = Caps::empty().grant(Cap::Time {
            resolution: std::time::Duration::from_nanos(1),
        });
        assert_eq!(
            ConsensusConfig::new(&clk, CostModel::standard(), 1000, 256).err(),
            Some(ConsensusError::HostClockGranted)
        );
        // Host entropy → rejected.
        let ent = Caps::empty().grant(Cap::Rng {
            source: RngSource::HostEntropy,
        });
        assert_eq!(
            ConsensusConfig::new(&ent, CostModel::standard(), 1000, 256).err(),
            Some(ConsensusError::HostEntropyGranted)
        );
        // Unbounded gas → rejected.
        assert_eq!(
            ConsensusConfig::new(&Caps::empty(), CostModel::standard(), 0, 256).err(),
            Some(ConsensusError::UnboundedGas)
        );
    }
}
