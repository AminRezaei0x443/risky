//! Standalone models of weighted gas accounting and deterministic configuration.
//!
//! These types are research utilities, not the runtime's execution budget.
//! The runtime's instruction limits use engine checkpoints and can overshoot in
//! accelerated execution. Tests here establish properties of this model only.

use risky_core::decode::Instr;

/// Cost class of an instruction ([`classify`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum OpClass {
    /// Integer arithmetic, logic, moves, compares, branches, jumps, and
    /// `FENCE`; also any instruction not listed in another class.
    Alu,
    /// Integer multiply.
    Mul,
    /// Integer divide and remainder.
    Div,
    /// Integer and floating-point loads.
    Load,
    /// Integer and floating-point stores.
    Store,
    /// `LR`, `SC`, and AMO instructions.
    Atomic,
    /// F and D arithmetic, conversion, comparison, and moves.
    Fp,
    /// `ECALL`, `EBREAK`, `MRET`, `SRET`, `WFI`, `FENCE.I`, and CSR
    /// instructions.
    System,
}

/// A cost per [`OpClass`]. No engine charges gas from this table; it is
/// used only by the functions in this module.
#[derive(Clone, Debug)]
pub struct CostModel {
    costs: [u64; 8],
}

impl CostModel {
    /// ALU 1, Mul 4, Div 32, Load 4, Store 4, Atomic 8, Fp 4, System 8.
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

    /// Every class costs 1, so gas equals the instruction count.
    #[must_use]
    pub fn uniform() -> Self {
        Self { costs: [1; 8] }
    }

    /// The cost of `class`.
    #[must_use]
    pub fn cost(&self, class: OpClass) -> u64 {
        self.costs[class as usize]
    }

    /// The cost of `instr`'s class.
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

/// The summed cost of `instrs` under `model`. A pure function of its
/// inputs, so the same block always costs the same.
#[must_use]
pub fn block_cost(instrs: &[Instr], model: &CostModel) -> u64 {
    instrs.iter().map(|i| model.cost_of(i)).sum()
}

/// Returned by [`GasMeter::charge`] when a cost does not fit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct OutOfGas {
    /// Gas remaining before the attempted charge.
    pub remaining: u64,
    /// The attempted charge.
    pub needed: u64,
}

/// Gas used against a limit (0 = unlimited).
#[derive(Clone, Debug)]
pub struct GasMeter {
    used: u64,
    limit: u64,
}

impl GasMeter {
    /// A meter with nothing used.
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

    /// Charge `cost` before the work it pays for. A caller that charges
    /// each block before running it, and stops on error, stops at the same
    /// block in every run.
    ///
    /// # Errors
    ///
    /// [`OutOfGas`] if `used + cost` would exceed a non-zero limit, or would
    /// overflow `u64` (even with an unlimited meter); the meter is unchanged.
    pub fn charge(&mut self, cost: u64) -> Result<(), OutOfGas> {
        let next = match self.used.checked_add(cost) {
            Some(next) if self.limit == 0 || next <= self.limit => next,
            _ => {
                return Err(OutOfGas {
                    remaining: self.remaining(),
                    needed: cost,
                });
            }
        };
        self.used = next;
        Ok(())
    }
}

/// The [`OpClass`] of `instr`.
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

/// Parameters for a deterministic gas-metered run, checked against a
/// capability set by [`ConsensusConfig::new`].
///
/// The check covers only clock and entropy grants and a finite gas limit.
/// It does not make execution deterministic: other inputs (files, network,
/// handler behavior) are not checked, and nothing in the runtime applies this
/// configuration.
#[derive(Clone, Debug)]
pub struct ConsensusConfig {
    /// The cost table. Changing it changes where a run stops.
    pub cost_model: CostModel,
    /// Gas limit; never 0.
    pub gas_limit: u64,
    /// Intended maximum instructions per block. Stored but not validated
    /// or used.
    pub max_block_insts: u32,
}

/// Why a [`ConsensusConfig`] was rejected.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConsensusError {
    /// A `Cap::Time` is granted.
    HostClockGranted,
    /// A `Cap::Rng` with `RngSource::HostEntropy` is granted.
    HostEntropyGranted,
    /// The gas limit is 0 (unlimited).
    UnboundedGas,
}

impl ConsensusConfig {
    /// A configuration, if `gas_limit` is non-zero and `caps` grants no
    /// `Cap::Time` and no host-entropy `Cap::Rng`.
    ///
    /// # Errors
    ///
    /// [`ConsensusError::UnboundedGas`] first, then the first offending
    /// grant in order.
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
                rs2: 3,
                rm: 0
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
